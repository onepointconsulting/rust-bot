use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use garde::Validate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    agent::modes::AgentMode,
    channels::websocket::types::DEFAULT_AUD,
    providers::{
        anthropic_provider::AnthropicProvider,
        registry::{find_by_name, providers},
    },
    utils::helpers::expand_tilde_path,
};

// ── ProviderConfig ────────────────────────────────────────────────────────────

/// The `providerBackEnd` choices of the WebUI's provider form: `""` (automatic: the
/// provider decides) followed by every [`ProviderBackend`] in wizard order.
pub const PROVIDER_BACKEND_CHOICES: [&str; 4] =
    ["", "openai_compat", "openai_responses", "anthropic"];

/// LLM provider configuration.
///
/// The field doc comments are the help texts of the WebUI's provider form (generated
/// from this struct's JSON Schema).
#[derive(Debug, Deserialize, Serialize, Validate, Clone, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
pub struct ProviderConfig {
    /// API key for the provider. Leave it blank to use the provider's environment
    /// variable instead.
    #[serde(alias = "api_key")]
    #[garde(skip)]
    #[schemars(extend("x-secret" = true, "x-label" = "API key"))]
    pub api_key: String,

    /// Base URL of the provider's API. Leave it blank for the provider's default.
    #[serde(alias = "api_base")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "Base URL"))]
    pub api_base: Option<String>,

    /// Custom HTTP headers forwarded with every request (e.g. `APP-Code` for AiHubMix).
    #[serde(alias = "extra_headers")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "Extra headers"))]
    pub extra_headers: Option<HashMap<String, String>>,

    /// The API the provider speaks. Automatic picks it from the provider and Base URL.
    #[serde(alias = "provider_back_end", skip_serializing_if = "Option::is_none")]
    #[garde(skip)]
    #[schemars(
        with = "Option<String>",
        extend("x-label" = "API protocol", "x-choices" = PROVIDER_BACKEND_CHOICES)
    )]
    pub provider_back_end: Option<ProviderBackend>,
}

/// Which provider implementation serves a provider. The serialized names match the
/// `backend` strings of the provider registry (`providers::registry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum ProviderBackend {
    /// [`AnthropicProvider`]: the Messages API.
    #[serde(rename = "anthropic")]
    Anthropic,
    /// [`crate::providers::openai_responses_provider::OpenAIResponsesProvider`]:
    /// api.openai.com's Responses API.
    #[serde(rename = "openai_responses")]
    OpenAiResponses,
    /// [`crate::providers::openai_compat_provider::OpenAICompatProvider`]: any other
    /// Chat Completions endpoint.
    #[serde(rename = "openai_compat")]
    OpenAiCompat,
}

impl ProviderBackend {
    /// Every implementation, in the order the setup wizard offers them.
    pub const ALL: [ProviderBackend; 3] = [
        ProviderBackend::OpenAiCompat,
        ProviderBackend::OpenAiResponses,
        ProviderBackend::Anthropic,
    ];

    /// The name `config.json` uses for this implementation (`providerBackEnd`).
    pub fn config_name(self) -> &'static str {
        match self {
            ProviderBackend::Anthropic => "anthropic",
            ProviderBackend::OpenAiResponses => "openai_responses",
            ProviderBackend::OpenAiCompat => "openai_compat",
        }
    }

    /// The API this implementation speaks, for prompts and messages.
    pub fn description(self) -> &'static str {
        match self {
            ProviderBackend::Anthropic => "Anthropic Messages API",
            ProviderBackend::OpenAiResponses => "OpenAI Responses API",
            ProviderBackend::OpenAiCompat => "OpenAI Chat Completions API",
        }
    }
}

// ── ChannelsConfig ────────────────────────────────────────────────────────────

fn default_send_progress() -> bool {
    true
}

fn default_streaming() -> bool {
    true
}

fn default_send_max_retries() -> u8 {
    3
}
fn default_transcription_provider() -> Option<String> {
    Some("groq".to_string())
}

/// Configuration for chat channels.
///
/// Built-in and plugin channel configs are stored in `extra`. Each channel
/// parses its own config independently. Per-channel `"streaming": true`
/// enables streaming output (requires a `send_delta` implementation).
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelsConfig {
    /// Stream agent's text progress to the channel.
    #[serde(alias = "streaming", default = "default_streaming")]
    #[garde(skip)]
    pub streaming: bool,

    /// Stream agent's text progress to the channel.
    #[serde(alias = "send_progress")]
    #[garde(skip)]
    pub send_progress: bool,

    /// Stream tool-call hints (e.g. `read_file("…")`).
    #[serde(alias = "send_tool_hints")]
    #[garde(skip)]
    pub send_tool_hints: bool,

    /// Surface model reasoning/thinking content when a channel implements it.
    #[serde(alias = "show_reasoning")]
    #[garde(skip)]
    pub show_reasoning: bool,

    /// Force (`true`) or forbid (`false`) ASCII icons in the CLI. `None` auto-detects
    /// from `RUST_BOT_ASCII_ICONS` and the locale. Set `true` for PuTTY.
    #[serde(alias = "ascii_icons", skip_serializing_if = "Option::is_none")]
    #[garde(skip)]
    pub ascii_icons: Option<bool>,

    /// Max delivery attempts, including the initial send. Range: 0–10.
    #[serde(alias = "send_max_retries", default = "default_send_max_retries")]
    #[garde(range(min = 0, max = 10))]
    pub send_max_retries: u8,

    /// Voice transcription backend: `"groq"` or `"openai"`. `None` disables transcription.
    #[serde(
        alias = "transcription_provider",
        default = "default_transcription_provider",
        skip_serializing_if = "Option::is_none"
    )]
    #[garde(skip)]
    pub transcription_provider: Option<String>,

    /// Plugin-specific channel configs not covered by the typed fields above.
    #[serde(flatten)]
    #[garde(skip)]
    pub extra: HashMap<String, serde_json::Value>,

    /// List of allowed sender IDs.
    #[serde(alias = "allow_from")]
    #[garde(skip)]
    pub allow_from: Vec<String>,
}

impl Default for ChannelsConfig {
    fn default() -> Self {
        Self {
            send_progress: default_send_progress(),
            streaming: default_streaming(),
            send_tool_hints: true,
            show_reasoning: true,
            ascii_icons: None,
            send_max_retries: default_send_max_retries(),
            transcription_provider: default_transcription_provider(),
            extra: HashMap::new(),
            allow_from: vec!["*".to_string()],
        }
    }
}

// ── CronSchedule / DreamConfig ────────────────────────────────────────────────

/// Represents a cron-based or interval-based schedule used by Dream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CronSchedule {
    /// A standard cron expression schedule.
    Cron { expr: String, tz: String },
    /// A fixed millisecond interval schedule.
    Every { every_ms: u64 },
}

fn default_dream_interval_h() -> u32 {
    2
}
fn default_dream_max_batch_size() -> u32 {
    20
}
fn default_dream_max_iterations() -> u32 {
    10
}

/// Dream: background consolidation of the conversation history into the memory files
/// and, optionally, into skills.
///
/// The field doc comments are the help texts of the WebUI's Dream settings page
/// (generated from this struct's JSON Schema).
#[derive(Debug, Deserialize, Serialize, Validate, Clone, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-title" = "Dream settings"))]
pub struct DreamConfig {
    /// How often Dream runs on its own, in whole hours; `/dream` runs it at once.
    /// Must be ≥ 1. Default: 2.
    #[serde(alias = "interval_h", default = "default_dream_interval_h")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1), extend("x-label" = "Interval (hours)"))]
    pub interval_h: u32,

    /// Legacy cron expression override. When present, takes priority over
    /// `interval_h`. Excluded from serialised output.
    #[serde(alias = "cron", skip_serializing)]
    #[garde(skip)]
    #[schemars(skip)]
    pub cron: Option<String>,

    /// A model name for Dream, used when no Dream model preset is chosen. Empty: the
    /// main agent model. Accepts `modelOverride`, `model`, or `model_override` as JSON
    /// keys.
    #[serde(alias = "model", alias = "model_override")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "Model override"))]
    pub model_override: Option<String>,

    /// The model preset Dream uses instead of the default model. Takes precedence over
    /// the model override when set.
    #[serde(alias = "dream_model_preset")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "Model preset"))]
    pub dream_model_preset: Option<String>,

    /// Maximum history entries processed per run; a larger backlog is spread over
    /// several runs. Must be ≥ 1.
    #[serde(alias = "max_batch_size", default = "default_dream_max_batch_size")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1), extend("x-label" = "Max batch size"))]
    pub max_batch_size: u32,

    /// Maximum tool calls per Dream agent phase: the memory edits, and the skill writes
    /// when learning skills. Must be ≥ 1.
    #[serde(alias = "max_iterations", default = "default_dream_max_iterations")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1), extend("x-label" = "Max iterations"))]
    pub max_iterations: u32,

    /// Let Dream also learn skills from the history: the Consolidator keeps reusable
    /// procedures in its summaries and Dream turns them into workspace skills. They are
    /// written directly, or staged for `/skills-review` when the skills' "Require
    /// approval" (`tools.skills.requireApproval`) is on. Size limits come from
    /// `tools.skills`; its `enabled` switch is not needed. Default: `false`.
    #[serde(alias = "learn_skills")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "Learn skills"))]
    pub learn_skills: bool,
}

impl Default for DreamConfig {
    fn default() -> Self {
        Self {
            interval_h: default_dream_interval_h(),
            cron: None,
            model_override: None,
            dream_model_preset: None,
            max_batch_size: default_dream_max_batch_size(),
            max_iterations: default_dream_max_iterations(),
            learn_skills: false,
        }
    }
}

impl DreamConfig {
    const HOUR_MS: u64 = 3_600_000;

    /// Build the runtime schedule
    pub fn build_schedule(&self, timezone: &str) -> crate::cron::types::CronSchedule {
        if let Some(ref expr) = self.cron {
            return crate::cron::types::CronSchedule {
                kind: crate::cron::types::CronScheduleKind::Cron,
                expr: Some(expr.clone()),
                tz: Some(timezone.to_string()),
                ..Default::default()
            };
        }
        crate::cron::types::CronSchedule {
            kind: crate::cron::types::CronScheduleKind::Every,
            every_ms: Some(self.interval_h as i64 * Self::HOUR_MS as i64),
            ..Default::default()
        }
    }

    /// Return a human-readable schedule summary for logs and startup output.
    pub fn describe_schedule(&self) -> String {
        if let Some(ref expr) = self.cron {
            return format!("cron {expr} (legacy)");
        }
        format!("every {}h", self.interval_h)
    }
}

// ── AgentsConfig ──────────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderRetryMode {
    #[default]
    Standard,
    Persistent,
}

impl std::fmt::Display for ProviderRetryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ProviderRetryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Persistent => "persistent",
        }
    }
}

fn default_agent_workspace() -> String {
    "~/.rust-bot/workspace".to_string()
}
fn default_agent_model() -> String {
    "anthropic/claude-opus-4-6".to_string()
}
fn default_agent_provider() -> String {
    "auto".to_string()
}
fn default_agent_max_tokens() -> u32 {
    8192 * 4
}
fn default_agent_context_window_tokens() -> u64 {
    131_072
}
fn default_agent_temperature() -> f32 {
    0.1
}
fn default_agent_max_tool_iterations() -> u32 {
    100
}
fn default_agent_max_tool_result_chars() -> u32 {
    16_000
}
fn default_agent_reasoning_replay_keep_recent() -> u32 {
    crate::agent::reasoning_replay::DEFAULT_REASONING_KEEP_RECENT as u32
}
fn default_agent_current_turn_compaction() -> crate::agent::turn_compaction::CurrentTurnCompaction {
    crate::agent::turn_compaction::CurrentTurnCompaction::Off
}
/// The repetition guard is on unless a config turns it off: a looping reasoning model
/// otherwise burns the whole output budget and is re-run verbatim.
fn default_agent_repetition_guard() -> bool {
    true
}
fn default_agent_repetition_threshold() -> u32 {
    crate::providers::generation_guard::DEFAULT_REPEAT_THRESHOLD as u32
}
fn default_agent_provider_retry_mode() -> ProviderRetryMode {
    ProviderRetryMode::Standard
}
fn default_agent_reasoning_effort() -> Option<String> {
    None
}
fn default_agent_timezone() -> String {
    "UTC".to_string()
}
fn default_agent_dream_config() -> DreamConfig {
    DreamConfig::default()
}
fn default_agent_session_ttl_minutes() -> u32 {
    15
}
pub(crate) fn default_agent_session_eviction_threshold_hours() -> u32 {
    6
}
pub(crate) fn default_agent_session_eviction_cron_interval_hours() -> u32 {
    1
}
fn default_agent_idle_compact_check_interval_seconds() -> u32 {
    60
}
fn default_agent_mode() -> AgentMode {
    AgentMode::Standard
}
fn default_model_preset_provider() -> String {
    "auto".to_string()
}

/// Reasoning-effort levels a model preset (or `agents.reasoningEffort`) can choose from,
/// as offered by the setup wizard and the WebUI's Models page. `"none"` is how the
/// choice lists show "no reasoning effort": it is stored as `null`, never as `"none"`.
///
/// `xhigh` and `max` are passed through as they are where the provider takes an effort
/// level (OpenAI, Anthropic adaptive thinking); Anthropic's budget-based thinking treats
/// them as `high`.
pub const REASONING_EFFORT_CHOICES: [&str; 7] =
    ["none", "low", "medium", "high", "xhigh", "max", "adaptive"];

/// The choice that means "no reasoning effort" in [`REASONING_EFFORT_CHOICES`]; stored as `null`.
pub const REASONING_EFFORT_NONE: &str = "none";

/// Providers a model preset may name on the WebUI's Models page: exactly the names
/// `providers::factory::create_provider_for` can build (`"auto"` picks the first provider
/// that has an API key). Kept in sync with the factory by a unit test.
pub const MODEL_PRESET_PROVIDER_CHOICES: [&str; 8] = [
    "auto",
    "openai",
    "anthropic",
    "openrouter",
    "together",
    "mistral",
    "ollama",
    "custom",
];

/// A named, reusable bundle of model + provider + generation settings.
///
/// Selected as the process-wide default via `AgentsConfig::model_preset`, or
/// switched per chat session on the fly via `/model <name>`. The name
/// `"default"` is reserved: it always means "use `AgentsConfig`'s own flat
/// `model`/`provider`/... fields," for backward compatibility with configs
/// that predate presets, and must not be defined as an entry in
/// `Config::model_presets` (enforced by `validate_model_presets`).
///
/// The field doc comments are the help texts of the WebUI's model preset form
/// (generated from this struct's JSON Schema).
#[derive(Debug, Deserialize, Serialize, Validate, Clone, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelPresetConfig {
    /// Name shown for this preset in the model pickers. Empty: the preset's name is shown.
    #[serde(alias = "label")]
    #[garde(skip)]
    pub label: Option<String>,

    /// Model identifier sent to the provider, e.g. `anthropic/claude-opus-4-6` or
    /// `gpt-6.1-terra`. Required.
    // Emptiness is checked by `validate_model_presets` rather than by garde, since the
    // container-level `#[serde(default)]` attribute silently produces an empty string
    // for a missing key rather than failing to parse.
    #[serde(alias = "model")]
    #[garde(skip)]
    pub model: String,

    /// Provider that serves the model. `auto` picks the first provider with an API key
    /// (openai, openrouter, custom, anthropic, together). API keys are set per provider
    /// in the configuration file. `ollama` needs no key, but Ollama defaults to a
    /// 4096-token context: set `OLLAMA_CONTEXT_LENGTH` (or a Modelfile `num_ctx`) and
    /// match Context window tokens to it. Default: `auto`.
    #[serde(alias = "provider", default = "default_model_preset_provider")]
    #[garde(skip)]
    #[schemars(extend("x-choices" = MODEL_PRESET_PROVIDER_CHOICES))]
    pub provider: String,

    /// Maximum completion tokens per response. Default: 32768.
    #[serde(alias = "max_tokens", default = "default_agent_max_tokens")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub max_tokens: u32,

    /// Total context window of the model, in tokens. Default: 131072.
    #[serde(
        alias = "context_window_tokens",
        default = "default_agent_context_window_tokens"
    )]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub context_window_tokens: u64,

    /// Sampling temperature from 0.0 (deterministic) to 1.0 (more creative). Default: 0.1.
    #[serde(alias = "temperature", default = "default_agent_temperature")]
    #[garde(range(min = 0.0, max = 1.0))]
    #[schemars(range(min = 0.0, max = 1.0), extend("default" = 0.1))]
    pub temperature: f32,

    /// Provider-specific thinking mode. `none` disables it. Default: `none`.
    #[serde(alias = "reasoning_effort", default = "default_agent_reasoning_effort")]
    #[garde(skip)]
    #[schemars(extend("x-choices" = REASONING_EFFORT_CHOICES))]
    pub reasoning_effort: Option<String>,
}

impl Default for ModelPresetConfig {
    fn default() -> Self {
        Self {
            label: None,
            model: String::new(),
            provider: default_model_preset_provider(),
            max_tokens: default_agent_max_tokens(),
            context_window_tokens: default_agent_context_window_tokens(),
            temperature: default_agent_temperature(),
            reasoning_effort: None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentsConfig {
    #[serde(alias = "workspace", default = "default_agent_workspace")]
    #[garde(skip)]
    pub workspace: String,

    #[serde(alias = "model", default = "default_agent_model")]
    #[garde(skip)]
    pub model: String,

    // Provider name (e.g. "anthropic", "openrouter") or "auto" for auto-detection
    #[serde(alias = "provider", default = "default_agent_provider")]
    #[garde(skip)]
    pub provider: String,

    #[serde(alias = "max_tokens", default = "default_agent_max_tokens")]
    #[garde(range(min = 1))]
    pub max_tokens: u32,

    #[serde(
        alias = "context_window_tokens",
        default = "default_agent_context_window_tokens"
    )]
    #[garde(range(min = 1))]
    pub context_window_tokens: u64,

    #[serde(alias = "context_block_limit", skip_serializing)]
    #[garde(skip)]
    pub context_block_limit: Option<u32>,

    #[serde(alias = "temperature", default = "default_agent_temperature")]
    #[garde(range(min = 0.0, max = 1.0))]
    pub temperature: f32,

    #[serde(
        alias = "max_tool_iterations",
        default = "default_agent_max_tool_iterations"
    )]
    #[garde(range(min = 1))]
    pub max_tool_iterations: u32,

    #[serde(
        alias = "max_tool_result_chars",
        default = "default_agent_max_tool_result_chars"
    )]
    #[garde(range(min = 1))]
    pub max_tool_result_chars: u32,

    /// How many of the latest assistant messages keep their reasoning in the history
    /// sent to the model. Older reasoning is dropped to save context; set a very large
    /// number (for example 1000000) to turn the dropping off. Models that need their
    /// reasoning replayed (DeepSeek, Kimi, MiniMax, GLM) are never stripped.
    #[serde(
        alias = "reasoning_replay_keep_recent",
        default = "default_agent_reasoning_replay_keep_recent"
    )]
    #[garde(skip)]
    pub reasoning_replay_keep_recent: u32,

    /// `off` (default) or `clear`. With `clear`, once the prompt passes about 60% of
    /// its budget, old file contents written by `write_file` / `edit_file` and old large
    /// tool results are replaced by short stubs in the history sent to the model, so a
    /// very long single task does not outgrow the context window.
    #[serde(
        alias = "current_turn_compaction",
        default = "default_agent_current_turn_compaction"
    )]
    #[garde(skip)]
    pub current_turn_compaction: crate::agent::turn_compaction::CurrentTurnCompaction,

    /// When `true`, a model reply that starts looping (the same long line repeated many
    /// times while streaming) is stopped, discarded and retried with a corrective prompt,
    /// at most twice in a row. On by default. Applies to OpenAI-compatible and Responses
    /// providers.
    #[serde(
        alias = "repetition_guard",
        default = "default_agent_repetition_guard"
    )]
    #[garde(skip)]
    pub repetition_guard: bool,

    /// Repetitions of one line in reasoning text that trip the repetition guard. Visible
    /// content uses twice this value. Values below 2 behave as 2.
    #[serde(
        alias = "repetition_threshold",
        default = "default_agent_repetition_threshold"
    )]
    #[garde(skip)]
    pub repetition_threshold: u32,

    #[serde(
        alias = "provider_retry_mode",
        default = "default_agent_provider_retry_mode"
    )]
    #[garde(skip)]
    pub provider_retry_mode: ProviderRetryMode,

    /// Enables LLM thinking mode. Accepted values vary by provider:
    /// `"low"`, `"medium"`, `"high"`, `"adaptive"`, etc.
    #[serde(alias = "reasoning_effort", default = "default_agent_reasoning_effort")]
    #[garde(skip)]
    pub reasoning_effort: Option<String>,

    #[serde(alias = "timezone", default = "default_agent_timezone")]
    #[garde(skip)]
    pub timezone: String,

    #[serde(alias = "dream", default = "default_agent_dream_config")]
    #[garde(skip)]
    pub dream: DreamConfig,

    /// Auto-compact idle threshold in minutes (0 = disabled). Matches
    /// nanobot's `AgentDefaults.session_ttl_minutes`, whose canonical JSON
    /// name is `idleCompactAfterMinutes` (its own field name, camelCased,
    /// is accepted too for tolerance).
    #[serde(
        alias = "session_ttl_minutes",
        alias = "idleCompactAfterMinutes",
        alias = "idle_compact_after_minutes",
        default = "default_agent_session_ttl_minutes"
    )]
    #[garde(skip)]
    pub session_ttl_minutes: u32,

    /// Hours without use after which a session is dropped from the in-memory
    /// cache (not deleted from disk). Canonical JSON name is
    /// `sessionEvictionThresholdHours`. `0` disables cache cleanup.
    #[serde(
        alias = "session_eviction_threshold_hours",
        default = "default_agent_session_eviction_threshold_hours"
    )]
    #[garde(skip)]
    pub session_eviction_threshold_hours: u32,

    /// How often (hours) to scan the session cache and drop unused entries.
    /// Canonical JSON name is `sessionEvictionCronIntervalHours`.
    /// `0` disables the cleanup job.
    #[serde(
        alias = "session_eviction_cron_interval_hours",
        default = "default_agent_session_eviction_cron_interval_hours"
    )]
    #[garde(skip)]
    pub session_eviction_cron_interval_hours: u32,

    /// Minimum interval in seconds between scans for idle sessions.
    #[serde(
        alias = "idle_compact_check_interval_seconds",
        default = "default_agent_idle_compact_check_interval_seconds"
    )]
    #[garde(skip)]
    pub idle_compact_check_interval_seconds: u32,

    /// Name of a `model_presets` entry to use as the process-wide default.
    /// `None` or `"default"` both mean: use this struct's own flat
    /// `model`/`provider`/... fields (the implicit, backward-compatible
    /// `"default"` preset).
    #[serde(alias = "model_preset")]
    #[garde(skip)]
    pub model_preset: Option<String>,

    /// Process-wide default agent composition (`standard`, `minimal` or `no_mcp`).
    /// Sessions may override this via `/mode` / `set_mode`.
    #[serde(alias = "mode", default = "default_agent_mode")]
    #[garde(skip)]
    pub mode: AgentMode,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            workspace: default_agent_workspace(),
            model: default_agent_model(),
            provider: default_agent_provider(),
            max_tokens: default_agent_max_tokens(),
            context_window_tokens: default_agent_context_window_tokens(),
            context_block_limit: None,
            temperature: default_agent_temperature(),
            max_tool_iterations: default_agent_max_tool_iterations(),
            max_tool_result_chars: default_agent_max_tool_result_chars(),
            reasoning_replay_keep_recent: default_agent_reasoning_replay_keep_recent(),
            current_turn_compaction: default_agent_current_turn_compaction(),
            repetition_guard: default_agent_repetition_guard(),
            repetition_threshold: default_agent_repetition_threshold(),
            provider_retry_mode: default_agent_provider_retry_mode(),
            reasoning_effort: None,
            timezone: default_agent_timezone(),
            dream: default_agent_dream_config(),
            session_ttl_minutes: default_agent_session_ttl_minutes(),
            idle_compact_check_interval_seconds: default_agent_idle_compact_check_interval_seconds(
            ),
            session_eviction_threshold_hours: default_agent_session_eviction_threshold_hours(),
            session_eviction_cron_interval_hours:
                default_agent_session_eviction_cron_interval_hours(),
            model_preset: None,
            mode: default_agent_mode(),
        }
    }
}

// ── ProvidersConfig ───────────────────────────────────────────────────────────

/// Configuration for all LLM providers.
///
/// Each field holds the credentials and endpoint settings for one provider.
/// All fields default to an empty `ProviderConfig` so missing sections in the
/// config file are silently filled in with safe no-op values.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
pub struct ProvidersConfig {
    /// Any OpenAI-compatible endpoint (custom deployments, local models, etc.).
    #[serde(alias = "custom")]
    #[garde(dive)]
    pub custom: ProviderConfig,

    /// Azure OpenAI — the `model` field is the deployment name.
    #[serde(alias = "azure_openai")]
    #[garde(dive)]
    pub azure_openai: ProviderConfig,

    /// Anthropic (Claude) provider.
    #[serde(alias = "anthropic")]
    #[garde(dive)]
    pub anthropic: ProviderConfig,

    /// OpenAI provider.
    #[serde(alias = "openai")]
    #[garde(dive)]
    pub openai: ProviderConfig,

    /// OpenRouter provider.
    #[serde(alias = "openrouter")]
    #[garde(dive)]
    pub openrouter: ProviderConfig,

    /// Gemini provider.
    #[serde(alias = "gemini")]
    #[garde(dive)]
    pub gemini: ProviderConfig,

    /// Groq provider.
    #[serde(alias = "groq")]
    #[garde(dive)]
    pub groq: ProviderConfig,

    #[serde(alias = "together")]
    #[garde(dive)]
    pub together: ProviderConfig,

    #[serde(alias = "mistral")]
    #[garde(dive)]
    pub mistral: ProviderConfig,

    #[serde(alias = "ollama")]
    #[garde(dive)]
    pub ollama: ProviderConfig,

    /// Named OpenAI-compatible, Responses or Anthropic endpoints added from the
    /// WebUI's Providers page. Model presets select one by its name. Names are
    /// checked by [`validate_custom_provider_names`].
    #[serde(
        alias = "custom_providers",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    #[garde(dive)]
    pub custom_providers: BTreeMap<String, ProviderConfig>,
}

impl ProvidersConfig {
    /// Return the [`ProviderConfig`] for the given provider name (e.g. `"openai"`).
    ///
    /// This is the Rust equivalent of Python's `getattr(self.providers, spec.name, None)`.
    pub fn get_by_name(&self, name: &str) -> Option<&ProviderConfig> {
        match name {
            "custom" => Some(&self.custom),
            "azure_openai" => Some(&self.azure_openai),
            "anthropic" => Some(&self.anthropic),
            "openai" => Some(&self.openai),
            "openrouter" => Some(&self.openrouter),
            "gemini" => Some(&self.gemini),
            "groq" => Some(&self.groq),
            "together" => Some(&self.together),
            "mistral" => Some(&self.mistral),
            "ollama" => Some(&self.ollama),
            other => self.custom_providers.get(other),
        }
    }

    /// Mutable counterpart of [`ProvidersConfig::get_by_name`], with the same lookup
    /// order: built-in slots first, then the named custom providers.
    pub fn get_by_name_mut(&mut self, name: &str) -> Option<&mut ProviderConfig> {
        match name {
            "custom" => Some(&mut self.custom),
            "azure_openai" => Some(&mut self.azure_openai),
            "anthropic" => Some(&mut self.anthropic),
            "openai" => Some(&mut self.openai),
            "openrouter" => Some(&mut self.openrouter),
            "gemini" => Some(&mut self.gemini),
            "groq" => Some(&mut self.groq),
            "together" => Some(&mut self.together),
            "mistral" => Some(&mut self.mistral),
            "ollama" => Some(&mut self.ollama),
            other => self.custom_providers.get_mut(other),
        }
    }

    /// Every provider slot with its config key (`"openrouter"`, `"azureOpenai"`, ...), mutably.
    ///
    /// Keys are the camelCase names under `providers` in `config.json`.
    pub fn named_slots_mut(&mut self) -> [(&'static str, &mut ProviderConfig); 10] {
        [
            ("custom", &mut self.custom),
            ("azureOpenai", &mut self.azure_openai),
            ("anthropic", &mut self.anthropic),
            ("openai", &mut self.openai),
            ("openrouter", &mut self.openrouter),
            ("gemini", &mut self.gemini),
            ("groq", &mut self.groq),
            ("together", &mut self.together),
            ("mistral", &mut self.mistral),
            ("ollama", &mut self.ollama),
        ]
    }
}

// ── HeartbeatConfig ───────────────────────────────────────────────────────────

fn default_heartbeat_enabled() -> bool {
    true
}
fn default_heartbeat_interval_s() -> u64 {
    30 * 60
}
fn default_heartbeat_keep_recent_messages() -> u32 {
    8
}

/// Heartbeat service configuration.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct HeartbeatConfig {
    /// Whether the heartbeat service is active.
    #[serde(alias = "enabled", default = "default_heartbeat_enabled")]
    #[garde(skip)]
    pub enabled: bool,

    /// Interval between heartbeats in seconds. Default: 1800 (30 minutes).
    #[serde(alias = "interval_s", default = "default_heartbeat_interval_s")]
    #[garde(range(min = 1))]
    pub interval_s: u64,

    /// Number of recent messages to retain for context. Default: 8.
    #[serde(
        alias = "keep_recent_messages",
        default = "default_heartbeat_keep_recent_messages"
    )]
    #[garde(range(min = 1))]
    pub keep_recent_messages: u32,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: default_heartbeat_enabled(),
            interval_s: default_heartbeat_interval_s(),
            keep_recent_messages: default_heartbeat_keep_recent_messages(),
        }
    }
}

// ── JwtConfig ──────────────────────────────────────────────────────────────────

fn jwt_enabled() -> bool {
    false
}

fn default_jwt_private_key_path() -> String {
    "./.rust-bot/credentials/private_key.pem".to_string()
}

fn default_jwt_public_key_path() -> String {
    "./.rust-bot/credentials/public_key.pem".to_string()
}

fn default_jwt_iss() -> String {
    "rust-bot".to_string()
}

fn default_jwt_aud() -> String {
    DEFAULT_AUD.to_string()
}

fn validate_jwt_aud_when_enabled(value: &JwtConfig, _ctx: &()) -> garde::Result {
    if value.enabled && value.aud.trim().is_empty() {
        return Err(garde::Error::new(
            "aud must be non-empty when JWT is enabled",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct JwtConfig {
    /// Whether the JWT service is active.
    #[serde(alias = "enabled", default = "jwt_enabled")]
    pub enabled: bool,

    /// Path to the Ed25519 private key PEM (used for minting tokens).
    #[serde(alias = "private_key_path")]
    pub private_key_path: String,

    /// Path to the Ed25519 public key PEM (used for validating tokens).
    #[serde(alias = "public_key_path")]
    pub public_key_path: String,

    /// JWT issuer claim. Default: `rust-bot`.
    #[serde(alias = "iss", default = "default_jwt_iss")]
    pub iss: String,

    /// JWT audience claim. Empty means omit on mint; required non-empty when enabled.
    #[serde(alias = "aud", default = "default_jwt_aud")]
    pub aud: String,
}

impl Default for JwtConfig {
    fn default() -> Self {
        Self {
            enabled: jwt_enabled(),
            private_key_path: default_jwt_private_key_path(),
            public_key_path: default_jwt_public_key_path(),
            iss: default_jwt_iss(),
            aud: default_jwt_aud(),
        }
    }
}

impl Validate for JwtConfig {
    type Context = ();

    fn validate_into(
        &self,
        ctx: &Self::Context,
        parent: &mut dyn FnMut() -> garde::Path,
        report: &mut garde::Report,
    ) {
        if let Err(err) = validate_jwt_aud_when_enabled(self, ctx) {
            report.append(parent().join("aud"), err);
        }
    }
}

// ── ApiConfig ─────────────────────────────────────────────────────────────────

fn default_api_host() -> String {
    "127.0.0.1".to_string()
}

fn default_api_port() -> u16 {
    8900
}

fn default_api_timeout() -> f64 {
    120.0
}

fn default_users_file() -> String {
    "./.rust-bot/users.json".to_string()
}

fn cors_enabled() -> bool {
    true
}

fn default_cors_origins() -> Vec<String> {
    vec!["*".to_string()]
}

/// Cross-Origin Resource Sharing (CORS) settings for the API server.
///
/// When `enabled` is true, browsers on other origins can call the API.
/// Use `origins: ["*"]` (the default) to allow any origin, or list specific
/// origins such as `["https://app.example.com"]` for tighter control.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct CorsConfig {
    /// Whether CORS middleware is active. Default: `true`.
    #[serde(alias = "enabled", default = "cors_enabled")]
    #[garde(skip)]
    pub enabled: bool,

    /// Allowed origins. `"*"` (or an empty list) allows any origin.
    #[serde(alias = "origins", default = "default_cors_origins")]
    #[garde(skip)]
    pub origins: Vec<String>,
}

impl Default for CorsConfig {
    fn default() -> Self {
        Self {
            enabled: cors_enabled(),
            origins: default_cors_origins(),
        }
    }
}

/// OpenAI-compatible API server configuration.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct ApiConfig {
    /// Bind address for the API server. Defaults to local-only `127.0.0.1`.
    #[serde(alias = "host", default = "default_api_host")]
    #[garde(skip)]
    pub host: String,

    /// TCP port the server listens on. Default: 8900.
    #[serde(alias = "port", default = "default_api_port")]
    #[garde(range(min = 1, max = 65535))]
    pub port: u16,

    /// Per-request timeout in seconds. Default: 120.0.
    #[serde(alias = "timeout", default = "default_api_timeout")]
    #[garde(range(min = 0.0))]
    pub timeout: f64,

    /// JWT service configuration.
    #[serde(alias = "jwt")]
    #[garde(dive)]
    pub jwt: JwtConfig,

    /// User registry file path.
    #[serde(alias = "users_file", default = "default_users_file")]
    #[garde(skip)]
    pub users_file: String,

    /// CORS configuration for browser clients on other origins.
    #[serde(alias = "cors")]
    #[garde(dive)]
    pub cors: CorsConfig,

    /// Directory of pre-built web-chat static assets (`index.html`, JS,
    /// WASM) to serve alongside the API. When unset, the CLI falls back
    /// to `./web` if that directory exists; otherwise the API runs
    /// without serving a web UI.
    #[serde(alias = "web_root", default)]
    #[garde(skip)]
    pub web_root: Option<String>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            host: default_api_host(),
            port: default_api_port(),
            timeout: default_api_timeout(),
            jwt: JwtConfig::default(),
            users_file: default_users_file(),
            cors: CorsConfig::default(),
            web_root: None,
        }
    }
}

// ── GatewayConfig ─────────────────────────────────────────────────────────────

fn default_gateway_host() -> String {
    "0.0.0.0".to_string()
}
fn default_gateway_port() -> u16 {
    18790
}
fn default_shutdown_grace_secs() -> u64 {
    8
}

/// Gateway/server configuration.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayConfig {
    /// Bind address for the gateway. Defaults to `0.0.0.0` (all interfaces).
    #[serde(alias = "host", default = "default_gateway_host")]
    #[garde(skip)]
    pub host: String,

    /// TCP port the gateway listens on. Default: 18790.
    #[serde(alias = "port", default = "default_gateway_port")]
    #[garde(range(min = 1, max = 65535))]
    pub port: u16,

    /// Heartbeat service configuration.
    #[serde(alias = "heartbeat")]
    #[garde(dive)]
    pub heartbeat: HeartbeatConfig,

    /// Directory of pre-built websockets-chat static assets (`index.html`,
    /// JS, WASM) to serve alongside the combined login + WebSocket gateway
    /// server. When unset, the gateway serves the UI compiled into the
    /// binary. Set this (or pass `--web-root`) to override with an on-disk
    /// Trunk build. Unlike `ApiConfig::web_root`, there is no implicit
    /// `./web` fallback — that folder is the REST UI.
    #[serde(alias = "web_root", default)]
    #[garde(skip)]
    pub web_root: Option<String>,

    /// Strapi admin JWT exchange for the combined gateway (`POST /v1/sso/strapi`).
    /// Empty `strapiUrl` disables the route's verification target (handler
    /// returns 500 until configured).
    #[serde(alias = "strapi_sso", default)]
    #[garde(dive)]
    pub strapi_sso: StrapiSsoConfig,

    /// Seconds the gateway waits for in-flight turns to finish after SIGTERM /
    /// Ctrl-C before aborting them (aborted turns resume on the next start).
    /// `0` aborts immediately. Default: 8 (under Docker's 10 s `stop` timeout).
    #[serde(alias = "shutdown_grace_secs", default = "default_shutdown_grace_secs")]
    #[garde(skip)]
    pub shutdown_grace_secs: u64,
}

/// Config for exchanging a Strapi admin JWT for a rust-bot WebUI JWT.
#[derive(Debug, Deserialize, Serialize, Validate, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct StrapiSsoConfig {
    /// Base URL of the Strapi instance used to validate admin JWTs via
    /// `GET {strapiUrl}/admin/users/me`. Must not be taken from the client.
    #[serde(alias = "strapi_url", default)]
    #[garde(skip)]
    pub strapi_url: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: default_gateway_host(),
            port: default_gateway_port(),
            heartbeat: HeartbeatConfig::default(),
            web_root: None,
            strapi_sso: StrapiSsoConfig::default(),
            shutdown_grace_secs: default_shutdown_grace_secs(),
        }
    }
}

// ── WebSearchConfig ───────────────────────────────────────────────────────────

/// Search backend used by the `web_search` tool.
///
/// `ExaFree` (Exa's keyless MCP endpoint) is the default; it and `DuckDuckGo`
/// require no registration/API key. `Brave` and `Exa` require an API key (read
/// from `BRAVE_API_KEY` / `EXA_API_KEY` respectively, or the `api_key` config
/// field). See `WebSearchTool::execute` in `src/agent/tools/web.rs` for the
/// dispatch logic.
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchProvider {
    /// DuckDuckGo Instant Answer API. No registration/API key required.
    DuckDuckGo,
    /// Requires a Brave Search API key.
    Brave,
    /// Requires an Exa API key.
    Exa,
    /// Exa's keyless MCP endpoint (`mcp.exa.ai`) — the default. Rate-limited.
    #[default]
    #[serde(rename = "exa_free", alias = "exafree")]
    ExaFree,
}

impl std::fmt::Display for WebSearchProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl WebSearchProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "duckduckgo",
            Self::Brave => "brave",
            Self::Exa => "exa",
            Self::ExaFree => "exa_free",
        }
    }
}

fn default_web_search_provider() -> WebSearchProvider {
    WebSearchProvider::ExaFree
}
fn default_web_search_max_results() -> u32 {
    20
}
fn default_web_search_timeout() -> u32 {
    30
}

/// Web search tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(inline)]
pub struct WebSearchConfig {
    /// Search backend: `"exa_free"` (default, no registration required),
    /// `"duckduckgo"` (no registration required), `"brave"`, or `"exa"`.
    #[serde(alias = "provider", default = "default_web_search_provider")]
    #[garde(skip)]
    #[schemars(
        with = "String",
        extend("x-choices" = ["exa_free", "duckduckgo", "brave", "exa"])
    )]
    pub provider: WebSearchProvider,

    /// API key for providers that require authentication. Empty falls back to
    /// `BRAVE_API_KEY` or `EXA_API_KEY`.
    #[serde(alias = "api_key")]
    #[garde(skip)]
    #[schemars(extend("x-secret" = true))]
    pub api_key: String,

    /// Base URL override for providers that support a custom endpoint.
    #[serde(alias = "base_url")]
    #[garde(skip)]
    pub base_url: String,

    /// Maximum number of results to return per query. Default: 5.
    #[serde(alias = "max_results", default = "default_web_search_max_results")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub max_results: u32,

    /// Wall-clock timeout in seconds for each search operation. Default: 30.
    #[serde(alias = "timeout", default = "default_web_search_timeout")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub timeout: u32,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            provider: default_web_search_provider(),
            api_key: String::new(),
            base_url: String::new(),
            max_results: default_web_search_max_results(),
            timeout: default_web_search_timeout(),
        }
    }
}

// ── WebToolsConfig ────────────────────────────────────────────────────────────

fn default_web_tools_enable() -> bool {
    true
}

fn default_web_tools_timeout() -> u32 {
    60
}

/// Web tools configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend(
    "x-editable" = true,
    "x-title" = "Web",
    "x-tools" = ["web_search", "web_fetch"]
))]
pub struct WebToolsConfig {
    /// Enable or disable the web tools entirely. Default: `true`.
    #[serde(alias = "enable", default = "default_web_tools_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// Optional HTTP or SOCKS5 proxy URL used for all web requests.
    /// Examples: `"http://127.0.0.1:7890"`, `"socks5://127.0.0.1:1080"`.
    #[serde(alias = "proxy")]
    #[garde(skip)]
    pub proxy: Option<String>,

    /// Timeout for web requests in seconds. Default: 60.
    /// Examples: `30`, `60`, `120`.
    #[serde(alias = "timeout", default = "default_web_tools_timeout")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub timeout: u32,

    /// Web search backend configuration.
    #[serde(alias = "search")]
    #[garde(dive)]
    pub search: WebSearchConfig,
}

impl Default for WebToolsConfig {
    fn default() -> Self {
        Self {
            enable: default_web_tools_enable(),
            proxy: None,
            timeout: default_web_tools_timeout(),
            search: WebSearchConfig::default(),
        }
    }
}

fn default_gmail_tool_enable() -> bool {
    false
}

fn default_gmail_max_results() -> u32 {
    20
}

fn default_gmail_token_cache_path() -> String {
    "~/.rust-bot/credentials/token_cache.json".to_string()
}

fn default_gmail_client_secret_path() -> String {
    "~/.rust-bot/credentials/client_secret.json".to_string()
}

fn default_ocr_tool_enable() -> bool {
    false
}

fn default_ocr_tool_model() -> String {
    AnthropicProvider::DEFAULT_MODEL.to_string()
}

fn default_ocr_tool_base_url() -> String {
    AnthropicProvider::DEFAULT_API_BASE.to_string()
}

fn default_ocr_tool_provider() -> OcrProvider {
    OcrProvider::Anthropic
}

fn default_ocr_tool_api_key() -> String {
    String::new()
}

fn default_docx_tool_enable() -> bool {
    false
}

// ── GmailToolConfig ───────────────────────────────────────────────────────────

/// Gmail Tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend(
    "x-editable" = true,
    "x-title" = "Gmail",
    "x-tools" = ["gmail", "gmail_email_send", "gmail_email_download"]
))]
pub struct GmailToolConfig {
    /// Enable or disable the Gmail Tool. Default: `false`.
    #[serde(alias = "enable", default = "default_gmail_tool_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// OAuth client secret file (client_secret.json). Default: `~/.rust-bot/credentials/client_secret.json`.
    #[serde(
        alias = "client_secret_path",
        default = "default_gmail_client_secret_path"
    )]
    #[garde(skip)]
    pub client_secret_path: String,

    /// OAuth token cache file (refresh/access tokens). Default: `~/.rust-bot/credentials/token_cache.json`.
    #[serde(alias = "token_cache_path", default = "default_gmail_token_cache_path")]
    #[garde(skip)]
    pub token_cache_path: String,

    /// Maximum number of results to return per query. Default: 20.
    #[serde(alias = "max_results", default = "default_gmail_max_results")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub max_results: u32,
}

impl GmailToolConfig {
    pub fn token_cache_path(&self) -> PathBuf {
        PathBuf::from(expand_tilde_path(&self.token_cache_path).as_ref())
    }

    pub fn client_secret_path(&self) -> PathBuf {
        PathBuf::from(expand_tilde_path(&self.client_secret_path).as_ref())
    }
}

impl Default for GmailToolConfig {
    fn default() -> Self {
        Self {
            enable: default_gmail_tool_enable(),
            token_cache_path: default_gmail_token_cache_path(),
            client_secret_path: default_gmail_client_secret_path(),
            max_results: default_gmail_max_results(),
        }
    }
}

// ── ImapToolConfig ────────────────────────────────────────────────────────────

fn default_imap_tool_enable() -> bool {
    false
}

fn default_imap_max_results() -> u32 {
    20
}

fn default_imap_port() -> u16 {
    993
}

fn default_imap_tls() -> bool {
    true
}

fn default_imap_mailbox() -> String {
    "INBOX".to_string()
}

/// One IMAP mailbox login of the read-only IMAP tools (`tools.imap.accounts.<name>`).
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImapAccountConfig {
    /// Host name of the IMAP server, e.g. `imap.gmail.com`.
    pub host: String,
    /// Port of the IMAP server (993 for TLS, 143 without). Default: 993.
    #[serde(default = "default_imap_port")]
    pub port: u16,
    /// Connect over implicit TLS. Default: `true`.
    #[serde(default = "default_imap_tls")]
    pub tls: bool,
    /// Login name, usually the mailbox address.
    pub username: String,
    /// Password or app password. `${VAR}` reads it from an environment variable.
    pub password: String,
    /// Mailbox used when a tool call names none. Default: `INBOX`.
    #[serde(default = "default_imap_mailbox")]
    pub mailbox: String,
}

impl Default for ImapAccountConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_imap_port(),
            tls: default_imap_tls(),
            username: String::new(),
            password: String::new(),
            mailbox: default_imap_mailbox(),
        }
    }
}

// Hand-written so that the password never reaches a log line (the tool config is logged).
impl std::fmt::Debug for ImapAccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImapAccountConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    "<empty>"
                } else {
                    "<redacted>"
                },
            )
            .field("mailbox", &self.mailbox)
            .finish()
    }
}

/// Read-only IMAP tools configuration: several named mailbox accounts.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend(
    "x-editable" = true,
    "x-title" = "IMAP",
    "x-tools" = [
        "imap_accounts",
        "imap_email_list",
        "imap_email_search",
        "imap_email_read",
        "imap_email_download"
    ]
))]
pub struct ImapToolConfig {
    /// Enable or disable the IMAP tools. Accounts are defined in the config file
    /// under `tools.imap.accounts`. Default: `false`.
    #[serde(alias = "enable", default = "default_imap_tool_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// Maximum number of messages to return per list or search. Default: 20.
    #[serde(alias = "max_results", default = "default_imap_max_results")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub max_results: u32,

    /// Folder that downloaded messages and attachments are saved in. Blank means
    /// `emails/imap` inside the workspace.
    #[serde(alias = "download_dir")]
    #[garde(skip)]
    pub download_dir: String,

    /// Mailbox logins by name (for example `work`, `personal`). Edited in the
    /// config file only.
    #[garde(skip)]
    #[schemars(skip)]
    pub accounts: BTreeMap<String, ImapAccountConfig>,
}

impl ImapToolConfig {
    /// Names of the configured accounts, in alphabetical order.
    pub fn account_names(&self) -> Vec<&str> {
        self.accounts.keys().map(String::as_str).collect()
    }

    /// The account a tool call refers to. `requested` may be omitted when exactly
    /// one account is configured. An unknown name is an error that lists the valid ones.
    pub fn resolve_account(
        &self,
        requested: Option<&str>,
    ) -> Result<(&str, &ImapAccountConfig), String> {
        let valid_names = || self.account_names().join(", ");
        match requested.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => self
                .accounts
                .get_key_value(name)
                .map(|(name, account)| (name.as_str(), account))
                .ok_or_else(|| {
                    format!(
                        "Error: unknown IMAP account '{name}'. Valid accounts: {}",
                        valid_names()
                    )
                }),
            None if self.accounts.len() == 1 => {
                let (name, account) = self.accounts.iter().next().expect("one account");
                Ok((name.as_str(), account))
            }
            None => Err(format!(
                "Error: 'account' is required. Valid accounts: {}",
                valid_names()
            )),
        }
    }

    /// Where downloads go: `download_dir` (with `~` expanded), else `emails/imap` in `workspace`.
    pub fn download_root(&self, workspace: &Path) -> PathBuf {
        let configured = self.download_dir.trim();
        if configured.is_empty() {
            workspace.join("emails").join("imap")
        } else {
            PathBuf::from(expand_tilde_path(configured).as_ref())
        }
    }
}

impl Default for ImapToolConfig {
    fn default() -> Self {
        Self {
            enable: default_imap_tool_enable(),
            max_results: default_imap_max_results(),
            download_dir: String::new(),
            accounts: BTreeMap::new(),
        }
    }
}

// ── DocxToolConfig ───────────────────────────────────────────────────────────

/// DOCX conversion tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-editable" = true, "x-title" = "DOCX conversion", "x-tools" = ["docx"]))]
pub struct DocxToolConfig {
    /// Enable or disable the DOCX conversion tool. Default: `false`.
    #[serde(alias = "enable", default = "default_docx_tool_enable")]
    #[garde(skip)]
    pub enable: bool,
}

impl Default for DocxToolConfig {
    fn default() -> Self {
        Self {
            enable: default_docx_tool_enable(),
        }
    }
}

// ── QuestionToolConfig ───────────────────────────────────────────────────────

fn default_question_tool_enabled() -> bool {
    true
}

/// Seconds a question waits for an answer by default (10 minutes).
fn default_question_tool_timeout_seconds() -> u64 {
    600
}

/// Question Tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-editable" = true, "x-title" = "Question", "x-tools" = ["question"]))]
pub struct QuestionToolConfig {
    /// Enable or disable the question tool. Default: `true`.
    #[serde(alias = "enable", default = "default_question_tool_enabled")]
    #[garde(skip)]
    pub enabled: bool,

    /// Seconds a question waits for the user's answer before the agent is told
    /// it was cancelled and carries on. Must be ≥ 1. Default: 600.
    #[serde(
        alias = "timeout_seconds",
        default = "default_question_tool_timeout_seconds"
    )]
    #[garde(range(min = 1))]
    pub timeout_seconds: u64,
}

impl Default for QuestionToolConfig {
    fn default() -> Self {
        Self {
            enabled: default_question_tool_enabled(),
            timeout_seconds: default_question_tool_timeout_seconds(),
        }
    }
}

// ── SkillsToolConfig ─────────────────────────────────────────────────────────

/// Smallest accepted `maxSkillChars`: room for frontmatter plus a useful body.
pub const MIN_SKILL_CHARS: usize = 1_000;

/// Smallest accepted `maxDescriptionChars`: room for one short trigger sentence.
pub const MIN_SKILL_DESCRIPTION_CHARS: usize = 16;

/// Default size limit of a skill's `SKILL.md` and of each supporting file
/// (~36k tokens).
fn default_max_skill_chars() -> usize {
    100_000
}

/// Default size limit of a skill's frontmatter `description`.
fn default_max_skill_description_chars() -> usize {
    1_024
}

/// Self-learnt skills: the `skill_manage` tool and the guidance telling the
/// agent when to record what it learnt as a skill.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-editable" = true, "x-title" = "Skills", "x-tools" = ["skill_manage"]))]
pub struct SkillsToolConfig {
    /// Let the agent create and update its own skills while it works (registers
    /// `skill_manage` and adds the learning guidance to the system prompt).
    /// Default: `false`.
    #[serde(alias = "enable")]
    #[garde(skip)]
    pub enabled: bool,

    /// Ask the user before every `skill_manage` call, even when
    /// `confirmBeforeExecute` is off. A call nobody can be asked about (e.g. a
    /// turn from email) is denied. Skills Dream learns are staged for
    /// `/skills-review` instead of written. Default: `false`.
    #[serde(alias = "require_approval")]
    #[garde(skip)]
    pub require_approval: bool,

    /// Size limit, in characters, of a `SKILL.md` and of each supporting file.
    /// Must be ≥ 1000. Default: 100000.
    #[serde(alias = "max_skill_chars", default = "default_max_skill_chars")]
    #[garde(range(min = MIN_SKILL_CHARS))]
    #[schemars(range(min = 1000), extend("x-label" = "Max skill characters"))]
    pub max_skill_chars: usize,

    /// Size limit, in characters, of a skill's frontmatter `description`.
    /// Must be ≥ 16. Default: 1024.
    #[serde(
        alias = "max_description_chars",
        default = "default_max_skill_description_chars"
    )]
    #[garde(range(min = MIN_SKILL_DESCRIPTION_CHARS))]
    #[schemars(range(min = 16), extend("x-label" = "Max description characters"))]
    pub max_description_chars: usize,
}

impl Default for SkillsToolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            require_approval: false,
            max_skill_chars: default_max_skill_chars(),
            max_description_chars: default_max_skill_description_chars(),
        }
    }
}

impl SkillsToolConfig {
    /// Whether `skill_manage` calls need their own approval prompt: the feature
    /// is on, approval is requested, and `confirmBeforeExecute` does not already
    /// ask for every tool.
    pub fn needs_scoped_approval(&self, confirm_before_execute: bool) -> bool {
        self.enabled && self.require_approval && !confirm_before_execute
    }
}

// ── ImageGenerationToolConfig ───────────────────────────────────────────────────────────

fn default_image_generation_tool_enable() -> bool {
    false
}

fn default_image_generation_tool_model() -> String {
    "openai/gpt-image-2".to_string()
}

fn default_image_generation_tool_api_key() -> String {
    String::new()
}

fn default_image_generation_tool_base_url() -> String {
    "https://openrouter.ai/api/v1/images".to_string()
}

fn default_image_generation_tool_size() -> String {
    String::new()
}

fn default_image_generation_tool_quality() -> String {
    String::new()
}

/// Image Generation Tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend(
    "x-editable" = true,
    "x-title" = "Image generation",
    "x-tools" = ["image_generation"]
))]
pub struct ImageGenerationToolConfig {
    /// Enable or disable the Image Generation Tool. Default: `false`.
    #[serde(alias = "enable", default = "default_image_generation_tool_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// Model to use for image generation. Default: `"openai/gpt-image-2"`.
    #[serde(alias = "model", default = "default_image_generation_tool_model")]
    #[garde(skip)]
    pub model: String,

    /// API key for the image generation tool. Falls back to `OPENROUTER_API_KEY` when empty. Default: `""`.
    #[serde(alias = "api_key", default = "default_image_generation_tool_api_key")]
    #[garde(skip)]
    #[schemars(extend("x-secret" = true, "x-env-var" = "OPENROUTER_API_KEY"))]
    pub api_key: String,

    /// API base URL for image generation requests. Default: `"https://openrouter.ai/api/v1/images"`.
    #[serde(alias = "base_url", default = "default_image_generation_tool_base_url")]
    #[garde(skip)]
    pub base_url: String,

    /// Default image size (tier such as `"1K"`/`"2K"` or explicit pixels such as `"1024x1024"`).
    /// Empty means omit from the request. Default: `""`.
    #[serde(alias = "size", default = "default_image_generation_tool_size")]
    #[garde(skip)]
    pub size: String,

    /// Default rendering quality (`"auto"`, `"low"`, `"medium"`, or `"high"`).
    /// Empty means omit from the request. Default: `""`.
    #[serde(alias = "quality", default = "default_image_generation_tool_quality")]
    #[garde(skip)]
    #[schemars(extend("x-choices" = ["", "auto", "low", "medium", "high"]))]
    pub quality: String,
}

impl Default for ImageGenerationToolConfig {
    fn default() -> Self {
        Self {
            enable: default_image_generation_tool_enable(),
            model: default_image_generation_tool_model(),
            api_key: default_image_generation_tool_api_key(),
            base_url: default_image_generation_tool_base_url(),
            size: default_image_generation_tool_size(),
            quality: default_image_generation_tool_quality(),
        }
    }
}

// ── ExecToolConfig ────────────────────────────────────────────────────────────

fn default_exec_tool_enable() -> bool {
    true
}
fn default_exec_tool_timeout() -> u32 {
    60
}

/// Shell exec tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-editable" = true, "x-title" = "Shell", "x-tools" = ["shell"]))]
pub struct ExecToolConfig {
    /// Enable or disable the shell exec tool. Default: `true`.
    #[serde(alias = "enable", default = "default_exec_tool_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// Command execution timeout in seconds. Default: 60.
    #[serde(alias = "timeout", default = "default_exec_tool_timeout")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub timeout: u32,

    /// Extra directories appended to `PATH` inside the subprocess.
    #[serde(alias = "path_append")]
    #[garde(skip)]
    pub path_append: String,

    /// Sandbox backend: `""` (none) or `"bwrap"` (Bubblewrap).
    #[serde(alias = "sandbox")]
    #[garde(skip)]
    #[schemars(extend("x-choices" = ["", "bwrap"]))]
    pub sandbox: String,
}

impl Default for ExecToolConfig {
    fn default() -> Self {
        Self {
            enable: default_exec_tool_enable(),
            timeout: default_exec_tool_timeout(),
            path_append: String::new(),
            sandbox: String::new(),
        }
    }
}

// ── OcrToolConfig ───────────────────────────────────────────────────────────

/// LLM provider for the OCR tool.
#[derive(Deserialize, Serialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OcrProvider {
    #[default]
    Anthropic,
}

impl std::fmt::Display for OcrProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl OcrProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
        }
    }
}

/// OCR Tool configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("x-editable" = true, "x-title" = "OCR", "x-tools" = ["ocr"]))]
pub struct OcrToolConfig {
    /// Enable or disable the OCR tool. Default: `false`.
    #[serde(alias = "enable", default = "default_ocr_tool_enable")]
    #[garde(skip)]
    pub enable: bool,

    /// The model to use for the OCR tool. Default: Claude Sonnet (Anthropic default).
    #[serde(alias = "model", default = "default_ocr_tool_model")]
    #[garde(skip)]
    pub model: String,

    /// API base URL for the OCR provider.
    #[serde(alias = "base_url", default = "default_ocr_tool_base_url")]
    #[garde(skip)]
    pub base_url: String,

    /// LLM provider for OCR. Default: `"anthropic"`.
    #[serde(alias = "provider", default = "default_ocr_tool_provider")]
    #[garde(skip)]
    #[schemars(with = "String", extend("x-choices" = ["anthropic"]))]
    pub provider: OcrProvider,

    /// API key for the OCR provider. Empty string uses `ANTHROPIC_API_KEY` at runtime.
    #[serde(alias = "api_key", default = "default_ocr_tool_api_key")]
    #[garde(skip)]
    #[schemars(extend("x-secret" = true, "x-env-var" = "ANTHROPIC_API_KEY"))]
    pub api_key: String,
}

impl Default for OcrToolConfig {
    fn default() -> Self {
        Self {
            enable: default_ocr_tool_enable(),
            model: default_ocr_tool_model(),
            base_url: default_ocr_tool_base_url(),
            provider: default_ocr_tool_provider(),
            api_key: default_ocr_tool_api_key(),
        }
    }
}

// ── MCPServerConfig ───────────────────────────────────────────────────────────

fn default_mcp_tool_timeout() -> u32 {
    30
}
/// Entry of `mcpServers.<name>.enabledTools` that enables every tool of the server.
pub const MCP_ALL_TOOLS: &str = "*";

fn default_mcp_enabled_tools() -> Vec<String> {
    vec![MCP_ALL_TOOLS.to_string()]
}

fn default_mcp_enabled() -> bool {
    true
}

/// Transport type for an MCP server connection.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum McpTransportType {
    Stdio,
    Sse,
    StreamableHttp,
}

/// Whether a tool is declared to the model on every request (`Direct`) or only after
/// the model loads it through `tool_search` (`Deferred`).
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum ToolExposure {
    #[default]
    Direct,
    Deferred,
}

/// MCP server connection configuration (stdio or HTTP).
///
/// The schema (minus `enabled`, which is the row switch) drives the MCP server form of
/// the WebUI Settings dialog; doc comments become the help text of each field.
#[derive(Debug, Deserialize, Serialize, Validate, Clone, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct McpServerConfig {
    /// Enable or disable this mcp server globally. Default: `true`.
    #[serde(default = "default_mcp_enabled")]
    #[garde(skip)]
    #[schemars(skip)]
    pub enabled: bool,

    /// How to connect: `stdio` runs a local command, `sse` and `streamableHttp` connect
    /// to a URL. Empty: detected from the command or the URL.
    #[serde(alias = "type")]
    #[garde(skip)]
    #[schemars(
        with = "String",
        extend("x-choices" = ["", "stdio", "sse", "streamableHttp"])
    )]
    pub transport_type: Option<McpTransportType>,

    /// Stdio: executable to run (e.g. `npx`).
    #[serde(alias = "command")]
    #[garde(skip)]
    pub command: String,

    /// Stdio: command-line arguments, one per line.
    #[serde(alias = "args")]
    #[garde(skip)]
    pub args: Vec<String>,

    /// Stdio only: environment variables passed to the command the server launches, one
    /// `NAME=value` per line. They are not used by `sse` or `streamableHttp` servers, and
    /// other settings (such as Headers) cannot refer to them with `${NAME}`.
    /// `${VAR}` in a value is replaced by a variable of the process running rust-bot.
    #[serde(alias = "env")]
    #[garde(skip)]
    pub env: HashMap<String, String>,

    /// HTTP/SSE: endpoint URL.
    #[serde(alias = "url")]
    #[garde(skip)]
    pub url: String,

    /// HTTP/SSE: custom request headers, one `Name=value` per line, e.g.
    /// `Authorization=Bearer <token>`. `${VAR}` in a value is replaced by a variable of
    /// the process running rust-bot (not by an entry of the Env field); a variable that is
    /// not set there stops the bot from starting.
    #[serde(alias = "headers")]
    #[garde(skip)]
    pub headers: HashMap<String, String>,

    /// Seconds before a tool call is cancelled. Default: 30.
    #[serde(alias = "tool_timeout", default = "default_mcp_tool_timeout")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub tool_timeout: u32,

    /// Tools to register, one per line: raw MCP names or wrapped `mcp_<server>_<tool>`
    /// names. `*` registers all tools; an empty list registers none. Default: `["*"]`.
    #[serde(alias = "enabled_tools", default = "default_mcp_enabled_tools")]
    #[garde(skip)]
    pub enabled_tools: Vec<String>,

    /// `direct` (default): every tool of this server is declared to the model on each
    /// request. `deferred`: the tools are only declared after the model finds them
    /// with `tool_search`. Use it for servers with many tools that are used now and then.
    #[serde(default)]
    #[garde(skip)]
    #[schemars(with = "String", extend("x-choices" = ["direct", "deferred"]))]
    pub exposure: ToolExposure,

    /// One line telling the model what this server offers, in the words a user would
    /// use (e.g. `Jira: search, create and update issues and sprints`). Empty: the
    /// server is described by its name only.
    #[serde(default)]
    #[garde(skip)]
    pub description: String,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            enabled: default_mcp_enabled(),
            transport_type: None,
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            url: String::new(),
            headers: HashMap::new(),
            tool_timeout: default_mcp_tool_timeout(),
            enabled_tools: default_mcp_enabled_tools(),
            exposure: ToolExposure::default(),
            description: String::new(),
        }
    }
}

// ── ToolsConfig ───────────────────────────────────────────────────────────────

/// Name of the tool that loads deferred tools. It must stay declared, so it can never
/// be listed in `tools.deferredTools`.
pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";

/// Reject a `tools.deferredTools` list that defers `tool_search`: the model could then
/// never load anything.
fn validate_deferred_tools(deferred_tools: &[String], _ctx: &()) -> garde::Result {
    if deferred_tools
        .iter()
        .any(|name| name == TOOL_SEARCH_TOOL_NAME)
    {
        return Err(garde::Error::new(
            "tool_search cannot be deferred: it is how deferred tools are loaded",
        ));
    }
    Ok(())
}

fn default_mcp_presets_path() -> String {
    "~/.rust-bot/mcp_presets.json".to_string()
}

/// Tools configuration.
///
/// Only the settings that are not owned by a single tool appear in the settings schema
/// (the "General" section of the Tools page); every other field is `schemars(skip)`
/// and is edited through its own tool section or the raw configuration editor.
#[derive(Debug, Deserialize, Serialize, Validate, Clone, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(
    description = "Settings that apply to all tools.",
    extend("x-editable" = true, "x-title" = "General", "x-tools" = [])
)]
pub struct ToolsConfig {
    /// Web tool configuration (search, proxy, etc.).
    #[serde(alias = "web")]
    #[garde(dive)]
    #[schemars(skip)]
    pub web: WebToolsConfig,

    /// Shell exec tool configuration.
    #[serde(alias = "exec")]
    #[garde(dive)]
    #[schemars(skip)]
    pub exec: ExecToolConfig,

    /// Restrict all tool file access to the agent workspace directory.
    #[serde(alias = "restrict_to_workspace")]
    #[garde(skip)]
    pub restrict_to_workspace: bool,

    /// Tool names that are never registered (including MCP tools and the ones
    /// subagents get), e.g. `["write_file", "edit_file"]` for a read-only agent.
    #[serde(alias = "disabled_tools")]
    #[garde(skip)]
    #[schemars(skip)]
    pub disabled_tools: Vec<String>,

    /// Built-in tool names that are only declared to the model after it loads them
    /// with `tool_search`, e.g. `["docx"]`. Subagents ignore this list. `tool_search`
    /// itself cannot be deferred.
    #[serde(alias = "deferred_tools")]
    #[garde(custom(validate_deferred_tools))]
    #[schemars(skip)]
    pub deferred_tools: Vec<String>,

    /// When true, every tool call asks for confirmation before it runs (a prompt in the CLI, an
    /// approval card in the web chat). A call nobody can be asked about is denied, never run: piped
    /// CLI input, or a turn from a channel without a web chat such as cron or email.
    #[serde(alias = "confirm_before_execute")]
    #[garde(skip)]
    pub confirm_before_execute: bool,

    /// Longest a single tool call may run, in seconds; `0` (the default) disables the limit.
    /// A call that exceeds it fails with an error result. Tools that wait on the user or enforce
    /// their own limit (`shell`, `question`, `run_agent`) are never cut short.
    #[serde(alias = "execute_timeout_seconds")]
    #[garde(skip)]
    pub execute_timeout_seconds: u32,

    /// Named MCP server configurations, keyed by server name.
    #[serde(alias = "mcp_servers")]
    #[garde(dive)]
    #[schemars(skip)]
    pub mcp_servers: HashMap<String, McpServerConfig>,

    /// The file path to the MCP presets configuration. Default: `~/.rust-bot/mcp_presets.json`.
    #[serde(alias = "mcp_presets_path", default = "default_mcp_presets_path")]
    #[garde(skip)]
    #[schemars(skip)]
    pub mcp_presets_path: String,

    /// CIDR ranges exempt from SSRF blocking (e.g. `["100.64.0.0/10"]` for Tailscale),
    /// one per line.
    #[serde(alias = "ssrf_whitelist")]
    #[garde(skip)]
    #[schemars(extend("x-label" = "SSRF whitelist"))]
    pub ssrf_whitelist: Vec<String>,

    #[serde(alias = "gmail")]
    #[garde(dive)]
    #[schemars(skip)]
    pub gmail: GmailToolConfig,

    /// Read-only IMAP tools with named accounts.
    #[serde(alias = "imap")]
    #[garde(dive)]
    #[schemars(skip)]
    pub imap: ImapToolConfig,

    #[serde(alias = "docx")]
    #[garde(dive)]
    #[schemars(skip)]
    pub docx: DocxToolConfig,

    #[serde(alias = "ocr")]
    #[garde(dive)]
    #[schemars(skip)]
    pub ocr: OcrToolConfig,

    #[serde(alias = "image_generation")]
    #[garde(dive)]
    #[schemars(skip)]
    pub image_generation: ImageGenerationToolConfig,

    #[serde(alias = "question")]
    #[garde(dive)]
    #[schemars(skip)]
    pub question: QuestionToolConfig,

    /// Self-learnt skills (`skill_manage` tool).
    #[serde(alias = "skills")]
    #[garde(dive)]
    #[schemars(skip)]
    pub skills: SkillsToolConfig,

    /// Driving child agents over ACP (`acp_*` tools).
    #[serde(alias = "acp")]
    #[garde(dive)]
    #[schemars(skip)]
    pub acp: AcpConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            web: WebToolsConfig::default(),
            exec: ExecToolConfig::default(),
            restrict_to_workspace: false,
            disabled_tools: Vec::new(),
            deferred_tools: Vec::new(),
            confirm_before_execute: false,
            execute_timeout_seconds: 0,
            mcp_servers: HashMap::new(),
            ssrf_whitelist: Vec::new(),
            gmail: GmailToolConfig::default(),
            imap: ImapToolConfig::default(),
            docx: DocxToolConfig::default(),
            ocr: OcrToolConfig::default(),
            image_generation: ImageGenerationToolConfig::default(),
            question: QuestionToolConfig::default(),
            skills: SkillsToolConfig::default(),
            acp: AcpConfig::default(),
            mcp_presets_path: default_mcp_presets_path(),
        }
    }
}

// ── AcpConfig ───────────────────────────────────────────────────────────────

fn default_acp_max_depth() -> u32 {
    2
}

fn default_acp_allow_dynamic_agents() -> bool {
    true
}

fn default_acp_timeout_secs() -> u64 {
    600
}

fn default_acp_shutdown_grace_secs() -> u64 {
    180
}

/// How a parent answers a child's `session/request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AcpPermissionPolicy {
    /// Approve `read` / `search` calls, deny everything else.
    #[default]
    AutoApproveRead,
    /// Ask the human through the tool-approval broker on the parent turn's
    /// channel; deny when that channel cannot ask.
    Escalate,
    /// Approve every request. Explicit opt-in only.
    AllowAll,
}

/// Which ACP session a parent session talks to inside a child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AcpSessionScope {
    /// One child session per `(agent, parent session)`: two operators chatting
    /// with the parent do not see each other's thread in the child.
    #[default]
    PerParentSession,
    /// One child session per agent.
    Shared,
}

/// How to launch an ACP agent: an argv array, never a shell string.
#[derive(Debug, Clone, Deserialize, Serialize, Validate, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AcpLaunchPreset {
    /// Program and arguments. `"self"` as the program means this executable.
    #[garde(length(min = 1))]
    pub command: Vec<String>,
}

/// ACP (Agent Client Protocol) settings: this process driving child agents.
///
/// `enabled` defaults to `false`: the `acp_*` tools only exist when an operator
/// turns them on. Children inherit this section through the config overlay, which
/// can only narrow it (see `config::overlay`).
#[derive(Debug, Clone, Deserialize, Serialize, Validate, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend(
    "x-editable" = true,
    "x-title" = "ACP agents",
    "x-tools" = ["acp_create_agent", "acp_update_agent", "acp_run_agent", "acp_list_agents"]
))]
pub struct AcpConfig {
    /// Register the `acp_*` tools. Default: `false`.
    #[serde(alias = "enable")]
    #[garde(skip)]
    pub enabled: bool,

    /// How many levels of children may exist below this process. `0` means none.
    #[serde(alias = "max_depth", default = "default_acp_max_depth")]
    #[garde(skip)]
    pub max_depth: u32,

    /// Whether the LLM may create and update agents (running existing ones is
    /// always allowed while `enabled`).
    #[serde(
        alias = "allow_dynamic_agents",
        default = "default_acp_allow_dynamic_agents"
    )]
    #[garde(skip)]
    pub allow_dynamic_agents: bool,

    /// Seconds one child turn may take before it is cancelled.
    #[serde(alias = "default_timeout_secs", default = "default_acp_timeout_secs")]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub default_timeout_secs: u64,

    /// Seconds a child gets to exit after its input is closed (it drains
    /// background work and dreams) before its process tree is killed.
    #[serde(
        alias = "shutdown_grace_secs",
        default = "default_acp_shutdown_grace_secs"
    )]
    #[garde(range(min = 1))]
    #[schemars(range(min = 1))]
    pub shutdown_grace_secs: u64,

    /// How the child's permission requests are answered.
    #[serde(alias = "permission_policy")]
    #[garde(skip)]
    #[schemars(
        with = "String",
        extend("x-choices" = ["auto-approve-read", "escalate", "allow-all"])
    )]
    pub permission_policy: AcpPermissionPolicy,

    /// Child session sharing.
    #[serde(alias = "session_scope")]
    #[garde(skip)]
    #[schemars(with = "String", extend("x-choices" = ["perParentSession", "shared"]))]
    pub session_scope: AcpSessionScope,

    /// Named launch commands. The built-in `rustbot` preset (this executable)
    /// always exists and need not be listed. Never settable by an overlay.
    #[serde(alias = "launch_presets")]
    #[garde(dive)]
    #[schemars(skip)]
    pub launch_presets: HashMap<String, AcpLaunchPreset>,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: default_acp_max_depth(),
            allow_dynamic_agents: default_acp_allow_dynamic_agents(),
            default_timeout_secs: default_acp_timeout_secs(),
            shutdown_grace_secs: default_acp_shutdown_grace_secs(),
            permission_policy: AcpPermissionPolicy::default(),
            session_scope: AcpSessionScope::default(),
            launch_presets: HashMap::new(),
        }
    }
}

// ── Subagent Config ───────────────────────────────────────────────────────────
/// Subagent configuration to change subagent behaviour.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct SubagentConfig {
    /// Used to fail the subagent if a tool call fails.
    #[serde(alias = "fail_on_tool_error")]
    #[garde(skip)]
    pub fail_on_tool_error: bool,
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            fail_on_tool_error: true,
        }
    }
}

// ── Config ────────────────────────────────────────────────────────────────────

fn default_example_prompts() -> Vec<String> {
    vec![]
}

/// Root configuration for the bot.
#[derive(Debug, Deserialize, Serialize, Validate, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// Agent behaviour and model configuration.
    #[serde(alias = "agents")]
    #[garde(dive)]
    pub agents: AgentsConfig,

    /// Agent behaviour and model configuration.
    #[serde(alias = "channels")]
    #[garde(dive)]
    pub channels: ChannelsConfig,

    /// Agent behaviour and model configuration.
    #[serde(alias = "providers")]
    #[garde(dive)]
    pub providers: ProvidersConfig,

    /// Agent behaviour and model configuration.
    #[serde(alias = "api")]
    #[garde(dive)]
    pub api: ApiConfig,

    /// Agent behaviour and model configuration.
    #[serde(alias = "gateway")]
    #[garde(dive)]
    pub gateway: GatewayConfig,

    /// Agent behaviour and model configuration.
    #[serde(alias = "tools")]
    #[garde(dive)]
    pub tools: ToolsConfig,

    #[serde(alias = "subagent")]
    #[garde(dive)]
    pub subagent: SubagentConfig,

    /// Some example prompts to be displayed in the web chat.
    #[serde(alias = "example_prompts", default = "default_example_prompts")]
    #[garde(skip)]
    pub example_prompts: Vec<String>,

    /// Named model+provider+generation-setting bundles, selectable via
    /// `agents.modelPreset` (process-wide default) or per-session via
    /// `/model <name>`. The reserved name `"default"` must not appear as a
    /// key here — see `validate_model_presets`.
    #[serde(alias = "model_presets")]
    #[garde(dive)]
    pub model_presets: HashMap<String, ModelPresetConfig>,

    /// Crash recovery: run journal, auto-resume of interrupted turns.
    #[garde(dive)]
    pub durability: DurabilityConfig,
}

impl Config {
    /// Move every path that still holds its built-in default into `instance_dir`.
    ///
    /// The built-in defaults point at `~/.rust-bot/...` or the current directory, which would
    /// make every instance on a machine share credentials, users and presets. Calling this
    /// on a freshly created config keeps those files next to the config file instead.
    /// Paths a user has already changed are left untouched.
    pub fn rebase_default_paths(&mut self, instance_dir: &Path) {
        self.rebase_default_paths_with(|relative_parts| {
            relative_parts
                .iter()
                .fold(instance_dir.to_path_buf(), |path, part| path.join(part))
                .display()
                .to_string()
        });
    }

    /// Like [`Self::rebase_default_paths`], but `location_of` decides the recorded value of each
    /// instance file, given its parts relative to the instance root (e.g.
    /// `["credentials", "private_key.pem"]`). A Docker instance uses this to record
    /// container paths (`/data/...`) instead of host paths.
    pub fn rebase_default_paths_with(&mut self, location_of: impl Fn(&[&str]) -> String) {
        let rebase = |value: &mut String, built_in_default: String, relative_parts: &[&str]| {
            if *value == built_in_default {
                *value = location_of(relative_parts);
            }
        };

        rebase(
            &mut self.agents.workspace,
            default_agent_workspace(),
            &["workspace"],
        );
        rebase(
            &mut self.api.jwt.private_key_path,
            default_jwt_private_key_path(),
            &["credentials", "private_key.pem"],
        );
        rebase(
            &mut self.api.jwt.public_key_path,
            default_jwt_public_key_path(),
            &["credentials", "public_key.pem"],
        );
        rebase(
            &mut self.api.users_file,
            default_users_file(),
            &["users.json"],
        );
        rebase(
            &mut self.tools.mcp_presets_path,
            default_mcp_presets_path(),
            &["mcp_presets.json"],
        );
        rebase(
            &mut self.tools.gmail.client_secret_path,
            default_gmail_client_secret_path(),
            &["credentials", "client_secret.json"],
        );
        rebase(
            &mut self.tools.gmail.token_cache_path,
            default_gmail_token_cache_path(),
            &["credentials", "token_cache.json"],
        );
    }

    pub fn workspace_path(&self) -> PathBuf {
        let workspace = &self.agents.workspace;
        PathBuf::from(expand_tilde_path(workspace).as_ref())
    }

    fn match_provider(&self, model: Option<&str>) -> (Option<&ProviderConfig>, Option<String>) {
        let forced = self.agents.provider.clone();
        if forced != "auto" {
            let spec_option = find_by_name(forced.as_str());
            if let Some(spec) = spec_option {
                return (Some(&self.providers.custom), Some(spec.name.clone()));
            } else {
                return (None, None);
            }
        }

        let model_lower = model
            .map(|m| m.to_lowercase())
            .unwrap_or(self.agents.model.to_lowercase());
        let model_replaced = model_lower.replace('-', "_");
        let model_normalized = model_replaced.as_str();
        let model_prefix = if model_lower.contains('/') {
            model_lower.split('/').next().unwrap_or(&model_lower)
        } else {
            ""
        };
        let normalized_prefix = model_prefix.replace('-', "_").to_lowercase();

        fn kw_matches(kw: &str, model_lower: &str, model_normalized: &str) -> bool {
            let kw_lower = kw.to_lowercase();
            model_lower.contains(kw_lower.as_str())
                || model_normalized.contains(&kw_lower.replace('-', "_"))
        }

        for spec in providers() {
            let p = self.providers.get_by_name(&spec.name);
            if let Some(p) = p {
                if !model_prefix.is_empty()
                    && normalized_prefix == spec.name
                    && (spec.is_oauth || spec.is_local || !p.api_key.is_empty())
                {
                    return (Some(p), Some(spec.name.clone()));
                }
                if spec
                    .keywords
                    .iter()
                    .any(|kw| kw_matches(kw, &model_lower, model_normalized))
                    && (spec.is_oauth || spec.is_local || !p.api_key.is_empty())
                {
                    return (Some(p), Some(spec.name.clone()));
                }
            }
        }

        // Fallback: configured local providers can route models without
        // provider-specific keywords (e.g. plain "llama3.2" on Ollama).
        // Prefer providers whose detect_by_base_keyword matches the configured
        // api_base (e.g. Ollama's "11434" in "http://localhost:11434") over
        // plain registry order.
        let mut local_fallback: Option<(&ProviderConfig, String)> = None;
        for spec in providers() {
            if !spec.is_local {
                continue;
            }
            let Some(p) = self.providers.get_by_name(&spec.name) else {
                continue;
            };
            if p.api_base.is_none() {
                continue;
            }
            let api_base = p.api_base.as_deref().unwrap_or("");
            log::info!("api_base: {}", api_base);
            log::info!(
                "spec.detect_by_base_keyword: {}",
                spec.detect_by_base_keyword
            );
            if !spec.detect_by_base_keyword.is_empty()
                && api_base.contains(&spec.detect_by_base_keyword)
            {
                return (Some(p), Some(spec.name));
            }
            if local_fallback.is_none() {
                local_fallback = Some((p, spec.name));
            }
        }
        if let Some((p, name)) = local_fallback {
            return (Some(p), Some(name));
        }

        // Last resort: return the first non-OAuth provider that has an API key configured.
        for spec in providers() {
            if spec.is_oauth {
                continue;
            }
            let Some(p) = self.providers.get_by_name(&spec.name) else {
                continue;
            };
            if !p.api_key.is_empty() {
                return (Some(p), Some(spec.name));
            }
        }

        (None, None)
    }

    /// Get matched provider config (api_key, api_base, extra_headers). Falls back to first available.
    pub fn get_provider(&self, model: Option<&str>) -> Option<&ProviderConfig> {
        let (p, _) = self.match_provider(model);
        p
    }

    pub fn get_provider_name(&self, model: Option<&str>) -> Option<String> {
        let (_, name) = self.match_provider(model);
        name
    }

    pub fn get_api_key(&self, model: Option<&str>) -> Option<String> {
        self.get_provider(model).map(|p| p.api_key.clone())
    }

    /// Get the API base URL for the given model.
    ///
    /// Returns the explicitly configured `api_base` first. For gateway and local
    /// providers that have no explicit base URL, falls back to the registry default.
    /// Standard providers resolve their base URL inside the provider constructor.
    pub fn get_api_base(&self, model: Option<&str>) -> Option<String> {
        let (p, name) = self.match_provider(model);

        if let Some(p) = p
            && p.api_base.is_some()
        {
            return p.api_base.clone();
        }

        if let Some(name) = name
            && let Some(spec) = crate::providers::registry::find_by_name(&name)
            && (spec.is_gateway || spec.is_local)
            && spec.default_api_base.is_some()
        {
            return spec.default_api_base;
        }

        None
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            agents: AgentsConfig::default(),
            channels: ChannelsConfig::default(),
            providers: ProvidersConfig::default(),
            api: ApiConfig::default(),
            gateway: GatewayConfig::default(),
            tools: ToolsConfig::default(),
            subagent: SubagentConfig::default(),
            example_prompts: default_example_prompts(),
            model_presets: HashMap::new(),
            durability: DurabilityConfig::default(),
        }
    }
}

// ── DurabilityConfig ────────────────────────────────────────────────────────────────────

fn default_true() -> bool {
    true
}

fn default_resume_max_age_secs() -> u64 {
    24 * 60 * 60
}

fn default_max_resume_attempts() -> u32 {
    2
}

fn default_max_concurrent_resumes() -> usize {
    4
}

fn default_ledger_ttl_days() -> u64 {
    14
}

fn default_ledger_max_entries() -> usize {
    1000
}

/// What a failed write of a tool call's intent record does to the call
/// (`durability.journalMode` in the config file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JournalMode {
    /// Availability over durability: the failure is logged and flagged as
    /// degraded crash safety, and the tool call runs anyway.
    #[default]
    BestEffort,
    /// Durability over availability: a tool call whose intent cannot be
    /// persisted is not executed and fails with an error instead.
    Strict,
}

/// Crash-recovery settings (`durability` in the config file).
#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
#[serde(rename_all = "camelCase", default)]
pub struct DurabilityConfig {
    /// Whether tool calls still run when their intent cannot be journaled.
    /// `bestEffort` (default) runs them and marks the journal degraded;
    /// `strict` blocks them.
    #[serde(default)]
    #[garde(skip)]
    pub journal_mode: JournalMode,

    /// Resume turns that a crash interrupted when the gateway or API starts.
    /// Default: `true`. When `false` an interrupted turn is only merged into
    /// the session transcript on the session's next message.
    #[serde(default = "default_true")]
    #[garde(skip)]
    pub auto_resume: bool,

    /// Turns older than this many seconds are not resumed (stale tool calls
    /// would act on outdated state). Default: 86400 (24 h).
    #[serde(default = "default_resume_max_age_secs")]
    #[garde(skip)]
    pub resume_max_age_secs: u64,

    /// How often one turn may be resumed before it is abandoned, which stops a
    /// turn that kills the process from crash-looping. Default: 2.
    #[serde(default = "default_max_resume_attempts")]
    #[garde(skip)]
    pub max_resume_attempts: u32,

    /// Interrupted turns resumed in parallel at startup. Default: 4.
    #[serde(default = "default_max_concurrent_resumes")]
    #[garde(skip)]
    pub max_concurrent_resumes: usize,

    /// How long the inbox ledger remembers an answered request id, in days.
    /// A redelivery after that is processed again. Default: 14.
    #[serde(default = "default_ledger_ttl_days")]
    #[garde(skip)]
    pub ledger_ttl_days: u64,

    /// Most answered request ids the ledger keeps per session. Default: 1000.
    #[serde(default = "default_ledger_max_entries")]
    #[garde(skip)]
    pub ledger_max_entries: usize,
}

impl Default for DurabilityConfig {
    fn default() -> Self {
        Self {
            journal_mode: JournalMode::default(),
            auto_resume: default_true(),
            resume_max_age_secs: default_resume_max_age_secs(),
            max_resume_attempts: default_max_resume_attempts(),
            max_concurrent_resumes: default_max_concurrent_resumes(),
            ledger_ttl_days: default_ledger_ttl_days(),
            ledger_max_entries: default_ledger_max_entries(),
        }
    }
}

/// Reserved `model_presets` key: always means "use `AgentsConfig`'s own flat
/// `model`/`provider`/... fields," never a real entry in `model_presets`.
pub const RESERVED_MODEL_PRESET_NAME: &str = "default";

/// Cross-field checks for `model_presets` that garde's per-struct
/// `#[derive(Validate)]` can't express (they span sibling fields of `Config`
/// itself): the reserved name, per-preset emptiness, and that any preset
/// name referenced elsewhere (`agents.modelPreset`, `agents.dream.dreamModelPreset`)
/// actually exists. Mirrors nanobot's pydantic `model_validator(mode="after")`
/// on `Config`. Called from `load_config()`.
pub fn validate_model_presets(config: &Config) -> Result<(), String> {
    if config
        .model_presets
        .contains_key(RESERVED_MODEL_PRESET_NAME)
    {
        return Err(format!(
            "model_presets: the name '{RESERVED_MODEL_PRESET_NAME}' is reserved (it is \
             synthesized automatically from agents.model/provider/... for backward \
             compatibility) and must not be defined explicitly"
        ));
    }

    for (name, preset) in &config.model_presets {
        if preset.model.trim().is_empty() {
            return Err(format!("model_presets.{name}: 'model' must not be empty"));
        }
        if let Err(e) = preset.validate() {
            return Err(format!("model_presets.{name}: {e}"));
        }
    }

    if let Some(selected) = &config.agents.model_preset
        && selected != RESERVED_MODEL_PRESET_NAME
        && !config.model_presets.contains_key(selected)
    {
        return Err(format!(
            "agents.modelPreset references unknown preset '{selected}'; known presets: {:?}",
            config.model_presets.keys().collect::<Vec<_>>()
        ));
    }

    if let Some(selected) = &config.agents.dream.dream_model_preset
        && selected != RESERVED_MODEL_PRESET_NAME
        && !config.model_presets.contains_key(selected)
    {
        return Err(format!(
            "agents.dream.dreamModelPreset references unknown preset '{selected}'; \
                 known presets: {:?}",
            config.model_presets.keys().collect::<Vec<_>>()
        ));
    }

    Ok(())
}

/// Check the names of `config.providers.custom_providers`: each must be a valid name
/// (letters, digits, `_`, `-`, `.`, spaces) and must not shadow `auto`, `default` or a
/// provider of the registry (compared as [`find_by_name`] does, so `Open-AI`-style
/// spellings of a registry name are refused too).
pub fn validate_custom_provider_names(config: &Config) -> Result<(), String> {
    for name in config.providers.custom_providers.keys() {
        if !crate::channels::websocket::config_toggles::is_valid_name(name) {
            return Err(format!(
                "providers.customProviders: '{name}' is not a valid provider name"
            ));
        }
        if is_reserved_provider_name(name) {
            return Err(format!(
                "providers.customProviders: the name '{name}' is reserved"
            ));
        }
    }
    Ok(())
}

/// Warnings about the MCP server names of `config.tools.mcp_servers`. Tool names sent to the
/// model only allow `[A-Za-z0-9_-]`, so other characters are replaced by `_`; this reports
/// each server whose name changes that way and each group of servers that end up with the
/// same sanitised name (their tools would collide). Warnings are sorted for stable output.
pub fn mcp_server_name_warnings(config: &Config) -> Vec<String> {
    use crate::agent::tools::mcp::sanitize_tool_name_segment;
    use std::collections::BTreeMap;

    let mut names_by_sanitised: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for name in config.tools.mcp_servers.keys() {
        names_by_sanitised
            .entry(sanitize_tool_name_segment(name))
            .or_default()
            .push(name);
    }
    let mut warnings = Vec::new();
    for (sanitised, mut names) in names_by_sanitised {
        names.sort_unstable();
        if names.len() > 1 {
            warnings.push(format!(
                "tools.mcpServers: {names:?} all map to the tool-name prefix 'mcp_{sanitised}_'; rename them to keep their tools distinct"
            ));
        } else if names[0] != sanitised {
            warnings.push(format!(
                "tools.mcpServers: '{}' contains characters not allowed in tool names; its tools are exposed as 'mcp_{sanitised}_*'",
                names[0]
            ));
        }
    }
    warnings
}

/// Whether `name` may not be used for a custom provider: `auto`, `default`, or the
/// name of a registry provider (after [`find_by_name`]'s normalisation).
pub fn is_reserved_provider_name(name: &str) -> bool {
    let normalised = name.replace('-', "_").to_lowercase();
    matches!(normalised.as_str(), "auto" | "default") || find_by_name(name).is_some()
}

/// Default agent configuration.
#[derive(Debug, Clone)]
pub struct AgentDefaults {
    pub workspace: String,
    pub model: String,
    pub provider: String,
    pub max_tokens: u32,
    pub context_window_tokens: u64,
    pub context_block_limit: Option<u32>,
    pub temperature: f32,
    pub max_tool_iterations: u32,
    pub max_tool_result_chars: u32,
    pub provider_retry_mode: ProviderRetryMode,
    pub reasoning_effort: Option<String>,
    pub timezone: String,
    pub dream: DreamConfig,
}

impl Default for AgentDefaults {
    fn default() -> Self {
        Self {
            workspace: default_agent_workspace(),
            model: default_agent_model(),
            provider: default_agent_provider(),
            max_tokens: default_agent_max_tokens(),
            context_window_tokens: default_agent_context_window_tokens(),
            context_block_limit: None,
            temperature: default_agent_temperature(),
            max_tool_iterations: default_agent_max_tool_iterations(),
            max_tool_result_chars: default_agent_max_tool_result_chars(),
            provider_retry_mode: default_agent_provider_retry_mode(),
            reasoning_effort: default_agent_reasoning_effort(),
            timezone: default_agent_timezone(),
            dream: default_agent_dream_config(),
        }
    }
}

#[cfg(test)]
mod tests {
    // ── tools.imap ────────────────────────────────────────────────────────────

    const IMAP_CONFIG_JSON: &str = r#"{
        "enable": true,
        "maxResults": 5,
        "accounts": {
            "work": {"host": "imap.example.com", "username": "me@example.com", "password": "${IMAP_TEST_PASSWORD_WORK}"},
            "personal": {"host": "imap.gmail.com", "port": 143, "tls": false,
                         "username": "me@gmail.com", "password": "app-pw", "mailbox": "[Gmail]/All Mail"}
        }
    }"#;

    fn sample_imap_config() -> ImapToolConfig {
        serde_json::from_str(IMAP_CONFIG_JSON).unwrap()
    }

    #[test]
    fn imap_config_is_off_with_no_accounts_by_default() {
        let config = ImapToolConfig::default();
        assert!(!config.enable);
        assert!(config.accounts.is_empty());
        assert_eq!(config.max_results, 20);
        assert!(!ToolsConfig::default().imap.enable);
    }

    #[test]
    fn imap_accounts_apply_per_field_defaults() {
        let config = sample_imap_config();
        let work = &config.accounts["work"];
        assert_eq!(work.port, 993);
        assert!(work.tls);
        assert_eq!(work.mailbox, "INBOX");
        let personal = &config.accounts["personal"];
        assert_eq!(personal.port, 143);
        assert!(!personal.tls);
        assert_eq!(personal.mailbox, "[Gmail]/All Mail");
    }

    #[test]
    fn imap_config_round_trips_through_json() {
        let config = sample_imap_config();
        let again: ImapToolConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(again.account_names(), ["personal", "work"]);
        assert_eq!(again.accounts["personal"].password, "app-pw");
        assert_eq!(again.max_results, 5);
    }

    #[test]
    fn imap_password_placeholder_is_resolved_from_the_environment() {
        unsafe { std::env::set_var("IMAP_TEST_PASSWORD_WORK", "from-env") };
        let mut config = Config::default();
        config.tools.imap = sample_imap_config();
        let resolved = crate::config::loader::resolve_config_env_vars(&config).unwrap();
        assert_eq!(resolved.tools.imap.accounts["work"].password, "from-env");
    }

    #[test]
    fn imap_debug_output_never_shows_passwords() {
        let text = format!("{:?}", sample_imap_config());
        assert!(!text.contains("app-pw"));
        assert!(!text.contains("IMAP_TEST_PASSWORD_WORK"));
        assert!(text.contains("imap.gmail.com"));
    }

    #[test]
    fn unknown_imap_account_lists_the_valid_names() {
        let config = sample_imap_config();
        let error = config.resolve_account(Some("nope")).unwrap_err();
        assert!(error.contains("unknown IMAP account 'nope'"));
        assert!(error.contains("personal, work"));
    }

    #[test]
    fn imap_account_may_be_omitted_only_when_there_is_exactly_one() {
        let mut config = sample_imap_config();
        assert!(
            config
                .resolve_account(None)
                .unwrap_err()
                .contains("required")
        );
        assert!(config.resolve_account(Some("  ")).is_err());
        config.accounts.remove("personal");
        assert_eq!(config.resolve_account(None).unwrap().0, "work");
        assert_eq!(config.resolve_account(Some("work")).unwrap().0, "work");
    }

    #[test]
    fn imap_download_root_defaults_to_the_workspace() {
        let mut config = ImapToolConfig::default();
        let workspace = Path::new("workspace");
        assert_eq!(
            config.download_root(workspace),
            workspace.join("emails").join("imap")
        );
        config.download_dir = "/data/mail".to_string();
        assert_eq!(config.download_root(workspace), PathBuf::from("/data/mail"));
    }

    #[test]
    fn imap_section_schema_is_editable_without_the_accounts_map() {
        let schema = serde_json::to_value(schemars::schema_for!(ImapToolConfig)).unwrap();
        assert_eq!(schema["x-editable"], true);
        assert_eq!(schema["properties"]["maxResults"]["minimum"], 1);
        assert!(schema["properties"].get("accounts").is_none());
    }

    /// The tool config structs expose the metadata the settings UI relies on:
    /// editable flag, secret/env-var hints, choices, and numeric bounds.
    #[test]
    fn tool_config_schemas_carry_the_ui_metadata() {
        let gmail = serde_json::to_value(schemars::schema_for!(GmailToolConfig)).unwrap();
        assert_eq!(gmail["x-editable"], true);
        assert_eq!(gmail["properties"]["maxResults"]["minimum"], 1);

        let image = serde_json::to_value(schemars::schema_for!(ImageGenerationToolConfig)).unwrap();
        let api_key = &image["properties"]["apiKey"];
        assert_eq!(api_key["x-secret"], true);
        assert_eq!(api_key["x-env-var"], "OPENROUTER_API_KEY");
        assert_eq!(image["properties"]["quality"]["x-choices"][1], "auto");
    }

    #[test]
    fn durability_defaults_apply_when_the_section_or_its_keys_are_absent() {
        let absent: Config = serde_json::from_str("{}").unwrap();
        let partial: Config =
            serde_json::from_str(r#"{"durability": {"maxResumeAttempts": 5}}"#).unwrap();

        for durability in [&absent.durability, &partial.durability] {
            assert!(durability.auto_resume);
            assert_eq!(durability.resume_max_age_secs, 86_400);
            assert_eq!(durability.max_concurrent_resumes, 4);
            assert_eq!(durability.ledger_ttl_days, 14);
            assert_eq!(durability.ledger_max_entries, 1000);
            assert_eq!(durability.journal_mode, JournalMode::BestEffort);
        }
        assert_eq!(absent.durability.max_resume_attempts, 2);
        assert_eq!(partial.durability.max_resume_attempts, 5);
    }

    #[test]
    fn durability_journal_mode_parses_both_modes_and_round_trips() {
        for (raw, expected) in [
            ("bestEffort", JournalMode::BestEffort),
            ("strict", JournalMode::Strict),
        ] {
            let json = format!(r#"{{"durability": {{"journalMode": "{raw}"}}}}"#);
            let config: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(config.durability.journal_mode, expected);
            let serialized = serde_json::to_value(&config.durability).unwrap();
            assert_eq!(serialized["journalMode"], raw);
        }
    }

    #[test]
    fn durability_journal_mode_rejects_unknown_values() {
        let result = serde_json::from_str::<Config>(r#"{"durability": {"journalMode": "loose"}}"#);
        assert!(result.is_err());
    }

    use super::*;

    #[test]
    fn test_defaults() {
        let cfg = ChannelsConfig::default();
        assert!(cfg.send_progress);
        assert!(cfg.send_tool_hints);
        assert!(cfg.show_reasoning);
        assert_eq!(cfg.send_max_retries, 3);
        assert_eq!(cfg.transcription_provider, Some("groq".to_string()));
        assert!(cfg.extra.is_empty());
    }

    #[test]
    fn test_deserialize_camel_case() {
        let json = r#"{"sendProgress": false, "sendMaxRetries": 5, "showReasoning": false}"#;
        let cfg: ChannelsConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.send_progress);
        assert_eq!(cfg.send_max_retries, 5);
        assert!(!cfg.show_reasoning);
        assert_eq!(cfg.transcription_provider, Some("groq".to_string()));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_deserialize_snake_case_alias() {
        let json = r#"{"send_progress": false, "send_max_retries": 2}"#;
        let cfg: ChannelsConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.send_progress);
        assert_eq!(cfg.send_max_retries, 2);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_deserialize_extra_fields() {
        let json = r#"{"telegram": {"token": "abc123"}, "slack": {"webhook": "https://hooks.slack.com/x"}}"#;
        let cfg: ChannelsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.extra.contains_key("telegram"));
        assert!(cfg.extra.contains_key("slack"));
        assert_eq!(cfg.send_max_retries, default_send_max_retries());
    }

    #[test]
    fn test_retries_out_of_range_fails_validation() {
        let json = r#"{"sendMaxRetries": 11}"#;
        let cfg: ChannelsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
        assert_eq!(cfg.transcription_provider, Some("groq".to_string()));
        assert_eq!(cfg.send_progress, default_send_progress());
    }

    #[test]
    fn test_ascii_icons_defaults_to_none_and_parses_true() {
        let absent: ChannelsConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.ascii_icons, None);
        let forced: ChannelsConfig = serde_json::from_str(r#"{"asciiIcons": true}"#).unwrap();
        assert_eq!(forced.ascii_icons, Some(true));
    }

    #[test]
    fn test_transcription_provider_null_is_none() {
        let json = r#"{"transcriptionProvider": null}"#;
        let cfg: ChannelsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.transcription_provider, None);
    }

    #[test]
    fn test_dream_defaults() {
        let cfg = DreamConfig::default();
        assert_eq!(cfg.interval_h, default_dream_interval_h());
        assert_eq!(cfg.max_batch_size, default_dream_max_batch_size());
        assert_eq!(cfg.max_iterations, default_dream_max_iterations());
        assert_eq!(cfg.model_override, None);
        assert_eq!(cfg.cron, None);
    }

    #[test]
    fn test_dream_deserialize_camel_case() {
        let interval_h = 4;
        let max_batch_size = 25;
        let max_iterations = 30;
        let json = format!(
            "{{\"intervalH\": {interval_h}, \"maxBatchSize\": {max_batch_size}, \"maxIterations\": {max_iterations}}}"
        );
        let cfg: DreamConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.interval_h, interval_h);
        assert_eq!(cfg.max_batch_size, max_batch_size);
        assert_eq!(cfg.max_iterations, max_iterations);
        assert_eq!(cfg.model_override, None);
        assert_eq!(cfg.cron, None);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_dream_learn_skills_defaults_to_false() {
        assert!(!DreamConfig::default().learn_skills);
        let cfg: DreamConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.learn_skills);
    }

    #[test]
    fn test_dream_learn_skills_accepts_camel_and_snake_case() {
        let camel: DreamConfig = serde_json::from_str(r#"{"learnSkills": true}"#).unwrap();
        assert!(camel.learn_skills);
        let snake: DreamConfig = serde_json::from_str(r#"{"learn_skills": true}"#).unwrap();
        assert!(snake.learn_skills);
        let serialised = serde_json::to_value(&camel).unwrap();
        assert_eq!(serialised["learnSkills"], true);
    }

    #[test]
    fn test_dream_deserialize_snake_case_aliases() {
        let json = r#"{"interval_h": 6, "max_batch_size": 10, "max_iterations": 5}"#;
        let cfg: DreamConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.interval_h, 6);
        assert_eq!(cfg.max_batch_size, 10);
        assert_eq!(cfg.max_iterations, 5);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_dream_deserialize_model_override_aliases() {
        // "model" alias
        let cfg: DreamConfig = serde_json::from_str(r#"{"model": "gpt-4o"}"#).unwrap();
        assert_eq!(cfg.model_override.as_deref(), Some("gpt-4o"));

        // "model_override" alias
        let cfg: DreamConfig = serde_json::from_str(r#"{"model_override": "claude-3"}"#).unwrap();
        assert_eq!(cfg.model_override.as_deref(), Some("claude-3"));

        // "modelOverride" camelCase (from rename_all)
        let cfg: DreamConfig = serde_json::from_str(r#"{"modelOverride": "mistral"}"#).unwrap();
        assert_eq!(cfg.model_override.as_deref(), Some("mistral"));
    }

    #[test]
    fn test_dream_validation_rejects_zero_values() {
        let json = r#"{"intervalH": 0, "maxBatchSize": 0, "maxIterations": 0}"#;
        let cfg: DreamConfig = serde_json::from_str(json).unwrap();
        let result = cfg.validate();
        assert!(result.is_err());
    }

    #[test]
    fn test_dream_describe_schedule_interval() {
        let cfg = DreamConfig {
            interval_h: 6,
            ..DreamConfig::default()
        };
        assert_eq!(cfg.describe_schedule(), "every 6h");
    }

    #[test]
    fn test_dream_describe_schedule_cron() {
        let cfg = DreamConfig {
            cron: Some("0 3 * * *".to_string()),
            ..DreamConfig::default()
        };
        assert_eq!(cfg.describe_schedule(), "cron 0 3 * * * (legacy)");
    }

    #[test]
    fn test_dream_cron_excluded_from_serialization() {
        let cfg = DreamConfig {
            cron: Some("0 2 * * *".to_string()),
            interval_h: 4,
            ..DreamConfig::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        // cron is marked skip_serializing so it must not appear in output
        assert!(!json.contains("cron"));
        // other fields are serialized normally
        assert!(json.contains("intervalH") || json.contains("interval_h") || json.contains("4"));
    }

    #[test]
    fn test_agents_config_default() {
        let cfg = AgentsConfig::default();
        assert_eq!(cfg.workspace, default_agent_workspace());
        assert_eq!(cfg.model, default_agent_model());
        assert_eq!(cfg.provider, default_agent_provider());
        assert_eq!(cfg.max_tokens, default_agent_max_tokens());
        assert_eq!(
            cfg.context_window_tokens,
            default_agent_context_window_tokens()
        );
        assert_eq!(cfg.context_block_limit, None);
        assert_eq!(cfg.temperature, default_agent_temperature());
        assert_eq!(cfg.max_tool_iterations, default_agent_max_tool_iterations());
        assert_eq!(
            cfg.max_tool_result_chars,
            default_agent_max_tool_result_chars()
        );
        assert_eq!(cfg.mode, default_agent_mode());
        assert_eq!(
            cfg.session_eviction_threshold_hours,
            default_agent_session_eviction_threshold_hours()
        );
        assert_eq!(
            cfg.session_eviction_cron_interval_hours,
            default_agent_session_eviction_cron_interval_hours()
        );
        assert_eq!(
            cfg.idle_compact_check_interval_seconds,
            default_agent_idle_compact_check_interval_seconds()
        );
        assert_eq!(cfg.session_ttl_minutes, default_agent_session_ttl_minutes());
    }

    #[test]
    fn test_agents_config_session_eviction_settings_from_json() {
        let omitted: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert_eq!(
            omitted.session_eviction_threshold_hours,
            default_agent_session_eviction_threshold_hours()
        );
        assert_eq!(
            omitted.session_eviction_cron_interval_hours,
            default_agent_session_eviction_cron_interval_hours()
        );

        let camel: AgentsConfig = serde_json::from_str(
            r#"{"sessionEvictionThresholdHours": 12, "sessionEvictionCronIntervalHours": 4}"#,
        )
        .unwrap();
        assert_eq!(camel.session_eviction_threshold_hours, 12);
        assert_eq!(camel.session_eviction_cron_interval_hours, 4);

        let snake: AgentsConfig = serde_json::from_str(
            r#"{"session_eviction_threshold_hours": 9, "session_eviction_cron_interval_hours": 2}"#,
        )
        .unwrap();
        assert_eq!(snake.session_eviction_threshold_hours, 9);
        assert_eq!(snake.session_eviction_cron_interval_hours, 2);
    }

    #[test]
    fn test_agents_config_mode_defaults_to_standard_and_accepts_minimal() {
        let cfg: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert_eq!(cfg.mode, crate::agent::modes::AgentMode::Standard);
        let cfg: AgentsConfig = serde_json::from_str(r#"{"mode": "minimal"}"#).unwrap();
        assert_eq!(cfg.mode, crate::agent::modes::AgentMode::Minimal);
    }

    #[test]
    fn test_agents_config_reasoning_replay_keep_recent_defaults_and_overrides() {
        let cfg: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert_eq!(
            cfg.reasoning_replay_keep_recent as usize,
            crate::agent::reasoning_replay::DEFAULT_REASONING_KEEP_RECENT
        );
        let cfg: AgentsConfig =
            serde_json::from_str(r#"{"reasoningReplayKeepRecent": 12}"#).unwrap();
        assert_eq!(cfg.reasoning_replay_keep_recent, 12);
    }

    #[test]
    fn test_agents_config_repetition_guard_defaults_on_and_parses() {
        let cfg: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert!(cfg.repetition_guard);
        assert_eq!(cfg.repetition_threshold, 8);
        assert!(AgentsConfig::default().repetition_guard);
        let cfg: AgentsConfig =
            serde_json::from_str(r#"{"repetitionGuard": false, "repetitionThreshold": 5}"#)
                .unwrap();
        assert!(!cfg.repetition_guard);
        assert_eq!(cfg.repetition_threshold, 5);
    }

    #[test]
    fn test_agents_config_current_turn_compaction_defaults_off_and_parses_clear() {
        use crate::agent::turn_compaction::CurrentTurnCompaction;
        let cfg: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert_eq!(cfg.current_turn_compaction, CurrentTurnCompaction::Off);
        let cfg: AgentsConfig =
            serde_json::from_str(r#"{"currentTurnCompaction": "clear"}"#).unwrap();
        assert_eq!(cfg.current_turn_compaction, CurrentTurnCompaction::Clear);
    }

    #[test]
    fn test_agents_config_agent_model() {
        let cfg: AgentsConfig = serde_json::from_str(r#"{"model": "mistral"}"#).unwrap();
        assert_eq!(cfg.model, "mistral");
        assert_eq!(cfg.workspace, default_agent_workspace());
        assert_eq!(cfg.provider, default_agent_provider());
        assert_eq!(cfg.max_tokens, default_agent_max_tokens());
        assert_eq!(
            cfg.context_window_tokens,
            default_agent_context_window_tokens()
        );
        assert_eq!(cfg.context_block_limit, None);
        assert_eq!(cfg.temperature, default_agent_temperature());
        assert_eq!(cfg.max_tool_iterations, default_agent_max_tool_iterations());
        assert_eq!(
            cfg.max_tool_result_chars,
            default_agent_max_tool_result_chars()
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_provider_config_default() {
        let cfg = ProviderConfig::default();
        assert_eq!(cfg.api_key, String::new());
        assert_eq!(cfg.api_base, None);
        assert_eq!(cfg.extra_headers, None);
        assert_eq!(cfg.provider_back_end, None);
    }

    #[test]
    fn test_provider_config_reads_the_provider_back_end_in_both_spellings() {
        for (json, expected) in [
            (
                r#"{"providerBackEnd": "anthropic"}"#,
                ProviderBackend::Anthropic,
            ),
            (
                r#"{"providerBackEnd": "openai_compat"}"#,
                ProviderBackend::OpenAiCompat,
            ),
            (
                r#"{"provider_back_end": "openai_responses"}"#,
                ProviderBackend::OpenAiResponses,
            ),
        ] {
            let cfg: ProviderConfig = serde_json::from_str(json).unwrap();
            assert_eq!(cfg.provider_back_end, Some(expected), "{json}");
        }
        assert!(
            serde_json::from_str::<ProviderConfig>(r#"{"providerBackEnd": "gemini"}"#).is_err()
        );
    }

    #[test]
    fn test_provider_backend_config_names_match_serde() {
        for backend in ProviderBackend::ALL {
            assert_eq!(
                serde_json::to_value(backend).unwrap(),
                backend.config_name(),
                "{backend:?}"
            );
        }
    }

    #[test]
    fn test_provider_config_writes_the_provider_back_end_only_when_set() {
        let unset = serde_json::to_value(ProviderConfig::default()).unwrap();
        assert!(unset.get("providerBackEnd").is_none(), "{unset}");
        let set = serde_json::to_value(ProviderConfig {
            provider_back_end: Some(ProviderBackend::OpenAiResponses),
            ..ProviderConfig::default()
        })
        .unwrap();
        assert_eq!(set["providerBackEnd"], "openai_responses");
    }

    #[test]
    fn test_provider_config_deserialize_camel_case() {
        let json = r#"{"apiKey": "abc123", "apiBase": "https://api.provider.com", "extraHeaders": {"APP-Code": "123456"}}"#;
        let cfg: ProviderConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.api_key, "abc123");
        assert_eq!(cfg.api_base, Some("https://api.provider.com".to_string()));
        assert_eq!(
            cfg.extra_headers,
            Some(HashMap::from([(
                "APP-Code".to_string(),
                "123456".to_string()
            )]))
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_providers_config_deserialize_snake_case_aliases() {
        let json = r#"{"openrouter": {"apiKey": "abc123", "apiBase": "https://api.provider.com", "extraHeaders": {"APP-Code": "123456"}}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.openrouter.api_key, "abc123");
        assert_eq!(
            cfg.openrouter.api_base,
            Some("https://api.provider.com".to_string())
        );
        assert_eq!(
            cfg.openrouter.extra_headers,
            Some(HashMap::from([(
                "APP-Code".to_string(),
                "123456".to_string()
            )]))
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_providers_config_default_all_empty() {
        let cfg = ProvidersConfig::default();
        for provider in [
            &cfg.custom,
            &cfg.azure_openai,
            &cfg.anthropic,
            &cfg.openai,
            &cfg.openrouter,
        ] {
            assert_eq!(provider.api_key, "");
            assert_eq!(provider.api_base, None);
            assert_eq!(provider.extra_headers, None);
        }
    }

    #[test]
    fn test_providers_config_absent_providers_default() {
        // Only "anthropic" is provided; all other providers should have empty defaults.
        let json = r#"{"anthropic": {"apiKey": "sk-ant-123"}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.anthropic.api_key, "sk-ant-123");
        assert_eq!(cfg.openai.api_key, "");
        assert_eq!(cfg.openrouter.api_key, "");
        assert_eq!(cfg.azure_openai.api_key, "");
        assert_eq!(cfg.custom.api_key, "");
    }

    #[test]
    fn test_providers_config_multiple_providers() {
        let json = r#"{
            "openai": {"apiKey": "sk-openai"},
            "anthropic": {"apiKey": "sk-anthropic"},
            "openrouter": {"apiKey": "sk-openrouter"}
        }"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.openai.api_key, "sk-openai");
        assert_eq!(cfg.anthropic.api_key, "sk-anthropic");
        assert_eq!(cfg.openrouter.api_key, "sk-openrouter");
        assert_eq!(cfg.azure_openai.api_key, "");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_providers_config_azure_openai_snake_case_alias() {
        let json = r#"{"azure_openai": {"apiKey": "az-key", "apiBase": "https://mydeployment.openai.azure.com"}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.azure_openai.api_key, "az-key");
        assert_eq!(
            cfg.azure_openai.api_base,
            Some("https://mydeployment.openai.azure.com".to_string())
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_providers_config_azure_openai_camel_case() {
        let json = r#"{"azureOpenai": {"apiKey": "az-key"}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.azure_openai.api_key, "az-key");
    }

    #[test]
    fn test_providers_config_custom_provider() {
        let json = r#"{"custom": {"apiKey": "local-key", "apiBase": "http://localhost:11434/v1"}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.custom.api_key, "local-key");
        assert_eq!(
            cfg.custom.api_base,
            Some("http://localhost:11434/v1".to_string())
        );
        assert!(cfg.validate().is_ok());
    }

    // ── HeartbeatConfig ───────────────────────────────────────────────────────

    #[test]
    fn test_heartbeat_defaults() {
        let cfg = HeartbeatConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.interval_s, 30 * 60);
        assert_eq!(cfg.keep_recent_messages, 8);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_heartbeat_deserialize_camel_case() {
        let json = r#"{"enabled": false, "intervalS": 600, "keepRecentMessages": 4}"#;
        let cfg: HeartbeatConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.interval_s, 600);
        assert_eq!(cfg.keep_recent_messages, 4);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_heartbeat_deserialize_snake_case_aliases() {
        let json = r#"{"enabled": true, "interval_s": 120, "keep_recent_messages": 16}"#;
        let cfg: HeartbeatConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.interval_s, 120);
        assert_eq!(cfg.keep_recent_messages, 16);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_heartbeat_absent_fields_use_defaults() {
        // Only "enabled" is supplied; other fields fall back to defaults.
        let json = r#"{"enabled": false}"#;
        let cfg: HeartbeatConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.interval_s, default_heartbeat_interval_s());
        assert_eq!(
            cfg.keep_recent_messages,
            default_heartbeat_keep_recent_messages()
        );
    }

    #[test]
    fn test_heartbeat_validation_rejects_zero_interval() {
        let json = r#"{"intervalS": 0}"#;
        let cfg: HeartbeatConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_heartbeat_validation_rejects_zero_keep_recent() {
        let json = r#"{"keepRecentMessages": 0}"#;
        let cfg: HeartbeatConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── ApiConfig ─────────────────────────────────────────────────────────────

    #[test]
    fn test_api_defaults() {
        let cfg = ApiConfig::default();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 8900);
        assert_eq!(cfg.timeout, 120.0);
        assert!(!cfg.jwt.enabled);
        assert_eq!(cfg.jwt.iss, "rust-bot");
        assert_eq!(cfg.jwt.aud, "/ws");
        assert!(cfg.cors.enabled);
        assert_eq!(cfg.cors.origins, vec!["*".to_string()]);
        assert_eq!(cfg.web_root, None);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_api_web_root_deserialize() {
        let json = r#"{"webRoot": "./web"}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.web_root, Some("./web".to_string()));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_cors_deserialize_nested_under_api() {
        let json = r#"{
            "cors": {
                "enabled": true,
                "origins": ["https://app.example.com", "http://localhost:5173"]
            }
        }"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.cors.enabled);
        assert_eq!(
            cfg.cors.origins,
            vec![
                "https://app.example.com".to_string(),
                "http://localhost:5173".to_string()
            ]
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_cors_can_be_disabled() {
        let json = r#"{"cors": {"enabled": false}}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.cors.enabled);
        assert_eq!(cfg.cors.origins, vec!["*".to_string()]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_api_deserialize_camel_case() {
        let json = r#"{"host": "0.0.0.0", "port": 9000, "timeout": 30.5}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.timeout, 30.5);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_api_absent_fields_use_defaults() {
        let json = r#"{"port": 8080}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.host, default_api_host());
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.timeout, default_api_timeout());
    }

    #[test]
    fn test_api_empty_object_uses_all_defaults() {
        let cfg: ApiConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 8900);
        assert_eq!(cfg.timeout, 120.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_api_validation_rejects_port_zero() {
        let json = r#"{"port": 0}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_api_validation_rejects_negative_timeout() {
        let json = r#"{"timeout": -1.0}"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── JwtConfig ─────────────────────────────────────────────────────────────

    #[test]
    fn test_jwt_defaults() {
        let cfg = JwtConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(
            cfg.private_key_path,
            "./.rust-bot/credentials/private_key.pem"
        );
        assert_eq!(
            cfg.public_key_path,
            "./.rust-bot/credentials/public_key.pem"
        );
        assert_eq!(cfg.iss, "rust-bot");
        assert_eq!(cfg.aud, DEFAULT_AUD);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_jwt_enabled_requires_non_empty_aud() {
        let cfg = JwtConfig {
            enabled: true,
            aud: String::new(),
            ..JwtConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_jwt_enabled_with_aud_ok() {
        let cfg = JwtConfig {
            enabled: true,
            aud: "https://api.example.com".to_string(),
            ..JwtConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_jwt_deserialize_nested_under_api() {
        let json = r#"{
            "jwt": {
                "enabled": true,
                "privateKeyPath": "/keys/private_key.pem",
                "publicKeyPath": "/keys/public_key.pem",
                "iss": "my-bot",
                "aud": "https://api.example.com"
            }
        }"#;
        let cfg: ApiConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.jwt.enabled);
        assert_eq!(cfg.jwt.private_key_path, "/keys/private_key.pem");
        assert_eq!(cfg.jwt.public_key_path, "/keys/public_key.pem");
        assert_eq!(cfg.jwt.iss, "my-bot");
        assert_eq!(cfg.jwt.aud, "https://api.example.com");
        assert!(cfg.validate().is_ok());
    }

    // ── GatewayConfig ─────────────────────────────────────────────────────────

    #[test]
    fn test_gateway_defaults() {
        let cfg = GatewayConfig::default();
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 18790);
        // nested HeartbeatConfig should also have its own defaults
        assert!(cfg.heartbeat.enabled);
        assert_eq!(cfg.heartbeat.interval_s, 30 * 60);
        assert_eq!(cfg.heartbeat.keep_recent_messages, 8);
        assert_eq!(cfg.web_root, None);
        assert!(cfg.strapi_sso.strapi_url.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_shutdown_grace_default_and_deserialize() {
        assert_eq!(GatewayConfig::default().shutdown_grace_secs, 8);
        let cfg: GatewayConfig = serde_json::from_str(r#"{"shutdownGraceSecs": 0}"#).unwrap();
        assert_eq!(cfg.shutdown_grace_secs, 0);
        let cfg: GatewayConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.shutdown_grace_secs, 8);
    }

    #[test]
    fn test_gateway_strapi_sso_deserialize() {
        let json = r#"{"strapiSso": {"strapiUrl": "http://localhost:1337"}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.strapi_sso.strapi_url, "http://localhost:1337");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_web_root_deserialize() {
        let json = r#"{"webRoot": "./websockets-chat-web"}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.web_root, Some("./websockets-chat-web".to_string()));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_web_root_deserialize_snake_case_alias() {
        let json = r#"{"web_root": "./websockets-chat-web"}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.web_root, Some("./websockets-chat-web".to_string()));
    }

    #[test]
    fn test_gateway_deserialize_top_level_fields() {
        let json = r#"{"host": "127.0.0.1", "port": 9090}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 9090);
        // heartbeat not supplied → defaults
        assert!(cfg.heartbeat.enabled);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_deserialize_nested_heartbeat() {
        let json =
            r#"{"heartbeat": {"enabled": false, "intervalS": 300, "keepRecentMessages": 4}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.host, default_gateway_host());
        assert_eq!(cfg.port, default_gateway_port());
        assert!(!cfg.heartbeat.enabled);
        assert_eq!(cfg.heartbeat.interval_s, 300);
        assert_eq!(cfg.heartbeat.keep_recent_messages, 4);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_deserialize_snake_case_aliases() {
        let json = r#"{"host": "10.0.0.1", "port": 18791, "heartbeat": {"interval_s": 60}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.host, "10.0.0.1");
        assert_eq!(cfg.port, 18791);
        assert_eq!(cfg.heartbeat.interval_s, 60);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_gateway_validation_rejects_port_zero() {
        let json = r#"{"port": 0}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_gateway_validation_propagates_nested_error() {
        // heartbeat.intervalS = 0 should fail garde validation on the nested struct
        let json = r#"{"heartbeat": {"intervalS": 0}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── WebSearchConfig ───────────────────────────────────────────────────────

    #[test]
    fn test_web_search_defaults() {
        let cfg = WebSearchConfig::default();
        assert_eq!(cfg.provider, WebSearchProvider::ExaFree);
        assert_eq!(cfg.api_key, "");
        assert_eq!(cfg.base_url, "");
        assert_eq!(cfg.max_results, 20);
        assert_eq!(cfg.timeout, 30);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_search_deserialize_camel_case() {
        let json = r#"{"provider": "brave", "apiKey": "bk-123", "maxResults": 10, "timeout": 60}"#;
        let cfg: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.provider, WebSearchProvider::Brave);
        assert_eq!(cfg.api_key, "bk-123");
        assert_eq!(cfg.max_results, 10);
        assert_eq!(cfg.timeout, 60);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_search_deserialize_snake_case_aliases() {
        let json = r#"{"provider": "exa", "api_key": "", "base_url": "http://localhost:8080", "max_results": 3, "timeout": 15}"#;
        let cfg: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.provider, WebSearchProvider::Exa);
        assert_eq!(cfg.base_url, "http://localhost:8080");
        assert_eq!(cfg.max_results, 3);
        assert_eq!(cfg.timeout, 15);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_search_absent_fields_use_defaults() {
        let json = r#"{"provider": "exa"}"#;
        let cfg: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.provider, WebSearchProvider::Exa);
        assert_eq!(cfg.max_results, default_web_search_max_results());
        assert_eq!(cfg.timeout, default_web_search_timeout());
        assert_eq!(cfg.api_key, "");
        assert_eq!(cfg.base_url, "");
    }

    #[test]
    fn test_web_search_exa_free_round_trip() {
        let cfg: WebSearchConfig = serde_json::from_str(r#"{"provider": "exa_free"}"#).unwrap();
        assert_eq!(cfg.provider, WebSearchProvider::ExaFree);
        assert_eq!(
            serde_json::to_value(WebSearchProvider::ExaFree).unwrap(),
            serde_json::json!("exa_free")
        );
        assert_eq!(WebSearchProvider::ExaFree.as_str(), "exa_free");
    }

    #[test]
    fn test_web_search_deserialize_duckduckgo_explicit() {
        let cfg: WebSearchConfig = serde_json::from_str(r#"{"provider": "duckduckgo"}"#).unwrap();
        assert_eq!(cfg.provider, WebSearchProvider::DuckDuckGo);
    }

    #[test]
    fn test_web_search_deserialize_rejects_unknown_provider() {
        let json = r#"{"provider": "tavily"}"#;
        assert!(serde_json::from_str::<WebSearchConfig>(json).is_err());
    }

    #[test]
    fn test_web_search_validation_rejects_zero_max_results() {
        let json = r#"{"maxResults": 0}"#;
        let cfg: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_web_search_validation_rejects_zero_timeout() {
        let json = r#"{"timeout": 0}"#;
        let cfg: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── WebToolsConfig ────────────────────────────────────────────────────────

    #[test]
    fn test_web_tools_defaults() {
        let cfg = WebToolsConfig::default();
        assert!(cfg.enable);
        assert_eq!(cfg.proxy, None);
        assert_eq!(cfg.timeout, 60);
        // nested search should carry WebSearchConfig defaults
        assert_eq!(cfg.search.provider, WebSearchProvider::ExaFree);
        assert_eq!(cfg.search.max_results, 20);
        assert_eq!(cfg.search.timeout, 30);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_tools_deserialize_disable() {
        let json = r#"{"enable": false}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enable);
        assert_eq!(cfg.proxy, None);
        assert_eq!(cfg.timeout, 60);
        assert_eq!(cfg.search.provider, WebSearchProvider::ExaFree);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_tools_deserialize_proxy() {
        let json = r#"{"proxy": "http://127.0.0.1:7890"}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.proxy, Some("http://127.0.0.1:7890".to_string()));
        assert!(cfg.enable);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_tools_deserialize_socks5_proxy() {
        let json = r#"{"proxy": "socks5://127.0.0.1:1080"}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.proxy, Some("socks5://127.0.0.1:1080".to_string()));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_tools_deserialize_timeout() {
        let json = r#"{"timeout": 45}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.timeout, 45);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_web_tools_validation_rejects_zero_timeout() {
        let json = r#"{"timeout": 0}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_web_tools_deserialize_nested_search() {
        let json = r#"{"search": {"provider": "brave", "apiKey": "bk-key", "maxResults": 8}}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.search.provider, WebSearchProvider::Brave);
        assert_eq!(cfg.search.api_key, "bk-key");
        assert_eq!(cfg.search.max_results, 8);
        assert!(cfg.validate().is_ok());
    }

    // ── QuestionToolConfig ────────────────────────────────────────────────────

    #[test]
    fn test_question_tool_defaults() {
        let cfg = QuestionToolConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_question_tool_timeout_defaults_to_ten_minutes() {
        assert_eq!(QuestionToolConfig::default().timeout_seconds, 600);
        let cfg: QuestionToolConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.timeout_seconds, 600);
    }

    #[test]
    fn test_question_tool_timeout_deserializes_camel_and_snake_case() {
        let camel: QuestionToolConfig =
            serde_json::from_str(r#"{"timeoutSeconds": 3600}"#).unwrap();
        assert_eq!(camel.timeout_seconds, 3600);
        let snake: QuestionToolConfig = serde_json::from_str(r#"{"timeout_seconds": 90}"#).unwrap();
        assert_eq!(snake.timeout_seconds, 90);
    }

    #[test]
    fn test_question_tool_timeout_of_zero_is_invalid() {
        let cfg: QuestionToolConfig = serde_json::from_str(r#"{"timeoutSeconds": 0}"#).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_question_tool_deserialize_disable() {
        let json = r#"{"enabled": false}"#;
        let cfg: QuestionToolConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enabled);
    }

    #[test]
    fn test_question_tool_deserialize_disable_via_enable_alias() {
        let json = r#"{"enable": false}"#;
        let cfg: QuestionToolConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enabled);
    }

    // ── SkillsToolConfig ──────────────────────────────────────────────────────

    #[test]
    fn test_skills_tool_defaults_to_off() {
        let cfg = SkillsToolConfig::default();
        assert!(!cfg.enabled);
        assert!(!cfg.require_approval);
        assert_eq!(cfg.max_skill_chars, 100_000);
        assert_eq!(cfg.max_description_chars, 1_024);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_skills_tool_empty_object_takes_defaults() {
        let cfg: SkillsToolConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.max_skill_chars, 100_000);
        assert_eq!(cfg.max_description_chars, 1_024);
    }

    #[test]
    fn test_skills_tool_deserializes_camel_case() {
        let json = r#"{"enabled": true, "requireApproval": true,
                       "maxSkillChars": 2000, "maxDescriptionChars": 40}"#;
        let cfg: SkillsToolConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enabled);
        assert!(cfg.require_approval);
        assert_eq!(cfg.max_skill_chars, 2000);
        assert_eq!(cfg.max_description_chars, 40);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_skills_tool_deserializes_snake_case_and_enable_alias() {
        let json = r#"{"enable": true, "require_approval": true,
                       "max_skill_chars": 3000, "max_description_chars": 50}"#;
        let cfg: SkillsToolConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enabled);
        assert!(cfg.require_approval);
        assert_eq!(cfg.max_skill_chars, 3000);
        assert_eq!(cfg.max_description_chars, 50);
    }

    #[test]
    fn test_skills_tool_limits_below_minimum_are_invalid() {
        let too_small_skill: SkillsToolConfig =
            serde_json::from_str(r#"{"maxSkillChars": 500}"#).unwrap();
        assert!(too_small_skill.validate().is_err());
        let too_small_description: SkillsToolConfig =
            serde_json::from_str(r#"{"maxDescriptionChars": 8}"#).unwrap();
        assert!(too_small_description.validate().is_err());
    }

    #[test]
    fn test_skills_tool_config_lives_under_tools_skills() {
        let json = r#"{"skills": {"enabled": true}}"#;
        let tools: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(tools.skills.enabled);
        assert!(!ToolsConfig::default().skills.enabled);
    }

    #[test]
    fn test_skills_tool_invalid_limit_fails_tools_validation() {
        let json = r#"{"skills": {"maxSkillChars": 10}}"#;
        let tools: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(tools.validate().is_err());
    }

    #[test]
    fn test_skills_tool_scoped_approval_only_when_not_already_confirming() {
        let config = SkillsToolConfig {
            enabled: true,
            require_approval: true,
            ..SkillsToolConfig::default()
        };
        assert!(config.needs_scoped_approval(false));
        assert!(!config.needs_scoped_approval(true));
        let not_requested = SkillsToolConfig {
            enabled: true,
            ..SkillsToolConfig::default()
        };
        assert!(!not_requested.needs_scoped_approval(false));
        let disabled = SkillsToolConfig {
            require_approval: true,
            ..SkillsToolConfig::default()
        };
        assert!(!disabled.needs_scoped_approval(false));
    }

    #[test]
    fn test_web_tools_validation_propagates_nested_error() {
        // search.maxResults = 0 should fail garde validation on the nested struct
        let json = r#"{"search": {"maxResults": 0}}"#;
        let cfg: WebToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── ExecToolConfig ────────────────────────────────────────────────────────

    #[test]
    fn test_exec_tool_defaults() {
        let cfg = ExecToolConfig::default();
        assert!(cfg.enable);
        assert_eq!(cfg.timeout, 60);
        assert_eq!(cfg.path_append, "");
        assert_eq!(cfg.sandbox, "");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_exec_tool_deserialize_camel_case() {
        let json = r#"{"enable": false, "timeout": 120, "pathAppend": "/usr/local/bin", "sandbox": "bwrap"}"#;
        let cfg: ExecToolConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.enable);
        assert_eq!(cfg.timeout, 120);
        assert_eq!(cfg.path_append, "/usr/local/bin");
        assert_eq!(cfg.sandbox, "bwrap");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_exec_tool_deserialize_snake_case_aliases() {
        let json = r#"{"enable": true, "timeout": 30, "path_append": "/opt/bin", "sandbox": ""}"#;
        let cfg: ExecToolConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enable);
        assert_eq!(cfg.timeout, 30);
        assert_eq!(cfg.path_append, "/opt/bin");
        assert_eq!(cfg.sandbox, "");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_exec_tool_absent_fields_use_defaults() {
        let json = r#"{"sandbox": "bwrap"}"#;
        let cfg: ExecToolConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enable);
        assert_eq!(cfg.timeout, default_exec_tool_timeout());
        assert_eq!(cfg.path_append, "");
        assert_eq!(cfg.sandbox, "bwrap");
    }

    #[test]
    fn test_exec_tool_validation_rejects_zero_timeout() {
        let json = r#"{"timeout": 0}"#;
        let cfg: ExecToolConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── McpServerConfig ───────────────────────────────────────────────────────

    #[test]
    fn test_mcp_server_defaults() {
        let cfg = McpServerConfig::default();
        assert_eq!(cfg.transport_type, None);
        assert_eq!(cfg.command, "");
        assert!(cfg.args.is_empty());
        assert!(cfg.env.is_empty());
        assert_eq!(cfg.url, "");
        assert!(cfg.headers.is_empty());
        assert_eq!(cfg.tool_timeout, 30);
        assert_eq!(cfg.enabled_tools, vec!["*"]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_deserialize_stdio() {
        let json = r#"{
            "type": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem"],
            "env": {"NODE_ENV": "production"}
        }"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.transport_type, Some(McpTransportType::Stdio));
        assert_eq!(cfg.command, "npx");
        assert_eq!(
            cfg.args,
            vec!["-y", "@modelcontextprotocol/server-filesystem"]
        );
        assert_eq!(
            cfg.env.get("NODE_ENV").map(String::as_str),
            Some("production")
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_deserialize_sse() {
        let json = r#"{
            "type": "sse",
            "url": "http://localhost:8080/sse",
            "headers": {"Authorization": "Bearer token123"}
        }"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.transport_type, Some(McpTransportType::Sse));
        assert_eq!(cfg.url, "http://localhost:8080/sse");
        assert_eq!(
            cfg.headers.get("Authorization").map(String::as_str),
            Some("Bearer token123")
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_deserialize_streamable_http() {
        let json = r#"{"type": "streamableHttp", "url": "https://mcp.example.com/v1"}"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.transport_type, Some(McpTransportType::StreamableHttp));
        assert_eq!(cfg.url, "https://mcp.example.com/v1");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_enabled_tools_subset() {
        let json = r#"{"enabledTools": ["read_file", "mcp_fs_write_file"]}"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.enabled_tools, vec!["read_file", "mcp_fs_write_file"]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_enabled_tools_empty_disables_all() {
        let json = r#"{"enabledTools": []}"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.enabled_tools.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_snake_case_aliases() {
        let json = r#"{"tool_timeout": 90, "enabled_tools": ["search"]}"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.tool_timeout, 90);
        assert_eq!(cfg.enabled_tools, vec!["search"]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_validation_rejects_zero_timeout() {
        let json = r#"{"toolTimeout": 0}"#;
        let cfg: McpServerConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── ToolsConfig ───────────────────────────────────────────────────────────

    #[test]
    fn test_tools_config_defaults() {
        let cfg = ToolsConfig::default();
        assert!(cfg.web.enable);
        assert!(cfg.exec.enable);
        assert!(!cfg.restrict_to_workspace);
        assert!(!cfg.confirm_before_execute);
        assert_eq!(
            cfg.execute_timeout_seconds, 0,
            "the timeout is off by default"
        );
        assert!(cfg.mcp_servers.is_empty());
        assert!(cfg.ssrf_whitelist.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_restrict_to_workspace() {
        let json = r#"{"restrictToWorkspace": true}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.restrict_to_workspace);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_confirm_before_execute() {
        let json = r#"{"confirmBeforeExecute": true}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.confirm_before_execute);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_execute_timeout_seconds_accepts_both_spellings() {
        for json in [
            r#"{"executeTimeoutSeconds": 90}"#,
            r#"{"execute_timeout_seconds": 90}"#,
        ] {
            let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
            assert_eq!(cfg.execute_timeout_seconds, 90);
            assert!(cfg.validate().is_ok());
        }
    }

    #[test]
    fn test_tools_config_confirm_before_execute_snake_case_alias() {
        let json = r#"{"confirm_before_execute": true}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.confirm_before_execute);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_snake_case_alias() {
        let json = r#"{"restrict_to_workspace": true}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.restrict_to_workspace);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_mcp_servers() {
        let json = r#"{
            "mcpServers": {
                "filesystem": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem"]
                },
                "search": {
                    "type": "sse",
                    "url": "http://localhost:8080/sse"
                }
            }
        }"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.mcp_servers.len(), 2);
        let fs = cfg.mcp_servers.get("filesystem").unwrap();
        assert_eq!(fs.transport_type, Some(McpTransportType::Stdio));
        assert_eq!(fs.command, "npx");
        let search = cfg.mcp_servers.get("search").unwrap();
        assert_eq!(search.transport_type, Some(McpTransportType::Sse));
        assert_eq!(search.url, "http://localhost:8080/sse");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_mcp_server_enabled_defaults_to_true_and_can_be_switched_off() {
        let json = r#"{
            "mcpServers": {
                "on": {"command": "npx"},
                "off": {"command": "npx", "enabled": false}
            }
        }"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.mcp_servers["on"].enabled);
        assert!(!cfg.mcp_servers["off"].enabled);
        assert!(McpServerConfig::default().enabled);
    }

    #[test]
    fn test_tools_config_ssrf_whitelist() {
        let json = r#"{"ssrfWhitelist": ["100.64.0.0/10", "192.168.0.0/16"]}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.ssrf_whitelist, vec!["100.64.0.0/10", "192.168.0.0/16"]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_nested_web_override() {
        let json = r#"{"web": {"enable": false, "search": {"provider": "brave"}}}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(!cfg.web.enable);
        assert_eq!(cfg.web.search.provider, WebSearchProvider::Brave);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_tools_config_validation_propagates_nested_error() {
        // exec.timeout = 0 should bubble up through #[garde(dive)]
        let json = r#"{"exec": {"timeout": 0}}"#;
        let cfg: ToolsConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    // ── Config ────────────────────────────────────────────────────────────────

    #[test]
    fn test_config_defaults() {
        let cfg = Config::default();
        assert_eq!(cfg.agents.model, default_agent_model());
        assert_eq!(cfg.agents.workspace, default_agent_workspace());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_empty_object_uses_all_defaults() {
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.agents.model, default_agent_model());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_deserialize_nested_agents() {
        let json = r#"{"agents": {"model": "gpt-4o", "maxTokens": 4096}}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.agents.model, "gpt-4o");
        assert_eq!(cfg.agents.max_tokens, 4096);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_snake_case_alias() {
        let model = "claude-3-5-sonnet";
        let json = format!("{{\"agents\": {{\"model\": \"{model}\"}}}}");
        let cfg: Config = serde_json::from_str(json.as_str()).unwrap();
        assert_eq!(cfg.agents.model, model);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_validation_propagates_nested_error() {
        // agents.maxTokens = 0 violates garde(range(min = 1))
        let json = r#"{"agents": {"maxTokens": 0}}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_config_channels_config() {
        let json = r#"{"channels": {"sendProgress": false, "sendMaxRetries": 5, "transcriptionProvider": "test"}}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert!(!cfg.channels.send_progress);
        assert_eq!(cfg.channels.send_max_retries, 5);
        assert_eq!(
            cfg.channels.transcription_provider,
            Some("test".to_string())
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_match_openai_compat_provider() {
        let json = r#"
{
"providers": {"openai": {"api_key": "test", "model": "gpt-5-mini"}},
"channels": {"sendProgress": false, "sendMaxRetries": 5, "transcriptionProvider": "test"}
}
        "#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        let p = cfg.get_provider(Some("gpt-5-mini"));
        let name = cfg.get_provider_name(Some("gpt-5-mini"));
        assert!(p.is_some());
        assert_eq!(p.unwrap().api_key, "test");
        assert!(name.is_some());
        println!("provider: {:?}", name.unwrap());
    }

    #[test]
    fn test_config_match_openai_codex_provider() {
        let json = r#"
{
"providers": {"openai": {"api_key": "test", "model": "gpt-5.2-codex"}},
"channels": {"sendProgress": false, "sendMaxRetries": 5, "transcriptionProvider": "test"},
"tools": {"ssrfWhitelist": ["100.64.0.0/10", "192.168.0.0/16"]}
}
        "#;
        let mut cfg: Config = serde_json::from_str(json).unwrap();
        cfg.agents.provider = "auto".to_string();
        let p = cfg.get_provider(Some("gpt-5.2-codex"));
        let name = cfg.get_provider_name(Some("gpt-5.2-codex"));
        let ssrf_whitelist = cfg.tools.ssrf_whitelist.clone();
        assert!(p.is_some());
        assert_eq!(p.unwrap().api_key, "test");
        assert!(name.is_some());
        assert_eq!(ssrf_whitelist, vec!["100.64.0.0/10", "192.168.0.0/16"]);
        println!("provider: {:?}", name.unwrap());
    }

    #[test]
    fn test_model_preset_config_defaults() {
        let cfg = ModelPresetConfig::default();
        assert_eq!(cfg.model, "");
        assert_eq!(cfg.provider, "auto");
        assert_eq!(cfg.max_tokens, default_agent_max_tokens());
        assert_eq!(
            cfg.context_window_tokens,
            default_agent_context_window_tokens()
        );
        assert_eq!(cfg.temperature, default_agent_temperature());
        assert_eq!(cfg.reasoning_effort, None);
        assert_eq!(cfg.label, None);
    }

    /// The Models page form takes its drop-downs and bounds from the preset schema, so
    /// they must be the shared lists and the garde ranges.
    #[test]
    fn model_preset_schema_offers_the_shared_choices_and_ranges() {
        let schema = serde_json::to_value(schemars::schema_for!(ModelPresetConfig)).unwrap();
        let properties = &schema["properties"];
        assert_eq!(
            properties["provider"]["x-choices"],
            serde_json::json!(MODEL_PRESET_PROVIDER_CHOICES)
        );
        assert_eq!(
            properties["reasoningEffort"]["x-choices"],
            serde_json::json!(REASONING_EFFORT_CHOICES)
        );
        assert_eq!(properties["maxTokens"]["minimum"], 1);
        assert_eq!(properties["contextWindowTokens"]["minimum"], 1);
        assert_eq!(properties["temperature"]["minimum"], 0.0);
        assert_eq!(properties["temperature"]["maximum"], 1.0);
        assert_eq!(properties["temperature"]["default"], 0.1);
        let names: Vec<&String> = properties.as_object().unwrap().keys().collect();
        assert_eq!(
            names,
            [
                "label",
                "model",
                "provider",
                "maxTokens",
                "contextWindowTokens",
                "temperature",
                "reasoningEffort"
            ]
        );
    }

    /// Every provider the Models page offers must be one the factory can build.
    #[test]
    fn every_model_preset_provider_choice_can_be_built_by_the_factory() {
        let mut config = Config::default();
        config.providers.openai.api_key = "test-key".to_string();
        for provider in MODEL_PRESET_PROVIDER_CHOICES {
            let built =
                crate::providers::factory::create_provider_for(&config, "some-model", provider);
            assert!(built.is_ok(), "{provider}: {:?}", built.err());
        }
    }

    #[test]
    fn ollama_is_a_model_preset_provider_choice() {
        assert!(MODEL_PRESET_PROVIDER_CHOICES.contains(&"ollama"));
    }

    #[test]
    fn a_configured_ollama_routes_by_keyword_and_default_base_without_a_key() {
        let mut config = Config::default();
        config.providers.ollama.api_base = Some("http://localhost:11434/v1".to_string());
        let spec = crate::providers::registry::find_by_name("ollama").unwrap();
        assert!(spec.is_local);
        assert_eq!(
            spec.default_api_base.as_deref(),
            Some("http://localhost:11434/v1")
        );
        let (_, name) = config.match_provider(Some("ollama/qwen3.8:27b"));
        assert_eq!(name.as_deref(), Some("ollama"));
    }

    #[test]
    fn test_model_preset_config_deserializes_camel_case_and_defaults() {
        let json = r#"{"model": "anthropic/claude-opus-4-6", "provider": "anthropic", "temperature": 0.5}"#;
        let cfg: ModelPresetConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.model, "anthropic/claude-opus-4-6");
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.temperature, 0.5);
        assert_eq!(cfg.max_tokens, default_agent_max_tokens());
        assert_eq!(
            cfg.context_window_tokens,
            default_agent_context_window_tokens()
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_config_rejects_reserved_default_preset_name() {
        let mut cfg = Config::default();
        cfg.model_presets.insert(
            RESERVED_MODEL_PRESET_NAME.to_string(),
            ModelPresetConfig {
                model: "some-model".to_string(),
                ..ModelPresetConfig::default()
            },
        );
        assert!(validate_model_presets(&cfg).is_err());
    }

    #[test]
    fn test_config_rejects_empty_model_in_preset() {
        let mut cfg = Config::default();
        cfg.model_presets
            .insert("fast".to_string(), ModelPresetConfig::default());
        let err = validate_model_presets(&cfg).unwrap_err();
        assert!(err.contains("fast"));
        assert!(err.contains("must not be empty"));
    }

    #[test]
    fn test_config_rejects_unknown_referenced_preset() {
        let mut cfg = Config::default();
        cfg.agents.model_preset = Some("nope".to_string());
        let err = validate_model_presets(&cfg).unwrap_err();
        assert!(err.contains("nope"));
    }

    #[test]
    fn test_config_rejects_unknown_referenced_dream_preset() {
        let mut cfg = Config::default();
        cfg.agents.dream.dream_model_preset = Some("nope".to_string());
        let err = validate_model_presets(&cfg).unwrap_err();
        assert!(err.contains("nope"));
    }

    #[test]
    fn test_config_accepts_valid_preset_with_flat_fallback() {
        let mut cfg = Config::default();
        cfg.model_presets.insert(
            "fast".to_string(),
            ModelPresetConfig {
                model: "openai/gpt-4.1-mini".to_string(),
                provider: "openai".to_string(),
                ..ModelPresetConfig::default()
            },
        );
        // agents.model_preset left None -> falls back to implicit "default"; still valid.
        assert!(validate_model_presets(&cfg).is_ok());

        cfg.agents.model_preset = Some("fast".to_string());
        assert!(validate_model_presets(&cfg).is_ok());

        cfg.agents.model_preset = Some(RESERVED_MODEL_PRESET_NAME.to_string());
        assert!(validate_model_presets(&cfg).is_ok());
    }

    #[test]
    fn test_config_dive_validates_preset_numeric_ranges() {
        let mut cfg = Config::default();
        cfg.model_presets.insert(
            "bad".to_string(),
            ModelPresetConfig {
                model: "openai/gpt-4.1-mini".to_string(),
                temperature: 5.0,
                ..ModelPresetConfig::default()
            },
        );
        assert!(validate_model_presets(&cfg).is_err());
    }

    #[test]
    fn test_config_model_presets_empty_by_default_is_noop() {
        let cfg = Config::default();
        assert!(cfg.model_presets.is_empty());
        assert!(validate_model_presets(&cfg).is_ok());
    }

    // ── tools.acp ───────────────────────────────────────────────────────────

    #[test]
    fn acp_defaults_are_off_and_conservative() {
        let acp = AcpConfig::default();
        assert!(!acp.enabled);
        assert_eq!(acp.max_depth, 2);
        assert!(acp.allow_dynamic_agents);
        assert_eq!(acp.default_timeout_secs, 600);
        assert_eq!(acp.shutdown_grace_secs, 180);
        assert_eq!(acp.permission_policy, AcpPermissionPolicy::AutoApproveRead);
        assert_eq!(acp.session_scope, AcpSessionScope::PerParentSession);
        assert!(acp.launch_presets.is_empty());
        assert!(!Config::default().tools.acp.enabled);
    }

    #[test]
    fn acp_parses_camel_case_and_snake_case() {
        let camel: AcpConfig = serde_json::from_str(
            r#"{"enabled": true, "maxDepth": 1, "allowDynamicAgents": false,
                "defaultTimeoutSecs": 30, "shutdownGraceSecs": 5,
                "permissionPolicy": "escalate", "sessionScope": "shared",
                "launchPresets": {"gemini": {"command": ["gemini", "--acp"]}}}"#,
        )
        .unwrap();
        assert!(camel.enabled);
        assert_eq!(camel.max_depth, 1);
        assert!(!camel.allow_dynamic_agents);
        assert_eq!(camel.default_timeout_secs, 30);
        assert_eq!(camel.shutdown_grace_secs, 5);
        assert_eq!(camel.permission_policy, AcpPermissionPolicy::Escalate);
        assert_eq!(camel.session_scope, AcpSessionScope::Shared);
        assert_eq!(
            camel.launch_presets["gemini"].command,
            vec!["gemini", "--acp"]
        );

        let snake: AcpConfig = serde_json::from_str(
            r#"{"max_depth": 3, "allow_dynamic_agents": false, "permission_policy": "allow-all"}"#,
        )
        .unwrap();
        assert_eq!(snake.max_depth, 3);
        assert!(!snake.allow_dynamic_agents);
        assert_eq!(snake.permission_policy, AcpPermissionPolicy::AllowAll);
    }

    #[test]
    fn acp_rejects_an_unknown_policy() {
        assert!(serde_json::from_str::<AcpConfig>(r#"{"permissionPolicy": "yolo"}"#).is_err());
        assert!(serde_json::from_str::<AcpConfig>(r#"{"sessionScope": "everyone"}"#).is_err());
    }

    #[test]
    fn acp_validation_rejects_zero_timeouts_and_empty_presets() {
        let zero_timeout: AcpConfig = serde_json::from_str(r#"{"defaultTimeoutSecs": 0}"#).unwrap();
        assert!(zero_timeout.validate().is_err());
        let zero_grace: AcpConfig = serde_json::from_str(r#"{"shutdownGraceSecs": 0}"#).unwrap();
        assert!(zero_grace.validate().is_err());
        let empty_preset: AcpConfig =
            serde_json::from_str(r#"{"launchPresets": {"x": {"command": []}}}"#).unwrap();
        assert!(empty_preset.validate().is_err());
        assert!(AcpConfig::default().validate().is_ok());
    }

    #[test]
    fn acp_round_trips_inside_the_tools_config() {
        let mut tools = ToolsConfig::default();
        tools.acp.enabled = true;
        tools.acp.permission_policy = AcpPermissionPolicy::Escalate;
        let text = serde_json::to_string(&tools).unwrap();
        assert!(text.contains(r#""permissionPolicy":"escalate""#), "{text}");
        let back: ToolsConfig = serde_json::from_str(&text).unwrap();
        assert!(back.acp.enabled);
        assert_eq!(back.acp.permission_policy, AcpPermissionPolicy::Escalate);
    }

    #[test]
    fn rebase_default_paths_moves_built_in_defaults_into_the_instance_dir() {
        let instance_dir = Path::new("/project/.rust-bot");
        let mut config = Config::default();
        config.rebase_default_paths(instance_dir);

        let credentials = instance_dir.join("credentials");
        assert_eq!(
            config.agents.workspace,
            instance_dir.join("workspace").display().to_string()
        );
        assert_eq!(
            config.api.jwt.private_key_path,
            credentials.join("private_key.pem").display().to_string()
        );
        assert_eq!(
            config.api.jwt.public_key_path,
            credentials.join("public_key.pem").display().to_string()
        );
        assert_eq!(
            config.api.users_file,
            instance_dir.join("users.json").display().to_string()
        );
        assert_eq!(
            config.tools.mcp_presets_path,
            instance_dir.join("mcp_presets.json").display().to_string()
        );
        assert_eq!(
            config.tools.gmail.client_secret_path,
            credentials.join("client_secret.json").display().to_string()
        );
        assert_eq!(
            config.tools.gmail.token_cache_path,
            credentials.join("token_cache.json").display().to_string()
        );
    }

    #[test]
    fn rebase_default_paths_with_records_whatever_location_of_returns() {
        let mut config = Config::default();
        config.rebase_default_paths_with(|parts| format!("/data/{}", parts.join("/")));

        assert_eq!(config.agents.workspace, "/data/workspace");
        assert_eq!(
            config.api.jwt.private_key_path,
            "/data/credentials/private_key.pem"
        );
        assert_eq!(config.api.users_file, "/data/users.json");
        assert_eq!(config.tools.mcp_presets_path, "/data/mcp_presets.json");
        assert_eq!(
            config.tools.gmail.token_cache_path,
            "/data/credentials/token_cache.json"
        );
    }

    #[test]
    fn named_slots_cover_every_provider_field() {
        let mut providers = ProvidersConfig::default();
        for (index, (_, slot)) in providers.named_slots_mut().into_iter().enumerate() {
            slot.api_key = format!("key-{index}");
        }
        let serialized = serde_json::to_value(&providers).unwrap();
        let object = serialized.as_object().unwrap();
        let mut names: Vec<&'static str> = providers
            .named_slots_mut()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();
        let mut serialized_names: Vec<&str> = object.keys().map(String::as_str).collect();
        serialized_names.sort_unstable();
        assert_eq!(
            names, serialized_names,
            "a provider field is missing from named_slots_mut"
        );
        for (name, value) in object {
            assert!(
                value["apiKey"].as_str().unwrap().starts_with("key-"),
                "{name} was not reached through named_slots_mut"
            );
        }
    }

    #[test]
    fn rebase_default_paths_keeps_paths_the_user_changed() {
        let mut config = Config::default();
        config.api.users_file = "/custom/users.json".to_string();
        config.tools.mcp_presets_path = "/custom/presets.json".to_string();
        config.rebase_default_paths(Path::new("/project/.rust-bot"));

        assert_eq!(config.api.users_file, "/custom/users.json");
        assert_eq!(config.tools.mcp_presets_path, "/custom/presets.json");
    }

    #[test]
    fn rebased_instances_do_not_share_any_default_path() {
        let mut first = Config::default();
        let mut second = Config::default();
        first.rebase_default_paths(Path::new("/a/.rust-bot"));
        second.rebase_default_paths(Path::new("/b/.rust-bot"));

        assert_ne!(first.api.users_file, second.api.users_file);
        assert_ne!(
            first.api.jwt.private_key_path,
            second.api.jwt.private_key_path
        );
        assert_ne!(first.tools.mcp_presets_path, second.tools.mcp_presets_path);
        assert_ne!(
            first.tools.gmail.token_cache_path,
            second.tools.gmail.token_cache_path
        );
    }
    // ── deferred tools ────────────────────────────────────────────────────────

    #[test]
    fn mcp_server_exposure_and_description_default_to_direct_and_empty() {
        let server: McpServerConfig = serde_json::from_str(r#"{"url": "https://x/mcp"}"#).unwrap();
        assert_eq!(server.exposure, ToolExposure::Direct);
        assert!(server.description.is_empty());
    }

    #[test]
    fn mcp_server_exposure_and_description_are_read_from_camel_case_json() {
        let server: McpServerConfig = serde_json::from_str(
            r#"{"url": "https://x/mcp", "exposure": "deferred", "description": "Strapi CMS"}"#,
        )
        .unwrap();
        assert_eq!(server.exposure, ToolExposure::Deferred);
        assert_eq!(server.description, "Strapi CMS");
    }

    #[test]
    fn deferred_tools_is_read_from_camel_case_json() {
        let tools: ToolsConfig = serde_json::from_str(r#"{"deferredTools": ["docx"]}"#).unwrap();
        assert_eq!(tools.deferred_tools, vec!["docx".to_string()]);
    }

    #[test]
    fn deferring_tool_search_is_rejected() {
        let mut cfg = Config::default();
        cfg.tools.deferred_tools = vec!["docx".to_string(), TOOL_SEARCH_TOOL_NAME.to_string()];
        assert!(cfg.validate().is_err());

        cfg.tools.deferred_tools = vec!["docx".to_string()];
        assert!(cfg.validate().is_ok());
    }

    // ── custom providers ──────────────────────────────────────────────────────

    #[test]
    fn custom_providers_round_trip_and_are_not_written_when_empty() {
        let json = r#"{"customProviders": {"my-relay": {"apiKey": "k", "apiBase": "https://g/v1", "providerBackEnd": "openai_responses"}}}"#;
        let cfg: ProvidersConfig = serde_json::from_str(json).unwrap();
        let relay = &cfg.custom_providers["my-relay"];
        assert_eq!(relay.api_key, "k");
        assert_eq!(
            relay.provider_back_end,
            Some(ProviderBackend::OpenAiResponses)
        );
        let written = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            written["customProviders"]["my-relay"]["apiBase"],
            "https://g/v1"
        );

        let empty = serde_json::to_value(ProvidersConfig::default()).unwrap();
        assert!(empty.get("customProviders").is_none());
    }

    fn config_with_mcp_servers(names: &[&str]) -> Config {
        let mut config = Config::default();
        for name in names {
            config
                .tools
                .mcp_servers
                .insert((*name).to_string(), McpServerConfig::default());
        }
        config
    }

    #[test]
    fn mcp_server_names_with_unsupported_characters_are_reported() {
        let warnings =
            mcp_server_name_warnings(&config_with_mcp_servers(&["ok-name", "My Server"]));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("'My Server'") && warnings[0].contains("mcp_My_Server_"));
    }

    #[test]
    fn mcp_server_names_that_collide_once_sanitised_are_reported() {
        let warnings = mcp_server_name_warnings(&config_with_mcp_servers(&["a b", "a_b"]));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("mcp_a_b_"));
    }

    #[test]
    fn valid_mcp_server_names_produce_no_warning() {
        assert!(mcp_server_name_warnings(&config_with_mcp_servers(&["cms", "a-b_c"])).is_empty());
    }

    #[test]
    fn custom_providers_accept_the_snake_case_alias() {
        let cfg: ProvidersConfig =
            serde_json::from_str(r#"{"custom_providers": {"x": {"apiKey": "k"}}}"#).unwrap();
        assert!(cfg.custom_providers.contains_key("x"));
    }

    #[test]
    fn get_by_name_resolves_groq_and_custom_names_with_built_ins_first() {
        let mut cfg = ProvidersConfig::default();
        cfg.groq.api_key = "groq-key".to_string();
        cfg.custom_providers
            .insert("relay".to_string(), ProviderConfig::default());
        assert_eq!(cfg.get_by_name("groq").unwrap().api_key, "groq-key");
        assert!(cfg.get_by_name("relay").is_some());
        assert!(cfg.get_by_name("nonesuch").is_none());

        cfg.get_by_name_mut("relay").unwrap().api_key = "new".to_string();
        assert_eq!(cfg.custom_providers["relay"].api_key, "new");
        cfg.get_by_name_mut("openai").unwrap().api_key = "oa".to_string();
        assert_eq!(cfg.openai.api_key, "oa");
        assert!(cfg.get_by_name_mut("nonesuch").is_none());
    }

    #[test]
    fn custom_provider_names_must_be_valid_and_not_reserved() {
        let config_with = |name: &str| {
            let mut config = Config::default();
            config
                .providers
                .custom_providers
                .insert(name.to_string(), ProviderConfig::default());
            config
        };
        assert!(validate_custom_provider_names(&config_with("my-relay")).is_ok());
        for reserved in [
            "auto",
            "default",
            "openai",
            "OpenAI",
            "azure-openai",
            "custom",
        ] {
            assert!(
                validate_custom_provider_names(&config_with(reserved)).is_err(),
                "{reserved} should be reserved"
            );
        }
        for invalid in ["", "a/b", "../x", "a\nb"] {
            assert!(
                validate_custom_provider_names(&config_with(invalid)).is_err(),
                "{invalid:?} should be invalid"
            );
        }
    }

    #[test]
    fn provider_form_schema_marks_the_key_secret_and_lists_the_backends() {
        let schema = serde_json::to_value(schemars::schema_for!(ProviderConfig)).unwrap();
        let properties = &schema["properties"];
        assert_eq!(properties["apiKey"]["x-secret"], true);
        assert_eq!(properties["apiBase"]["x-label"], "Base URL");
        assert_eq!(properties["extraHeaders"]["x-label"], "Extra headers");
        assert_eq!(
            properties["providerBackEnd"]["x-choices"],
            serde_json::json!(PROVIDER_BACKEND_CHOICES)
        );
        let named: Vec<&str> = ProviderBackend::ALL
            .iter()
            .map(|b| b.config_name())
            .collect();
        assert_eq!(&PROVIDER_BACKEND_CHOICES[1..], named.as_slice());
    }
}
