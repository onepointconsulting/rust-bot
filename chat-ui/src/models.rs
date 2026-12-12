use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// A file attached to an outgoing (or previously sent) message.
///
/// `url` is a gateway `/v1/media/...` path, an `http(s)://` reference, or a
/// `data:image/...;base64,...` URL produced client-side from a
/// picked/dropped/pasted file. `label` is the display filename when known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub url: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// A single tool invocation's lifecycle, as surfaced by the gateway's live
/// progress stream.
///
/// Mirrors the backend's `ToolEvent` shape (`src/bus/outbound_events.rs`) so
/// `websockets-chat` can deserialize gateway events directly into this type;
/// `chat-ui` has no dependency on the backend crate itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolEvent {
    pub name: String,
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatEntry {
    pub id: u64,
    pub role: Role,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<ImageAttachment>,
    /// True while an assistant reply is still streaming in (websockets-chat
    /// only; web-chat never sets this).
    #[serde(default)]
    pub streaming: bool,
    /// Live tool-activity chips for this entry (websockets-chat only).
    #[serde(default)]
    pub tool_events: Option<Vec<ToolEvent>>,
    /// Streamed reasoning/thinking text for this entry (websockets-chat only).
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Stable identity of the user who sent this row (JWT `sub`, currently
    /// the account email). `None` for assistant rows, guests, and history
    /// that predates identity stamping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// RFC3339 timestamp of when this row was sent or produced. `None` for
    /// history that predates stamping, and for host-side test fixtures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

/// Text of the most recent user message with non-blank content, for the
/// composer's Up-arrow recall. `None` in a chat with no user messages.
///
/// Image-only user rows (blank `content`) are skipped, so the recall lands on
/// the last message the user actually typed.
pub fn last_user_message_text(entries: &[ChatEntry]) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|entry| entry.role == Role::User && !entry.content.trim().is_empty())
        .map(|entry| entry.content.clone())
}

/// Session lifetime token/cost totals, as surfaced by the gateway on
/// `attached` and `session_updated`.
///
/// Mirrors the backend's `LLMUsage` shape (`src/providers/base.rs`) field for
/// field — `chat-ui` has no dependency on the backend crate itself, so this
/// is a plain re-declaration rather than a shared type. `None` means the
/// provider/session never reported that field, distinct from a real zero.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionTokenUsage {
    #[serde(default)]
    pub input_tokens: Option<u32>,
    #[serde(default)]
    pub output_tokens: Option<u32>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning_tokens: Option<u32>,
    #[serde(default)]
    pub input_cost: Option<f64>,
    #[serde(default)]
    pub output_cost: Option<f64>,
}

impl SessionTokenUsage {
    /// Incoming tokens billed as prompt: uncached input plus cache write/read.
    /// `None` when `input_tokens` itself was never reported.
    pub fn prompt_tokens(&self) -> Option<u32> {
        Some(
            self.input_tokens?
                .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
                .saturating_add(self.cache_read_input_tokens.unwrap_or(0)),
        )
    }

    /// Prompt plus output. Reasoning is not added; it is already inside output.
    pub fn total_tokens(&self) -> Option<u32> {
        Some(self.prompt_tokens()?.saturating_add(self.output_tokens?))
    }

    pub fn total_cost(&self) -> Option<f64> {
        match (self.input_cost, self.output_cost) {
            (None, None) => None,
            (input, output) => Some(input.unwrap_or(0.0) + output.unwrap_or(0.0)),
        }
    }

    /// Whether there is anything at all to show — an all-`None` blob (e.g. a
    /// brand new chat) should hide the chip entirely rather than render "0".
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One discovered skill, as surfaced by the gateway's `skills` event.
///
/// Mirrors the backend's `SkillSummary` (`src/agent/skills.rs`) — `chat-ui`
/// has no dependency on the backend crate itself, so this is a plain
/// re-declaration rather than a shared type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// Whether a listed tool can be called now. Mirrors the backend's `ToolListExposure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExposure {
    /// Declared to the model on every request. Also what an older gateway that sends
    /// no exposure means.
    #[default]
    Direct,
    /// Not loaded yet; the model can load it with `tool_search`.
    Deferred,
    /// Loaded by `tool_search` in this chat.
    Loaded,
}

impl ToolExposure {
    /// Whether the model can call a tool with this exposure right now.
    pub fn is_callable(self) -> bool {
        self != Self::Deferred
    }
}

/// One tool the agent can call, as surfaced by the gateway's `tools` event.
///
/// Mirrors the backend's `ToolSummary` (`src/agent/tools/registry.rs`) — a
/// plain re-declaration for the same reason as [`SkillSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSummary {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub exposure: ToolExposure,
}

/// Split `tools` into the ones the model can call now and the ones `tool_search` can
/// load, keeping the order of each.
pub fn split_tools_by_availability(tools: &[ToolSummary]) -> (Vec<ToolSummary>, Vec<ToolSummary>) {
    tools
        .iter()
        .cloned()
        .partition(|tool| tool.exposure.is_callable())
}

/// One built-in tool in the Settings dialog, as surfaced by the gateway's `tool_settings`
/// event.
///
/// Mirrors the backend's `ToolSettingRow` (`src/channels/websocket/config_toggles.rs`) — a
/// plain re-declaration for the same reason as [`SkillSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSettingSummary {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Whether `config.json` leaves the tool on (what the switch shows).
    #[serde(default)]
    pub enabled: bool,
    /// Whether the running process has the tool on. Differs from `enabled` while a
    /// change waits for a restart.
    #[serde(default)]
    pub active: bool,
    /// `false` for tools the gateway needs, whose switch is locked.
    #[serde(default = "default_toggleable")]
    pub toggleable: bool,
    /// The settings form, when the row stands for a whole tool section (e.g. `gmail`).
    #[serde(default)]
    pub config: Option<ToolConfigSummary>,
    /// Why the enabled tool section cannot run right now (e.g. Gmail without
    /// credentials). `None` when it can, or on older gateways.
    #[serde(default)]
    pub unavailable_reason: Option<String>,
}

/// What kind of input a tool setting needs. Mirrors the backend's `FieldKind`
/// (`src/agent/tools/tool_settings_api.rs`): internally tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolFieldKind {
    Bool,
    Integer {
        #[serde(default)]
        min: Option<i64>,
        #[serde(default)]
        max: Option<i64>,
    },
    /// A decimal number (e.g. a temperature). The bounds stay JSON numbers so the kind
    /// keeps deriving `Eq`.
    Number {
        #[serde(default)]
        min: Option<serde_json::Number>,
        #[serde(default)]
        max: Option<serde_json::Number>,
    },
    Text,
    Choice {
        choices: Vec<String>,
    },
    StringList,
    /// A map of names to text values (environment variables, HTTP headers), sent and
    /// received as a JSON object.
    StringMap,
}

/// One editable setting of a tool. Mirrors the backend's `ToolFieldSummary`; the kind is
/// flattened into the same object. Secret fields never carry a `value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFieldSummary {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub help: String,
    #[serde(flatten)]
    pub kind: ToolFieldKind,
    #[serde(default)]
    pub secret: bool,
    /// Environment variable that satisfies the field, empty when there is none.
    #[serde(default)]
    pub env_var: String,
    /// Whether the field already has a usable value (stored, or via its env var).
    #[serde(default)]
    pub configured: bool,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    /// Heading the form shows the field under; empty for forms without groups.
    #[serde(default)]
    pub group: String,
}

/// The settings form of one tool section. Mirrors the backend's `ToolSettingsSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolConfigSummary {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub tool_names: Vec<String>,
    #[serde(default)]
    pub fields: Vec<ToolFieldSummary>,
}

fn default_toggleable() -> bool {
    true
}

/// One configured MCP server in the Settings dialog, as surfaced by the gateway's
/// `mcp_servers` event.
///
/// Mirrors the backend's `McpServerSettingRow` (`src/channels/websocket/config_toggles.rs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerSettingSummary {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Whether `config.json` leaves the server on (what the switch shows).
    #[serde(default)]
    pub enabled: bool,
    /// Whether the running process was started with the server on.
    #[serde(default)]
    pub active: bool,
    /// Whether `config.json` loads the server's tools on demand (`exposure: deferred`).
    #[serde(default)]
    pub deferred: bool,
    /// The server's settings form (command, URL, environment, ...). Only sent to
    /// connections that may change the configuration.
    #[serde(default)]
    pub config: Option<ToolConfigSummary>,
}

/// One row of the Settings dialog's Models page, as surfaced by the gateway's
/// `model_presets` event.
///
/// Mirrors the backend's `ModelPresetRow` (`src/channels/websocket/model_preset_form.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPresetSummary {
    /// The preset's key in `modelPresets`, or `default` for the built-in row.
    pub name: String,
    /// The display label, when the preset has one.
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider: String,
    /// Whether this is the gateway's default (`agents.modelPreset`).
    #[serde(default)]
    pub active: bool,
    /// Whether this is the built-in `default` row (the flat agent settings): it can be
    /// activated but not edited or deleted.
    #[serde(default)]
    pub built_in: bool,
    /// Whether Delete is allowed (not the active preset, not Dream's preset).
    #[serde(default)]
    pub deletable: bool,
    /// Why Delete is not allowed, empty when it is.
    #[serde(default)]
    pub delete_blocked_reason: String,
    /// Whether the preset's provider has no API key configured.
    #[serde(default)]
    pub missing_api_key: bool,
    /// The settings form. Only sent to connections that may change the configuration.
    #[serde(default)]
    pub form: Option<ToolConfigSummary>,
}

/// Name of the Ollama provider in the gateway's provider lists.
pub const OLLAMA_PROVIDER: &str = "ollama";

/// Shown wherever an Ollama provider or preset is listed: Ollama's OpenAI-compatible
/// endpoint cannot set the context size, so it must be raised on the Ollama side.
pub const OLLAMA_CONTEXT_HINT: &str = "Ollama defaults to a 4096-token context. Set OLLAMA_CONTEXT_LENGTH or a Modelfile num_ctx, and match Context window tokens to it.";

/// Serde default of `requires_api_key`: providers need a key unless the gateway says not.
fn default_requires_api_key() -> bool {
    true
}

/// One row of the Settings dialog's Providers page, as surfaced by the gateway's
/// `providers` event. Never carries an API key: only whether one is stored.
///
/// Mirrors the backend's `ProviderRow` (`src/channels/websocket/provider_form.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSummary {
    /// The slot name (`anthropic`) or the key in `customProviders`.
    pub name: String,
    /// `dedicated` (a built-in slot) or `custom` (a named endpoint).
    #[serde(default)]
    pub kind: String,
    /// The name shown for the row.
    #[serde(default)]
    pub label: String,
    /// The configured Base URL, when one is set.
    #[serde(default)]
    pub api_base: Option<String>,
    /// The Base URL used when none is set.
    #[serde(default)]
    pub default_api_base: Option<String>,
    /// The configured API protocol (`openai_responses`, ...); none means automatic.
    #[serde(default)]
    pub backend: Option<String>,
    /// The API protocol used when none is configured.
    #[serde(default)]
    pub backend_default: String,
    /// Whether the provider needs an API key at all (`false` for local providers such
    /// as Ollama). Defaults to `true` for gateways that do not send it.
    #[serde(default = "default_requires_api_key")]
    pub requires_api_key: bool,
    /// Whether an API key is stored.
    #[serde(default)]
    pub api_key_configured: bool,
    /// The environment variable that supplies the key when none is stored.
    #[serde(default)]
    pub env_var: Option<String>,
    /// Whether that variable is set.
    #[serde(default)]
    pub env_var_set: bool,
    /// What uses the provider (`agents.provider`, model presets).
    #[serde(default)]
    pub used_by: Vec<String>,
    /// Whether Delete is allowed (nothing uses the provider).
    #[serde(default)]
    pub deletable: bool,
    /// Why Delete is not allowed, empty when it is.
    #[serde(default)]
    pub delete_blocked_reason: String,
    /// The settings form. Only sent to connections that may change the configuration.
    #[serde(default)]
    pub form: Option<ToolConfigSummary>,
}

/// One provider of the add panel's "Dedicated model provider" drop-down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DedicatedProviderChoice {
    pub name: String,
    #[serde(default)]
    pub label: String,
    /// The environment variable that supplies its key.
    #[serde(default)]
    pub env_var: String,
    #[serde(default)]
    pub env_var_set: bool,
    #[serde(default)]
    pub default_api_base: Option<String>,
    /// Whether the provider needs an API key (`false` for local providers such as Ollama).
    #[serde(default = "default_requires_api_key")]
    pub requires_api_key: bool,
    /// Whether it already has a row (it cannot be added twice).
    #[serde(default)]
    pub configured: bool,
}

/// One entry of the API protocol drop-down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendChoice {
    /// The `providerBackEnd` value; empty means automatic.
    pub value: String,
    pub label: String,
}

/// One section of the Settings → Channels page: a channel type and, when set up, its
/// channel. Mirrors the backend's `ChannelRow` (`channel_form.rs`); never carries a
/// password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSummary {
    /// The type's key (`email`), also its entry under `channels` in `config.json`.
    pub channel_type: String,
    /// The section heading (`Email`).
    #[serde(default)]
    pub title: String,
    /// Whether a channel of this type is set up.
    #[serde(default)]
    pub configured: bool,
    /// Whether the channel is switched on.
    #[serde(default)]
    pub enabled: bool,
    /// One line about the channel, e.g. `bot@example.com · imap.example.com`.
    #[serde(default)]
    pub summary: String,
    /// Warnings, e.g. that the channel will not start.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The edit form of a set-up channel. Only sent to connections that may change the
    /// configuration.
    #[serde(default)]
    pub form: Option<ToolConfigSummary>,
    /// The blank form of a type that is not set up yet. Only sent to connections that
    /// may change the configuration.
    #[serde(default)]
    pub new_form: Option<ToolConfigSummary>,
}

/// What a channel write changed, as named by the gateway's `channels` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelChange {
    /// `added`, `updated` or `deleted`.
    pub action: String,
    #[serde(rename = "channelType")]
    pub channel_type: String,
}

/// What a provider write changed, as named by the gateway's `providers` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChange {
    /// `added`, `updated`, `deleted` or `key_forgotten`.
    pub action: String,
    pub name: String,
}

/// One model a provider offers, as listed by the gateway's `provider_models` event.
///
/// Mirrors the backend's `ProviderModelInfo` (`src/providers/model_catalog.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelSummary {
    /// The id to put in a preset's `model` field.
    pub id: String,
    /// Human-readable name, when the provider reports one.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Context window in tokens, when the provider reports one.
    #[serde(default)]
    pub context_length: Option<u64>,
    /// `chat`, `embedding`, `image`, ... when the provider says.
    #[serde(default)]
    pub model_type: Option<String>,
}

/// What a model preset write changed, as named by the gateway's `model_presets` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPresetChange {
    /// `added`, `updated`, `deleted` or `activated`.
    pub action: String,
    pub name: String,
}

/// Setup state of one field a preset needs, as surfaced by the gateway's `mcp_presets`
/// event. Never carries the field's value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpPresetFieldSummary {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub secret: bool,
    /// Whether the field already has a usable value.
    #[serde(default)]
    pub configured: bool,
}

/// One MCP server preset and whether it is enabled, as surfaced by the gateway's
/// `mcp_presets` event.
///
/// Mirrors the backend's `McpPresetSummary` (`src/agent/tools/mcp/mcp_presets_api.rs`) — a
/// plain re-declaration for the same reason as [`SkillSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpPresetSummary {
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub enabled: bool,
    /// `not_installed` / `coming_soon` / `missing_credentials` / `missing_dependency` /
    /// `configured`.
    #[serde(default)]
    pub status: String,
    #[serde(default = "default_install_supported")]
    pub install_supported: bool,
    #[serde(default)]
    pub requires: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub fields: Vec<McpPresetFieldSummary>,
}

fn default_install_supported() -> bool {
    true
}

/// A configured MCP server that is not a catalog preset, as surfaced by the gateway's
/// `mcp_presets` event. Only its name and transport kind are known to the browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCustomServerSummary {
    pub name: String,
    #[serde(default)]
    pub transport: String,
}

/// One durable ACP child agent, as surfaced by the gateway's `subagents` event.
///
/// Mirrors the backend's `AcpAgentSummary` (`src/agent/acp/listing.rs`) — a plain
/// re-declaration for the same reason as [`SkillSummary`]. The `*_ago` fields are
/// relative text ("2d ago") computed by the gateway when it answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcpAgentSummary {
    pub name: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub depth: u32,
    #[serde(default)]
    pub cwd: Option<String>,
    /// `running_here` / `idle` / `never_run` / `unknown`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub state_label: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub created_ago: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub last_used: Option<String>,
    #[serde(default)]
    pub last_used_ago: Option<String>,
}

/// One spawn task of the gateway process, as surfaced by the `subagents` event.
///
/// Mirrors the backend's `SpawnTaskSummary` (`src/agent/subagent.rs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpawnTaskSummary {
    pub task_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub task_summary: String,
    /// `running` / `completed` / `partial` / `failed` / `cancelled`.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub spawned_at: String,
    #[serde(default)]
    pub spawned_ago: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub finished_ago: Option<String>,
}

/// Current UTC time as RFC3339 (`Date.toISOString()`). Used to stamp live
/// [`ChatEntry`]s in the browser; not called from host `#[test]`s, where
/// `js_sys::Date` has no runtime.
pub fn now_rfc3339() -> String {
    js_sys::Date::new_0().to_iso_string().into()
}

/// Format an RFC3339 timestamp for the message action row, in the browser's
/// local timezone: `5th Sep 2026, 5:16 PM`. `None` when the string isn't a
/// parseable RFC3339 timestamp.
pub fn format_message_time(rfc3339: &str) -> Option<String> {
    let dt = chrono::DateTime::parse_from_rfc3339(rfc3339).ok()?;
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(
        dt.timestamp_millis() as f64
    ));
    Some(format_message_time_parts(
        date.get_full_year() as i32,
        date.get_month() + 1,
        date.get_date(),
        date.get_hours(),
        date.get_minutes(),
    ))
}

const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn day_ordinal_suffix(day: u32) -> &'static str {
    match day {
        11 | 12 | 13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    }
}

/// `5th Sep 2026, 5:16 PM` from local civil-time parts. `month` is 1–12;
/// `hour` is 0–23. Out-of-range month falls back to `Jan`.
pub fn format_message_time_parts(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
) -> String {
    let month_name = MONTH_ABBREVS
        .get(month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("Jan");
    let suffix = day_ordinal_suffix(day);
    let (hour12, meridiem) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    format!("{day}{suffix} {month_name} {year}, {hour12}:{minute:02} {meridiem}")
}

/// Compact token-count formatting for the composer chip: `412`, `1.2K`,
/// `38.6M`. Matches common chat-UI conventions — one decimal place above
/// 1,000, no decimal below.
pub fn format_compact_tokens(n: u32) -> String {
    let n = n as f64;
    if n < 1_000.0 {
        format!("{}", n as u64)
    } else if n < 1_000_000.0 {
        format!("{:.1}K", n / 1_000.0)
    } else {
        format!("{:.1}M", n / 1_000_000.0)
    }
}

/// A message assembled by the composer, ready to be sent.
#[derive(Debug, Clone, Default)]
pub struct OutgoingMessage {
    pub text: String,
    pub attachments: Vec<ImageAttachment>,
}

/// One entry in the sessions sidebar (see `session_groups` and
/// `components::SessionsSidebar`).
///
/// Deliberately a thin, channel-agnostic shape: `id` is whatever key the
/// owning frontend uses to identify a session (a WebSocket `chat_id` for
/// `websockets-chat`, a raw session key for `web-chat`'s `GET /v1/sessions`).
/// `created_at`/`updated_at` are RFC3339 strings exactly as the backend
/// produces them (`chrono::DateTime::to_rfc3339`) — kept as strings rather
/// than parsed here so this crate has no opinion on parse failure; grouping
/// (`session_groups::group_sessions`) does its own tolerant parsing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListItem {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    /// Whether this session has a persisted idle-compact summary. The
    /// sidebar kebab uses this to hide "Summary" until one exists.
    #[serde(default)]
    pub has_summary: bool,
    /// Whether the user pinned this session. Pinned sessions are listed in
    /// their own "Pinned" group on top, with a pin icon on the row.
    #[serde(default)]
    pub pinned: bool,
}

/// The state in which a Bot accepts chats (see [`BotChoice::state`]).
pub const BOT_STATE_RUNNING: &str = "running";

/// One Bot behind a Bot supervisor (`rust-bot bots serve`), as its roster
/// (`GET /supervisor/v1/bots`) lists it. Shown on the roster page and in the
/// sessions sidebar's Bot switcher.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotChoice {
    /// URL name: the Bot's page is `/bots/<name>/`.
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// `starting`, `running`, `restarting`, `failed` or `stopped`.
    pub state: String,
}

impl BotChoice {
    /// Whether the Bot accepts chats right now.
    pub fn is_running(&self) -> bool {
        self.state == BOT_STATE_RUNNING
    }

    /// The title, or the name when the title is empty.
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.name
        } else {
            &self.title
        }
    }
}

/// Content for the sessions-sidebar Summary dialog.
///
/// `text` / `last_active` are `None` while the gateway reply is in flight.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionSummaryPopup {
    pub chat_id: String,
    pub text: Option<String>,
    pub last_active: Option<String>,
}

/// One child directory in the workspace-scope folder picker.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceDirectoryEntry {
    pub name: String,
    pub path: String,
}

/// Content for the sessions-sidebar Workspace dialog.
///
/// `path` is `None` while the first `directories` reply is in flight.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceDialogState {
    pub chat_id: String,
    pub path: Option<String>,
    pub parent: Option<String>,
    pub entries: Vec<WorkspaceDirectoryEntry>,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, exposure: ToolExposure) -> ToolSummary {
        ToolSummary {
            name: name.to_string(),
            description: String::new(),
            exposure,
        }
    }

    fn chat_entry(id: u64, role: Role, content: &str) -> ChatEntry {
        ChatEntry {
            id,
            role,
            content: content.to_string(),
            attachments: Vec::new(),
            streaming: false,
            tool_events: None,
            reasoning: None,
            user_id: None,
            timestamp: None,
        }
    }

    #[test]
    fn last_user_message_text_is_none_for_empty_chat() {
        assert_eq!(last_user_message_text(&[]), None);
    }

    #[test]
    fn last_user_message_text_is_none_without_user_rows() {
        let entries = vec![chat_entry(1, Role::Assistant, "Hi, how can I help?")];
        assert_eq!(last_user_message_text(&entries), None);
    }

    #[test]
    fn last_user_message_text_returns_most_recent_user_row() {
        let entries = vec![
            chat_entry(1, Role::User, "first question"),
            chat_entry(2, Role::Assistant, "first answer"),
            chat_entry(3, Role::User, "second question\nwith two lines"),
            chat_entry(4, Role::Assistant, "second answer"),
        ];
        assert_eq!(
            last_user_message_text(&entries),
            Some("second question\nwith two lines".to_string())
        );
    }

    #[test]
    fn last_user_message_text_skips_trailing_image_only_row() {
        let entries = vec![
            chat_entry(1, Role::User, "describe this"),
            chat_entry(2, Role::Assistant, "sure"),
            chat_entry(3, Role::User, "   "),
        ];
        assert_eq!(
            last_user_message_text(&entries),
            Some("describe this".to_string())
        );
    }

    #[test]
    fn tool_summary_without_exposure_is_direct() {
        let summary: ToolSummary =
            serde_json::from_str(r#"{"name": "shell", "description": "Run"}"#).unwrap();
        assert_eq!(summary.exposure, ToolExposure::Direct);
    }

    #[test]
    fn tool_summary_reads_deferred_and_loaded_exposure() {
        let deferred: ToolSummary =
            serde_json::from_str(r#"{"name": "a", "exposure": "deferred"}"#).unwrap();
        let loaded: ToolSummary =
            serde_json::from_str(r#"{"name": "b", "exposure": "loaded"}"#).unwrap();
        assert_eq!(deferred.exposure, ToolExposure::Deferred);
        assert_eq!(loaded.exposure, ToolExposure::Loaded);
    }

    #[test]
    fn split_tools_by_availability_keeps_order_within_each_group() {
        let tools = vec![
            tool("a_deferred", ToolExposure::Deferred),
            tool("b_direct", ToolExposure::Direct),
            tool("c_loaded", ToolExposure::Loaded),
            tool("d_deferred", ToolExposure::Deferred),
        ];

        let (callable, on_demand) = split_tools_by_availability(&tools);

        let names = |list: &[ToolSummary]| list.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&callable), vec!["b_direct", "c_loaded"]);
        assert_eq!(names(&on_demand), vec!["a_deferred", "d_deferred"]);
    }

    #[test]
    fn format_message_time_parts_matches_requested_display() {
        assert_eq!(
            format_message_time_parts(2026, 9, 5, 17, 16),
            "5th Sep 2026, 5:16 PM"
        );
    }

    #[test]
    fn format_message_time_parts_ordinals_and_clock() {
        assert_eq!(
            format_message_time_parts(2026, 1, 1, 0, 5),
            "1st Jan 2026, 12:05 AM"
        );
        assert_eq!(
            format_message_time_parts(2026, 2, 2, 12, 0),
            "2nd Feb 2026, 12:00 PM"
        );
        assert_eq!(
            format_message_time_parts(2026, 3, 3, 11, 59),
            "3rd Mar 2026, 11:59 AM"
        );
        assert_eq!(
            format_message_time_parts(2026, 11, 11, 13, 1),
            "11th Nov 2026, 1:01 PM"
        );
        assert_eq!(
            format_message_time_parts(2026, 12, 21, 23, 9),
            "21st Dec 2026, 11:09 PM"
        );
        assert_eq!(
            format_message_time_parts(2026, 8, 22, 8, 0),
            "22nd Aug 2026, 8:00 AM"
        );
        assert_eq!(
            format_message_time_parts(2026, 7, 23, 16, 30),
            "23rd Jul 2026, 4:30 PM"
        );
    }

    #[test]
    fn format_compact_tokens_below_thousand_has_no_suffix() {
        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(412), "412");
        assert_eq!(format_compact_tokens(999), "999");
    }

    #[test]
    fn format_compact_tokens_thousands_get_one_decimal_and_k_suffix() {
        assert_eq!(format_compact_tokens(1_000), "1.0K");
        assert_eq!(format_compact_tokens(1_234), "1.2K");
        assert_eq!(format_compact_tokens(999_999), "1000.0K");
    }

    #[test]
    fn format_compact_tokens_millions_get_one_decimal_and_m_suffix() {
        assert_eq!(format_compact_tokens(1_000_000), "1.0M");
        assert_eq!(format_compact_tokens(38_600_000), "38.6M");
    }

    #[test]
    fn session_token_usage_is_empty_only_when_every_field_is_none() {
        assert!(SessionTokenUsage::default().is_empty());
        assert!(!SessionTokenUsage {
            input_tokens: Some(0),
            ..SessionTokenUsage::default()
        }
        .is_empty());
    }

    #[test]
    fn session_token_usage_prompt_tokens_folds_in_cache_fields() {
        let usage = SessionTokenUsage {
            input_tokens: Some(10),
            cache_creation_input_tokens: Some(5),
            cache_read_input_tokens: Some(2),
            ..SessionTokenUsage::default()
        };
        assert_eq!(usage.prompt_tokens(), Some(17));
        assert_eq!(SessionTokenUsage::default().prompt_tokens(), None);
    }

    #[test]
    fn session_token_usage_total_tokens_is_prompt_plus_output() {
        let usage = SessionTokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(4),
            ..SessionTokenUsage::default()
        };
        assert_eq!(usage.total_tokens(), Some(14));
        assert_eq!(
            SessionTokenUsage {
                input_tokens: Some(10),
                ..SessionTokenUsage::default()
            }
            .total_tokens(),
            None,
            "missing output_tokens must propagate as unknown, not zero"
        );
    }

    #[test]
    fn session_token_usage_total_cost_sums_available_fields() {
        assert_eq!(SessionTokenUsage::default().total_cost(), None);
        let usage = SessionTokenUsage {
            input_cost: Some(0.01),
            ..SessionTokenUsage::default()
        };
        assert_eq!(usage.total_cost(), Some(0.01));
        let usage = SessionTokenUsage {
            input_cost: Some(0.01),
            output_cost: Some(0.02),
            ..SessionTokenUsage::default()
        };
        assert_eq!(usage.total_cost(), Some(0.03));
    }

    #[test]
    fn bot_choices_read_the_supervisor_roster() {
        let roster = r#"[{"name":"alpha","title":"","description":"d","enabled":true,"state":"running"},
                         {"name":"beta","title":"Beta","enabled":false,"state":"stopped"}]"#;
        let bots: Vec<BotChoice> = serde_json::from_str(roster).unwrap();
        assert_eq!(bots[0].display_title(), "alpha");
        assert!(bots[0].is_running());
        assert_eq!(bots[1].display_title(), "Beta");
        assert_eq!(bots[1].description, "");
        assert!(!bots[1].is_running());
    }
}
