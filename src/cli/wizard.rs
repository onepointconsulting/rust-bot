use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anstyle::Style;
use inquire::validator::Validation;
use inquire::{Confirm, CustomType, Password, Select, Text};

use crate::agent::tools::gmail_oauth::{
    GmailCredentialState, gmail_credential_state, install_client_secret,
};
use crate::api::user_registry::{JsonUserRegistry, User, UserRegistry, hash_password};
use crate::channels::websocket::CHANNEL_NAME as CHANNEL_WEBSOCKET;
use crate::channels::websocket::types::WebSocketConfig;
use crate::cli::commands::run_generate_keypair_with_config;
use crate::cli::gmail_auth::{
    install_built_in_client_secret, remove_token_cache, sign_in_and_verify,
};
use crate::cli::instance_layout::InstanceLayout;
use crate::cli::onboard::create_env_file;
use crate::cli::wizard_memory::{
    configure_consolidator, configure_dream, configure_skills, prompt_context_window_tokens,
};
use crate::config::schema::ProvidersConfig;
use crate::providers::anthropic_provider::AnthropicProvider;
use crate::providers::openai_compat_provider::OpenAICompatProvider;
use crate::providers::registry::{
    MISTRAL_API_BASE, PROVIDER_ANTHROPIC, PROVIDER_CUSTOM, PROVIDER_EDENAI, PROVIDER_MISTRAL,
    PROVIDER_NANOGPT, PROVIDER_OLLAMA, PROVIDER_OLLAMA_API_BASE, PROVIDER_OPENAI,
    PROVIDER_OPENROUTER, PROVIDER_REQUESTY, PROVIDER_TOGETHER, PROVIDER_XIAOMI_SUBSCRIPTION,
    PROVIDER_ZAI_SUBSCRIPTION, TOGETHER_API_BASE,
};
use crate::security::{DEFAULT_EXPIRES_IN_MONTHS, UserRole, generate_jwt_token};
use crate::{
    cli::{
        CliError, command_specifications::OnboardArgs, commands::resolve_onboard_targets_from_env,
        eprint_error,
    },
    config::{
        channels::EmailConfig,
        loader::{get_config_path, load_config, save_config, set_config_path},
        schema::{
            AgentsConfig, ChannelsConfig, Config, GmailToolConfig, McpServerConfig,
            McpTransportType, ModelPresetConfig, OcrProvider, ProviderBackend, ProviderConfig,
            ProviderRetryMode, REASONING_EFFORT_CHOICES, REASONING_EFFORT_NONE,
            RESERVED_MODEL_PRESET_NAME, ToolsConfig, WebSearchProvider,
        },
    },
    providers::registry::providers,
    utils::{
        helpers::{ensure_dir, expand_tilde_path, sync_workspace_templates},
        path::display_path,
    },
};

const LLM_PROVIDER: &str = "LLM Provider";
const CHAT_CHANNELS: &str = "Chat Channels";
const AGENT_SETTINGS: &str = "Agent Settings";
const DREAM: &str = "Dream";
const SKILLS: &str = "Skills";
const CONSOLIDATOR: &str = "Consolidator";
const MODEL_PRESETS: &str = "Model Presets";
const API: &str = "API";
const GATEWAY: &str = "Gateway";
const TOOLS: &str = "Tools";
const SUBAGENT: &str = "Subagent";
const VIEW_CONFIGURATION_SUMMARY: &str = "View Configuration Summary";
const SAVE_AND_EXIT: &str = "Save and Exit";
const EXIT_WITHOUT_SAVING: &str = "Exit Without Saving";

const WIZARD_OPTIONS: [&str; 14] = [
    LLM_PROVIDER,
    CHAT_CHANNELS,
    AGENT_SETTINGS,
    DREAM,
    SKILLS,
    CONSOLIDATOR,
    MODEL_PRESETS,
    API,
    GATEWAY,
    TOOLS,
    SUBAGENT,
    VIEW_CONFIGURATION_SUMMARY,
    SAVE_AND_EXIT,
    EXIT_WITHOUT_SAVING,
];

const CREATE_MODEL_PRESET: &str = "Create model preset";
const SET_DEFAULT_MODEL_PRESET: &str = "Set default model preset";
const MODEL_PRESETS_MENU: [&str; 2] = [CREATE_MODEL_PRESET, SET_DEFAULT_MODEL_PRESET];

const CHANNEL_EMAIL: &str = "email";
const CHANNEL_OPTIONS_CHOICE: &str = "Channel Options";
const CHANNELS: &str = "Channels";
const CHANNELS_MENU: [&str; 2] = [CHANNEL_OPTIONS_CHOICE, CHANNELS];
const AVAILABLE_CHANNELS: [&str; 2] = [CHANNEL_EMAIL, CHANNEL_WEBSOCKET];
const TRANSCRIPTION_PROVIDERS_NONE: &str = "none";
const TRANSCRIPTION_PROVIDERS: [&str; 3] = [TRANSCRIPTION_PROVIDERS_NONE, "groq", "openai"];

const TOOL_GMAIL: &str = "gmail";
const TOOL_WEB: &str = "web";
const TOOL_EXEC: &str = "exec";
const TOOL_OCR: &str = "ocr";
const TOOL_DOCX: &str = "docx";
const TOOL_MCP: &str = "mcp";
const TOOL_IMAGE_GENERATION: &str = "image_generation";
const AVAILABLE_TOOLS: [&str; 7] = [
    TOOL_GMAIL,
    TOOL_WEB,
    TOOL_EXEC,
    TOOL_OCR,
    TOOL_DOCX,
    TOOL_MCP,
    TOOL_IMAGE_GENERATION,
];

const WEB_SEARCH_PROVIDERS: [&str; 4] = ["exa_free", "duckduckgo", "brave", "exa"];
const EXEC_SANDBOX_OPTIONS: [&str; 2] = ["none", "bwrap"];
const OCR_PROVIDERS: [&str; 1] = ["anthropic"];
const MCP_TRANSPORT_OPTIONS: [&str; 4] = ["auto", "stdio", "sse", "streamableHttp"];

pub fn wizard(args: OnboardArgs) -> Result<(), CliError> {
    let targets = resolve_onboard_targets_from_env(&args)?;
    let config_path = resolve_onboard_config_path(targets.config_path);
    let mut config = load_config(Some(config_path.clone()));
    if !config_path.exists()
        && let Some(instance_dir) = config_path.parent()
    {
        // A brand-new instance keeps its credentials, users and presets next to its config.
        config.rebase_default_paths(instance_dir);
    }
    let mut config = apply_workspace_override(config, targets.workspace);
    loop {
        let answer = Select::new(
            "What would you like to configure?",
            WIZARD_OPTIONS.to_vec().clone(),
        )
        .prompt()?;
        match answer {
            LLM_PROVIDER => {
                choose_providers(&mut config, true)?;
            }
            CHAT_CHANNELS => {
                configure_channels_menu(
                    &mut config,
                    &InstanceLayout::for_config_file(&config_path),
                )?;
            }
            AGENT_SETTINGS => {
                configure_agent_settings(&mut config)?;
            }
            DREAM => {
                configure_dream(&mut config)?;
            }
            SKILLS => {
                configure_skills(&mut config.tools.skills)?;
            }
            CONSOLIDATOR => {
                configure_consolidator(&mut config.agents)?;
            }
            MODEL_PRESETS => {
                configure_model_presets_menu(&mut config)?;
            }
            API => {
                configure_api(&mut config)?;
            }
            GATEWAY => {
                configure_gateway(&mut config)?;
            }
            TOOLS => {
                configure_tools_main_menu(&mut config)?;
            }
            SUBAGENT => {
                configure_subagent(&mut config)?;
            }
            VIEW_CONFIGURATION_SUMMARY => {
                view_configuration_summary(&config)?;
            }
            SAVE_AND_EXIT => {
                save_config(&config, Some(config_path))?;
                let workspace_path = config.workspace_path();
                ensure_dir(&workspace_path);
                sync_workspace_templates(&workspace_path, false);
                create_env_file();
                break;
            }
            EXIT_WITHOUT_SAVING => {
                break;
            }
            _ => {
                eprint_error("Invalid option");
                return Err(CliError::Inquire(
                    inquire::InquireError::InvalidConfiguration(String::from("Invalid option")),
                ));
            }
        };
    }
    Ok(())
}

//Configure LLM providers.
pub fn choose_providers(config: &mut Config, advanced: bool) -> Result<Config, CliError> {
    let provider_names = [
        PROVIDER_OPENROUTER,
        PROVIDER_ANTHROPIC,
        PROVIDER_EDENAI,
        PROVIDER_REQUESTY,
        PROVIDER_NANOGPT,
        PROVIDER_ZAI_SUBSCRIPTION,
        PROVIDER_XIAOMI_SUBSCRIPTION,
        PROVIDER_TOGETHER,
        PROVIDER_OPENAI,
        PROVIDER_MISTRAL,
        PROVIDER_OLLAMA,
        PROVIDER_CUSTOM,
    ];
    let answer = Select::new(
        "Select a provider to configure API key and endpoint",
        provider_names.to_vec().clone(),
    )
    .prompt_skippable()?;
    match answer {
        Some(provider) => {
            configure_provider(config, provider)?;
            configure_api_base(config, provider)?;
            if advanced {
                configure_extra_headers(config, provider)?;
                configure_provider_back_end(config, provider)?;
            }
            if provider == PROVIDER_CUSTOM {
                configure_provider_back_end(config, provider)?;
            }
            if let Some(slot) = provider_config_slot(provider) {
                config.agents.provider = slot.to_string();
            }
        }
        None => return Ok(config.clone()), // caller re-shows the main menu
    }
    Ok(config.clone())
}

/// Config field that stores credentials for a wizard LLM-provider choice.
fn provider_config_slot(provider_name: &str) -> Option<&'static str> {
    match provider_name {
        PROVIDER_OPENROUTER => Some(PROVIDER_OPENROUTER),
        PROVIDER_ANTHROPIC => Some(PROVIDER_ANTHROPIC),
        PROVIDER_TOGETHER => Some(PROVIDER_TOGETHER),
        PROVIDER_OPENAI => Some(PROVIDER_OPENAI),
        PROVIDER_MISTRAL => Some(PROVIDER_MISTRAL),
        PROVIDER_OLLAMA => Some(PROVIDER_OLLAMA),
        PROVIDER_EDENAI
        | PROVIDER_REQUESTY
        | PROVIDER_NANOGPT
        | PROVIDER_ZAI_SUBSCRIPTION
        | PROVIDER_XIAOMI_SUBSCRIPTION
        | PROVIDER_CUSTOM => Some("custom"),
        _ => None,
    }
}

/// The `providers.*` slot that stores the settings of a wizard LLM-provider choice.
fn provider_config_mut<'a>(
    config: &'a mut Config,
    provider_name: &str,
) -> Option<&'a mut ProviderConfig> {
    match provider_config_slot(provider_name)? {
        PROVIDER_OPENROUTER => Some(&mut config.providers.openrouter),
        PROVIDER_ANTHROPIC => Some(&mut config.providers.anthropic),
        PROVIDER_TOGETHER => Some(&mut config.providers.together),
        PROVIDER_OPENAI => Some(&mut config.providers.openai),
        PROVIDER_MISTRAL => Some(&mut config.providers.mistral),
        PROVIDER_OLLAMA => Some(&mut config.providers.ollama),
        PROVIDER_CUSTOM => Some(&mut config.providers.custom),
        _ => None,
    }
}

fn invalid_provider_error() -> CliError {
    eprint_error("Invalid provider");
    CliError::Inquire(inquire::InquireError::InvalidConfiguration(String::from(
        "Invalid provider",
    )))
}

pub fn configure_provider(config: &mut Config, provider_name: &str) -> Result<Config, CliError> {
    let api_key = Text::new("Enter API key").prompt()?;
    provider_config_mut(config, provider_name)
        .ok_or_else(invalid_provider_error)?
        .api_key = api_key;
    Ok(config.clone())
}

/// Default API endpoint offered by the wizard for `provider_name` (empty when none applies).
fn default_endpoint(provider_name: &str) -> &'static str {
    match provider_name {
        PROVIDER_OPENROUTER => "https://openrouter.ai/api/v1",
        PROVIDER_EDENAI => "https://api.edenai.run/v3",
        PROVIDER_REQUESTY => "https://router.requesty.ai/v1",
        PROVIDER_ANTHROPIC => AnthropicProvider::DEFAULT_API_BASE,
        PROVIDER_NANOGPT => "https://nano-gpt.com/api/v1",
        PROVIDER_ZAI_SUBSCRIPTION => "https://api.z.ai/api/coding/paas/v4",
        PROVIDER_XIAOMI_SUBSCRIPTION => "https://token-plan-ams.xiaomimimo.com/v1",
        PROVIDER_TOGETHER => TOGETHER_API_BASE,
        PROVIDER_OPENAI => OpenAICompatProvider::DEFAULT_API_BASE,
        PROVIDER_MISTRAL => MISTRAL_API_BASE,
        PROVIDER_OLLAMA => PROVIDER_OLLAMA_API_BASE,
        _ => "",
    }
}

pub fn configure_api_base(config: &mut Config, provider_name: &str) -> Result<Config, CliError> {
    let default = default_endpoint(provider_name);
    let endpoint = Text::new("Enter endpoint")
        .with_default(default)
        .with_help_message(default)
        .prompt()?;
    provider_config_mut(config, provider_name)
        .ok_or_else(invalid_provider_error)?
        .api_base = Some(endpoint);
    Ok(config.clone())
}

/// Prompt for zero or more custom HTTP headers (`extraHeaders`) for a provider.
pub fn configure_extra_headers(
    config: &mut Config,
    provider_name: &str,
) -> Result<Config, CliError> {
    let mut headers = HashMap::new();
    loop {
        let add_more = Confirm::new("Add an extra HTTP header?")
            .with_default(false)
            .with_help_message("y to add a header, n when finished")
            .prompt()?;
        if !add_more {
            break;
        }
        let name = Text::new("Header name")
            .with_help_message("e.g. APP-Code")
            .prompt()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            eprint_error("Header name cannot be empty");
            continue;
        }
        let value = Text::new(&format!("Value for '{name}'")).prompt()?;
        headers.insert(name, value);
    }

    if headers.is_empty() {
        return Ok(config.clone());
    }

    provider_config_mut(config, provider_name)
        .ok_or_else(invalid_provider_error)?
        .extra_headers = Some(headers);
    Ok(config.clone())
}

/// The choices of the "Provider API" prompt: automatic first, then every
/// [`ProviderBackend`] in [`ProviderBackend::ALL`] order.
fn provider_back_end_choices() -> Vec<String> {
    std::iter::once("automatic: chosen from the provider and its endpoint".to_string())
        .chain(
            ProviderBackend::ALL
                .iter()
                .map(|backend| format!("{}: {}", backend.config_name(), backend.description())),
        )
        .collect()
}

/// The backend of the choice at `choice_index` in [`provider_back_end_choices`];
/// `None` for "automatic".
fn provider_back_end_for_choice(choice_index: usize) -> Option<ProviderBackend> {
    choice_index
        .checked_sub(1)
        .and_then(|index| ProviderBackend::ALL.get(index).copied())
}

/// The position of `backend` in [`provider_back_end_choices`].
fn provider_back_end_choice_index(backend: Option<ProviderBackend>) -> usize {
    backend
        .and_then(|backend| ProviderBackend::ALL.iter().position(|b| *b == backend))
        .map_or(0, |index| index + 1)
}

/// Ask which API the provider's requests use (`providerBackEnd`), e.g. OpenRouter
/// through the OpenAI Responses API. "automatic" leaves it unset.
pub fn configure_provider_back_end(
    config: &mut Config,
    provider_name: &str,
) -> Result<Config, CliError> {
    let provider_config =
        provider_config_mut(config, provider_name).ok_or_else(invalid_provider_error)?;
    let choice = Select::new("Provider API", provider_back_end_choices())
        .with_starting_cursor(provider_back_end_choice_index(
            provider_config.provider_back_end,
        ))
        .with_help_message("Which API requests to this provider use; automatic keeps the default")
        .raw_prompt()?;
    provider_config.provider_back_end = provider_back_end_for_choice(choice.index);
    Ok(config.clone())
}

/// Expand a leading `~` and make the path absolute relative to the current directory.
///
/// Persisting absolute paths keeps a config created by `onboard` valid when `rust-bot`
/// is later started from a different directory.
pub(crate) fn expand_and_absolutize(path: &std::path::Path) -> PathBuf {
    let expanded = PathBuf::from(expand_tilde_path(&path.to_string_lossy()).as_ref());
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    // Drop `.` segments so `/root/./.rust-bot` is shown and stored as `/root/.rust-bot`.
    absolute
        .components()
        .filter(|component| *component != std::path::Component::CurDir)
        .collect()
}

pub fn resolve_onboard_config_path(config_path: PathBuf) -> PathBuf {
    let config_path = expand_and_absolutize(&config_path);
    set_config_path(config_path.clone());

    let dim = Style::new().dimmed();
    println!(
        "{}Using config: {}{}",
        dim.render(),
        display_path(&config_path),
        dim.render_reset()
    );
    config_path
}

pub fn apply_workspace_override(mut config: Config, workspace: PathBuf) -> Config {
    config.agents.workspace = expand_and_absolutize(&workspace)
        .to_string_lossy()
        .into_owned();
    config
}

fn configure_channels_menu(
    config: &mut Config,
    layout: &InstanceLayout,
) -> Result<Config, CliError> {
    let selected = Select::new("Channels menu", CHANNELS_MENU.to_vec()).prompt()?;
    match selected {
        CHANNEL_OPTIONS_CHOICE => {
            configure_channels_options(&mut config.channels)?;
        }
        CHANNELS => {
            configure_chat_channels(config, layout)?;
        }
        _ => return Ok(config.clone()),
    }
    Ok(config.clone())
}

fn configure_channels_options(channels: &mut ChannelsConfig) -> Result<(), CliError> {
    channels.streaming = Confirm::new("Enable streaming?")
        .with_default(channels.streaming)
        .with_help_message("Stream the agent's text output to the channel as it is generated")
        .prompt()?;

    channels.send_progress = Confirm::new("Send progress updates?")
        .with_default(channels.send_progress)
        .with_help_message("Send agent progress messages to the channel")
        .prompt()?;

    channels.send_tool_hints = Confirm::new("Send tool-call hints?")
        .with_default(channels.send_tool_hints)
        .with_help_message("Stream tool-call hints such as read_file(\"…\") to the channel")
        .prompt()?;

    channels.send_max_retries = CustomType::<u8>::new("Send max retries")
        .with_default(channels.send_max_retries)
        .with_help_message("Max delivery attempts including the initial send (0–10)")
        .with_error_message("Please enter a number between 0 and 10")
        .with_validator(|v: &u8| {
            if *v <= 10 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be between 0 and 10".into()))
            }
        })
        .prompt()?;

    let current_allow_from = channels.allow_from.join(", ");
    let allow_from = Text::new("Allowed sender IDs")
        .with_default(current_allow_from.as_str())
        .with_help_message("Comma-separated sender IDs, or * to allow anyone")
        .prompt()?;
    channels.allow_from = parse_csv_list(&allow_from);
    if channels.allow_from.is_empty() {
        channels.allow_from = vec!["*".to_string()];
    }

    let transcription_idx = TRANSCRIPTION_PROVIDERS
        .iter()
        .position(|p| {
            *p == channels
                .transcription_provider
                .as_deref()
                .unwrap_or(TRANSCRIPTION_PROVIDERS_NONE)
        })
        .unwrap_or(0);

    let transcription_provider = Select::new(
        "Voice transcription provider",
        TRANSCRIPTION_PROVIDERS.to_vec(),
    )
    .with_starting_cursor(transcription_idx)
    .with_help_message("Backend used for voice message transcription; none disables it")
    .prompt()?;

    channels.transcription_provider = if transcription_provider == TRANSCRIPTION_PROVIDERS_NONE {
        None
    } else {
        Some(transcription_provider.to_string())
    };

    Ok(())
}

fn configure_chat_channels(
    config: &mut Config,
    layout: &InstanceLayout,
) -> Result<Config, CliError> {
    let channel =
        Select::new("Select a channel to configure", AVAILABLE_CHANNELS.to_vec()).prompt()?;
    match channel {
        CHANNEL_EMAIL => {
            configure_mail_channel(config)?;
        }
        CHANNEL_WEBSOCKET => {
            configure_websocket_channel(config, layout, &WebUiOptions::interactive(false))?;
        }
        _ => return Ok(config.clone()),
    }
    Ok(config.clone())
}

// Field-by-field fill is intentional: prompts run in order and `?` exits early,
// so a single struct-literal initializer does not fit this flow.
#[allow(clippy::field_reassign_with_default)]
fn configure_mail_channel(config: &mut Config) -> Result<Config, CliError> {
    let mut email = EmailConfig::default();

    email.imap_host = Text::new("Enter IMAP host")
        .with_help_message("e.g. imap.gmail.com")
        .prompt()?;
    email.imap_port = CustomType::<u16>::new("Enter IMAP port")
        .with_default(993)
        .with_error_message("Please enter a valid port (0-65535)")
        .prompt()?;
    email.imap_username = Text::new("Enter IMAP username").prompt()?;
    email.imap_password = Password::new("Enter IMAP password")
        .without_confirmation()
        .prompt()?;
    email.imap_mailbox = Text::new("Enter IMAP mailbox")
        .with_default("INBOX")
        .prompt()?;
    email.imap_use_ssl = Confirm::new("Use SSL for IMAP?")
        .with_default(true)
        .prompt()?;

    email.smtp_host = Text::new("Enter SMTP host")
        .with_help_message("e.g. smtp.gmail.com")
        .prompt()?;
    email.smtp_port = CustomType::<u16>::new("Enter SMTP port")
        .with_default(587)
        .with_error_message("Please enter a valid port (0-65535)")
        .prompt()?;
    email.smtp_username = Text::new("Enter SMTP username").prompt()?;
    email.smtp_password = Password::new("Enter SMTP password")
        .without_confirmation()
        .prompt()?;
    email.smtp_use_tls = Confirm::new("Use STARTTLS for SMTP?")
        .with_default(true)
        .prompt()?;
    email.smtp_use_ssl = Confirm::new("Use implicit SSL for SMTP?")
        .with_default(false)
        .prompt()?;
    email.from_address = Text::new("Enter from address")
        .with_help_message("Sender address for outbound mail")
        .prompt()?;

    let allow_from = Text::new("Enter allowed from addresses")
        .with_help_message("Comma-separated list, or * for anyone")
        .with_default("*")
        .prompt()?;
    email.allow_from = parse_csv_list(&allow_from);

    email.enabled = Confirm::new("Enable email channel?")
        .with_default(true)
        .prompt()?;
    email.consent_granted = if email.enabled {
        Confirm::new("Grant consent to read and process mailbox email?")
            .with_default(true)
            .prompt()?
    } else {
        false
    };

    let value = serde_json::to_value(&email).map_err(|e| {
        CliError::Inquire(inquire::InquireError::InvalidConfiguration(e.to_string()))
    })?;
    config
        .channels
        .extra
        .insert(CHANNEL_EMAIL.to_string(), value);
    Ok(config.clone())
}

/// Which web UI answers [`configure_websocket_channel`] takes from the caller instead of asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebUiOptions {
    /// Bind address for the gateway and the WebSocket channel; `None` asks (default `127.0.0.1`).
    pub fixed_bind_host: Option<String>,
    /// Port the gateway listens on; `None` asks.
    pub fixed_port: Option<u16>,
    /// `true` enables JWT without asking; `false` asks, with [`Self::jwt_default`] preselected.
    pub force_jwt: bool,
    /// Preselected answer of the "Enable JWT authentication?" question.
    pub jwt_default: bool,
    /// `true` requires login without asking (no guest use); `false` asks.
    pub force_login: bool,
    /// `true` replaces an existing keypair in the instance's `credentials/`; `false` refuses to.
    pub replace_existing_keys: bool,
}

impl WebUiOptions {
    /// Ask every question, preselecting `jwt_default` for JWT (as `onboard` and the wizard do).
    pub fn interactive(jwt_default: bool) -> Self {
        Self {
            fixed_bind_host: None,
            fixed_port: None,
            force_jwt: false,
            jwt_default,
            force_login: false,
            replace_existing_keys: false,
        }
    }
}

/// Add the `websocket` channel (the gateway web UI) to `config`, asking only what `options`
/// leaves open. With JWT on, a keypair and the first web UI user are created in the instance
/// folder described by `layout`.
pub fn configure_websocket_channel(
    config: &mut Config,
    layout: &InstanceLayout,
    options: &WebUiOptions,
) -> Result<Config, CliError> {
    let mut websocket = WebSocketConfig::default();
    websocket.streaming = Confirm::new("Enable streaming?")
        .with_default(websocket.streaming)
        .with_help_message("Stream the agent's text output to the channel as it is generated")
        .prompt()?;
    // Gateway streaming is gated on channels.streaming, not the per-channel field.
    if websocket.streaming {
        config.channels.streaming = true;
    }
    let default_url = "127.0.0.1";
    let websocket_host = match &options.fixed_bind_host {
        Some(host) => host.clone(),
        None => Text::new("Enter WebSocket host")
            .with_default(default_url)
            .with_help_message(default_url)
            .prompt()?,
    };
    websocket.host = websocket_host.clone();
    config.gateway.host = websocket_host;
    config.gateway.port = match options.fixed_port {
        Some(port) => port,
        None => CustomType::<u16>::new("Enter WebSocket port")
            .with_default(config.gateway.port)
            .with_help_message("The port the gateway will listen on")
            .prompt()?,
    };
    websocket.port = config.gateway.port;
    let enable_jwt = options.force_jwt
        || Confirm::new("Enable JWT authentication?")
            .with_default(options.jwt_default)
            .with_help_message(
                "Required for the gateway web UI login; generates an Ed25519 keypair",
            )
            .prompt()?;
    websocket.jwt.enabled = enable_jwt;
    if enable_jwt {
        let require_login = options.force_login
            || Confirm::new("Require login for the web UI?")
                .with_default(true)
                .with_help_message(
                    "No = allow guest use without signing in (login stays available for anyone who wants it)",
                )
                .prompt()?;
        websocket.require_auth = require_login;
        websocket.jwt.aud = websocket.path.clone();
        let keys = run_generate_keypair_with_config(
            config,
            layout,
            layout.host_path(&["credentials"]),
            options.replace_existing_keys,
        )?;
        // Minting uses api.jwt; the WebSocket channel validates with its own jwt key paths.
        websocket.jwt.private_key_path = config.api.jwt.private_key_path.clone();
        websocket.jwt.public_key_path = config.api.jwt.public_key_path.clone();
        websocket.jwt.iss = config.api.jwt.iss.clone();
        let first_user = prompt_first_web_ui_user()?;
        register_first_web_ui_user(
            config,
            layout,
            &websocket,
            &keys.private_key_path,
            first_user,
        )?;
    } else {
        websocket.require_auth = false;
    }
    config.channels.extra.insert(
        CHANNEL_WEBSOCKET.to_string(),
        serde_json::to_value(&websocket).map_err(|e| {
            CliError::Inquire(inquire::InquireError::InvalidConfiguration(e.to_string()))
        })?,
    );
    Ok(config.clone())
}

/// Login details of the first web UI user, as entered during onboarding.
pub struct WebUiUser {
    pub email: String,
    pub password: String,
    pub role: UserRole,
}

/// Ask for the first web UI user's email, password (masked) and role.
pub(crate) fn prompt_first_web_ui_user() -> Result<WebUiUser, CliError> {
    let email = Text::new("Enter user email for login")
        .with_help_message("e.g. user@example.com")
        .with_validator(|email: &str| {
            if email.trim().is_empty() {
                Ok(Validation::Invalid("Email cannot be empty".into()))
            } else {
                Ok(Validation::Valid)
            }
        })
        .prompt()?
        .trim()
        .to_string();
    let password = prompt_login_password()?;
    let role = prompt_user_role()?;
    Ok(WebUiUser {
        email,
        password,
        role,
    })
}

/// Ask for a web UI login password.
///
/// Masked + confirmed so the plaintext password is never echoed. Storage is
/// Argon2id only — see [`register_web_ui_user`].
pub(crate) fn prompt_login_password() -> Result<String, CliError> {
    Ok(Password::new("Enter user password for login")
        .with_help_message("Hidden as you type; stored as an Argon2id hash, never in plaintext")
        .with_validator(|password: &str| {
            if password.is_empty() {
                Ok(Validation::Invalid("Password cannot be empty".into()))
            } else {
                Ok(Validation::Valid)
            }
        })
        .prompt()?)
}

/// Mint a web UI token for `user`, store the user in `users.json` in the instance folder, and
/// record that file in `config.api.users_file` (mapped through `layout`).
///
/// `private_key_host_path` is the signing key on this machine. It is passed separately because
/// in a Docker instance `config.api.jwt.private_key_path` is a container path (`/data/...`)
/// that does not exist here.
pub(crate) fn register_first_web_ui_user(
    config: &mut Config,
    layout: &InstanceLayout,
    websocket: &WebSocketConfig,
    private_key_host_path: &Path,
    user: WebUiUser,
) -> Result<(), CliError> {
    let users_file = layout.host_path(&["users.json"]);
    register_web_ui_user(
        &users_file,
        private_key_host_path,
        &config.api.jwt.iss,
        &websocket.jwt.aud,
        user,
    )?;
    config.api.users_file = layout
        .config_path_for_written(users_file.clone())
        .map_err(CliError::Other)?;
    eprintln!("Wrote users file: {}", users_file.display());
    Ok(())
}

/// Add `user` to the users file at `users_file` (created when missing), with an
/// Argon2id password hash and a web UI token signed with `private_key_path`
/// for issuer `iss` and audience `aud`. Fails if a user with the same email
/// already exists.
pub(crate) fn register_web_ui_user(
    users_file: &Path,
    private_key_path: &Path,
    iss: &str,
    aud: &str,
    user: WebUiUser,
) -> Result<(), CliError> {
    let minted = generate_jwt_token(
        private_key_path,
        iss,
        aud,
        "webui",
        DEFAULT_EXPIRES_IN_MONTHS,
        Some(user.email.clone()),
        Some(user.role),
    )?;
    let mut registry = JsonUserRegistry::open(users_file.to_path_buf())?;
    registry
        .register_user(&User {
            email: user.email,
            password_hash: Some(hash_password(user.password)?),
            token: minted.token,
            role: user.role,
        })
        .map_err(|e| CliError::Other(e.to_string()))?;
    Ok(())
}

/// Labels offered by [`prompt_user_role`], in display order; each parses with
/// [`UserRole`]'s `FromStr`.
const USER_ROLE_CHOICES: [&str; 2] = ["admin", "user"];

/// Ask which role the user being created gets. Admins may change the settings
/// and restart the bot from the web UI; plain users cannot.
pub(crate) fn prompt_user_role() -> Result<UserRole, CliError> {
    let choice = Select::new("Role of this user", USER_ROLE_CHOICES.to_vec())
        .with_help_message("admin can change settings and restart rust-bot; user cannot")
        .prompt()?;
    choice.parse::<UserRole>().map_err(|e| CliError::Other(e))
}

fn parse_csv_list(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn configure_agent_settings(config: &mut Config) -> Result<Config, CliError> {
    let agents = &mut config.agents;

    let workspace = agents.workspace.clone();
    agents.workspace = Text::new("Workspace path")
        .with_default(workspace.as_str())
        .with_help_message("Directory for agent files, memory, and credentials")
        .prompt()?;

    config_model(agents, &config.providers)?;

    let mut provider_choices = vec!["auto".to_string()];
    provider_choices.extend(providers().into_iter().map(|p| p.name));
    let provider_idx = provider_choices
        .iter()
        .position(|p| p == &agents.provider)
        .unwrap_or(0);
    agents.provider = Select::new("Provider", provider_choices)
        .with_starting_cursor(provider_idx)
        .with_help_message("auto detects from model / API key")
        .prompt()?;

    agents.max_tokens = CustomType::<u32>::new("Max tokens")
        .with_default(agents.max_tokens)
        .with_help_message("Maximum completion tokens per response")
        .with_error_message("Please enter a positive integer")
        .prompt()?;

    prompt_context_window_tokens(agents)?;

    agents.temperature = CustomType::<f32>::new("Temperature")
        .with_default(agents.temperature)
        .with_help_message("0.0 = deterministic, 1.0 = more creative")
        .with_error_message("Please enter a number between 0.0 and 1.0")
        .with_validator(|v: &f32| {
            if (0.0..=1.0).contains(v) {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid(
                    "Temperature must be between 0.0 and 1.0".into(),
                ))
            }
        })
        .prompt()?;

    agents.max_tool_iterations = CustomType::<u32>::new("Max tool iterations")
        .with_default(agents.max_tool_iterations)
        .with_help_message("Maximum tool-call rounds per turn")
        .with_error_message("Please enter a positive integer")
        .prompt()?;

    agents.max_tool_result_chars = CustomType::<u32>::new("Max tool result chars")
        .with_default(agents.max_tool_result_chars)
        .with_help_message("Truncate tool outputs longer than this")
        .with_error_message("Please enter a positive integer")
        .prompt()?;

    let retry_choices = vec![
        ProviderRetryMode::Standard.as_str(),
        ProviderRetryMode::Persistent.as_str(),
    ];
    let retry_idx = match agents.provider_retry_mode {
        ProviderRetryMode::Standard => 0,
        ProviderRetryMode::Persistent => 1,
    };
    let retry = Select::new("Provider retry mode", retry_choices)
        .with_starting_cursor(retry_idx)
        .prompt()?;
    agents.provider_retry_mode = match retry {
        "persistent" => ProviderRetryMode::Persistent,
        _ => ProviderRetryMode::Standard,
    };

    let current_effort = agents
        .reasoning_effort
        .as_deref()
        .unwrap_or(REASONING_EFFORT_NONE);
    let effort_idx = REASONING_EFFORT_CHOICES
        .iter()
        .position(|e| *e == current_effort)
        .unwrap_or(0);
    let effort = Select::new("Reasoning effort", REASONING_EFFORT_CHOICES.to_vec())
        .with_starting_cursor(effort_idx)
        .with_help_message("Provider-specific thinking mode; none disables it")
        .prompt()?;
    agents.reasoning_effort = if effort == REASONING_EFFORT_NONE {
        None
    } else {
        Some(effort.to_string())
    };

    let timezone = agents.timezone.clone();
    agents.timezone = Text::new("Timezone")
        .with_default(timezone.as_str())
        .with_help_message("IANA timezone, e.g. UTC or Europe/London")
        .prompt()?;

    Ok(config.clone())
}

pub fn config_model(
    agents: &mut AgentsConfig,
    providers: &ProvidersConfig,
) -> Result<(), CliError> {
    let model = agents.model.clone();
    let selected_provider = agents.provider.as_str();
    let custom = &providers.custom;
    let mut provider_map = HashMap::new();
    provider_map.insert(
        PROVIDER_TOGETHER,
        (
            "zai-org/GLM-5.3-Flash",
            "e.g. deepseek-ai/DeepSeek-V4.1-Flash-1017",
        ),
    );
    provider_map.insert(
        PROVIDER_OPENAI,
        ("gpt-6.1-terra", "e.g. gpt-6.1-sol, gpt-6-astra"),
    );
    provider_map.insert(
        PROVIDER_ANTHROPIC,
        (
            "claude-haiku-5-5",
            "e.g. claude-haiku-5-5, claude-sonnet-5-5",
        ),
    );
    provider_map.insert(
        PROVIDER_MISTRAL,
        ("mistral-large-latest", "e.g. mistral-large-latest"),
    );
    provider_map.insert(PROVIDER_OLLAMA, ("qwen3.8:27b", "e.g. qwen3.8:27b"));
    let (default_model, help_message) = if let Some(api_base) = &custom.api_base
        && (api_base.contains("z.ai") || api_base.contains("xiaomi"))
    {
        if api_base.contains("z.ai") {
            ("glm-5.3-flash", "e.g. glm-5.4, glm-5.3, glm-5.3-flash")
        } else {
            ("mimo-v2.6-pro", "e.g. mimo-v2.6, mimo-v2.6-flash")
        }
    } else {
        provider_map
            .get(selected_provider)
            .unwrap_or(&(
                model.as_str(),
                "e.g. anthropic/claude-opus-5 or openai/gpt-5.6",
            ))
            .clone()
    };
    agents.model = Text::new("Model")
        .with_default(default_model)
        .with_help_message(help_message)
        .prompt()?;
    Ok(())
}

fn configure_model_presets_menu(config: &mut Config) -> Result<(), CliError> {
    let selected = Select::new("Model presets menu", MODEL_PRESETS_MENU.to_vec()).prompt()?;
    match selected {
        CREATE_MODEL_PRESET => create_model_presets(config)?,
        SET_DEFAULT_MODEL_PRESET => set_default_model_preset(config)?,
        _ => {}
    }
    Ok(())
}

fn create_model_presets(config: &mut Config) -> Result<(), CliError> {
    if !config.model_presets.is_empty() {
        let names: Vec<&str> = config.model_presets.keys().map(|s| s.as_str()).collect();
        println!("Current model presets: {}", names.join(", "));
    }

    let mut provider_choices = vec!["auto".to_string()];
    provider_choices.extend(providers().into_iter().map(|p| p.name));

    loop {
        let add_more = Confirm::new("Add a model preset?")
            .with_default(config.model_presets.is_empty())
            .with_help_message("y to add a preset, n when finished")
            .prompt()?;
        if !add_more {
            break;
        }

        let name = Text::new("Preset name")
            .with_help_message("Short key used to select this preset, e.g. fast or primary")
            .prompt()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            eprint_error("Preset name cannot be empty");
            continue;
        }
        if name == RESERVED_MODEL_PRESET_NAME {
            eprint_error(format!(
                "'{RESERVED_MODEL_PRESET_NAME}' is reserved and cannot be used as a preset name"
            ));
            continue;
        }
        if config.model_presets.contains_key(&name) {
            let overwrite = Confirm::new(&format!("Preset '{name}' already exists. Overwrite?"))
                .with_default(false)
                .prompt()?;
            if !overwrite {
                continue;
            }
        }

        let mut preset: ModelPresetConfig =
            config.model_presets.get(&name).cloned().unwrap_or_default();

        let current_label = preset.label.clone().unwrap_or_default();
        let label = Text::new("Label")
            .with_default(current_label.as_str())
            .with_help_message("Optional human-readable display label; leave empty to omit")
            .prompt()?;
        preset.label = {
            let trimmed = label.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        preset.model = Text::new("Model")
            .with_default(preset.model.as_str())
            .with_help_message("e.g. anthropic/claude-opus-5 or openai/gpt-5.6")
            .with_validator(|v: &str| {
                if v.trim().is_empty() {
                    Ok(Validation::Invalid("Model cannot be empty".into()))
                } else {
                    Ok(Validation::Valid)
                }
            })
            .prompt()?;

        let provider_idx = provider_choices
            .iter()
            .position(|p| p == &preset.provider)
            .unwrap_or(0);
        preset.provider = Select::new("Provider", provider_choices.clone())
            .with_starting_cursor(provider_idx)
            .with_help_message("auto detects from model / API key")
            .prompt()?;

        preset.max_tokens = CustomType::<u32>::new("Max tokens")
            .with_default(preset.max_tokens)
            .with_help_message("Maximum completion tokens per response")
            .with_error_message("Please enter a positive integer")
            .prompt()?;

        preset.context_window_tokens = CustomType::<u64>::new("Context window tokens")
            .with_default(preset.context_window_tokens)
            .with_help_message("Total context window size for the model")
            .with_error_message("Please enter a positive integer")
            .prompt()?;

        preset.temperature = CustomType::<f32>::new("Temperature")
            .with_default(preset.temperature)
            .with_help_message("0.0 = deterministic, 1.0 = more creative")
            .with_error_message("Please enter a number between 0.0 and 1.0")
            .with_validator(|v: &f32| {
                if (0.0..=1.0).contains(v) {
                    Ok(Validation::Valid)
                } else {
                    Ok(Validation::Invalid(
                        "Temperature must be between 0.0 and 1.0".into(),
                    ))
                }
            })
            .prompt()?;

        let current_effort = preset
            .reasoning_effort
            .as_deref()
            .unwrap_or(REASONING_EFFORT_NONE);
        let effort_idx = REASONING_EFFORT_CHOICES
            .iter()
            .position(|e| *e == current_effort)
            .unwrap_or(0);
        let effort = Select::new("Reasoning effort", REASONING_EFFORT_CHOICES.to_vec())
            .with_starting_cursor(effort_idx)
            .with_help_message("Provider-specific thinking mode; none disables it")
            .prompt()?;
        preset.reasoning_effort = if effort == REASONING_EFFORT_NONE {
            None
        } else {
            Some(effort.to_string())
        };

        config.model_presets.insert(name, preset);
    }

    Ok(())
}

fn set_default_model_preset(config: &mut Config) -> Result<(), CliError> {
    let mut choices: Vec<String> = vec![RESERVED_MODEL_PRESET_NAME.to_string()];
    let mut preset_names: Vec<String> = config.model_presets.keys().cloned().collect();
    preset_names.sort();
    choices.extend(preset_names);

    let current = config
        .agents
        .model_preset
        .clone()
        .unwrap_or_else(|| RESERVED_MODEL_PRESET_NAME.to_string());
    let current_idx = choices.iter().position(|c| c == &current).unwrap_or(0);

    let selected = Select::new("Default model preset", choices)
        .with_starting_cursor(current_idx)
        .with_help_message(
            "'default' uses Agent Settings' own model/provider fields; named presets must be created first",
        )
        .prompt()?;

    config.agents.model_preset = if selected == RESERVED_MODEL_PRESET_NAME {
        None
    } else {
        Some(selected)
    };

    Ok(())
}

fn configure_tools_main_menu(config: &mut Config) -> Result<(), CliError> {
    const TOOLS_OPTION: &str = "Configure tools";
    const TOOL_OPTIONS_OPTION: &str = "General tool options";
    let selected = Select::new(
        "Configure tools or general tool options",
        vec![TOOLS_OPTION, TOOL_OPTIONS_OPTION],
    )
    .prompt()?;
    match selected {
        TOOLS_OPTION => configure_tools(config)?,
        TOOL_OPTIONS_OPTION => configure_tool_options(config)?,
        _ => {}
    }
    Ok(())
}

fn configure_tool_options(config: &mut Config) -> Result<(), CliError> {
    let tools = &mut config.tools;
    tools.restrict_to_workspace = Confirm::new("Restrict all tools to workspace folder?")
        .with_default(tools.restrict_to_workspace)
        .with_help_message("Only allow tools to access files in the workspace directory")
        .prompt()?;

    tools.confirm_before_execute = Confirm::new("Confirm each tool call in the CLI?")
        .with_default(tools.confirm_before_execute)
        .with_help_message(
            "When enabled, the CLI `agent` command asks before executing each tool. Gateway and API ignore this.",
        )
        .prompt()?;

    if !tools.ssrf_whitelist.is_empty() {
        println!(
            "Current SSRF whitelist: {}",
            tools.ssrf_whitelist.join(", ")
        );
    }

    let edit_whitelist = Confirm::new("Configure SSRF whitelist?")
        .with_default(!tools.ssrf_whitelist.is_empty())
        .with_help_message("CIDR ranges allowed past private-network blocking (e.g. Tailscale)")
        .prompt()?;
    if edit_whitelist {
        let mut whitelist = Vec::new();
        loop {
            let add_more = Confirm::new("Add a CIDR range to the SSRF whitelist?")
                .with_default(whitelist.is_empty())
                .with_help_message("y to add a range, n when finished")
                .prompt()?;
            if !add_more {
                break;
            }
            let entry = Text::new("CIDR range")
                .with_help_message("Whitelist entries let the web tools reach otherwise-blocked private/internal networks. e.g. 100.64.0.0/10 or 192.168.0.0/16")
                .prompt()?;
            let entry = entry.trim().to_string();
            if entry.is_empty() {
                eprint_error("CIDR range cannot be empty");
                continue;
            }
            if entry.parse::<ipnet::IpNet>().is_err() {
                eprint_error(format!("'{entry}' is not a valid CIDR range"));
                continue;
            }
            whitelist.push(entry);
        }
        tools.ssrf_whitelist = whitelist;
    }

    Ok(())
}

fn configure_tools(config: &mut Config) -> Result<(), CliError> {
    let tools = &mut config.tools;
    let tool = Select::new("Select a tool to configure", AVAILABLE_TOOLS.to_vec()).prompt()?;
    match tool {
        TOOL_GMAIL => {
            configure_email_tool(tools)?;
        }
        TOOL_WEB => {
            configure_web_tool(tools)?;
        }
        TOOL_EXEC => {
            configure_exec_tool(tools)?;
        }
        TOOL_OCR => {
            configure_ocr_tool(tools)?;
        }
        TOOL_DOCX => {
            configure_docx_tool(tools)?;
        }
        TOOL_MCP => {
            configure_mcp_servers(tools)?;
        }
        TOOL_IMAGE_GENERATION => {
            configure_image_generation_tool(tools)?;
        }
        _ => return Ok(()),
    }
    Ok(())
}

fn configure_email_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let gmail = &mut tools.gmail;

    gmail.enable = Confirm::new("Enable Gmail tool?")
        .with_default(gmail.enable)
        .with_help_message("Requires OAuth client_secret.json and token cache")
        .prompt()?;

    if !gmail.enable {
        // No need to configure anything else
        return Ok(());
    }

    let client_secret_path = gmail.client_secret_path.clone();
    gmail.client_secret_path = Text::new("Gmail OAuth client secret path")
        .with_default(client_secret_path.as_str())
        .with_help_message("Path to client_secret.json from Google Cloud Console")
        .prompt()?;

    let token_cache_path = gmail.token_cache_path.clone();
    gmail.token_cache_path = Text::new("Gmail OAuth token cache path")
        .with_default(token_cache_path.as_str())
        .with_help_message("Where refresh/access tokens are stored")
        .prompt()?;

    gmail.max_results = CustomType::<u32>::new("Gmail max results")
        .with_default(gmail.max_results)
        .with_help_message("Maximum messages returned per query (≥ 1)")
        .with_error_message("Please enter a positive integer")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    offer_gmail_credentials_setup(gmail)?;
    Ok(())
}

/// Run `future` to completion from the synchronous wizard: on the current Tokio
/// runtime when there is one (the CLI's multi-threaded runtime), else on a
/// temporary runtime.
fn run_blocking<F: std::future::Future>(future: F) -> Result<F::Output, CliError> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(future))),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| runtime.block_on(future))
            .map_err(|e| CliError::Other(format!("Cannot start an async runtime: {e}"))),
    }
}

/// Ask for the downloaded client secret until it installs at `destination` or the
/// user leaves the answer empty. Returns whether a client secret is now in place.
fn prompt_install_client_secret(destination: &Path) -> Result<bool, CliError> {
    println!(
        "No Gmail client secret at {}. Create an OAuth client of type \"Desktop app\" in          Google Cloud Console (APIs & Services → Credentials) and download its JSON.",
        display_path(destination)
    );
    loop {
        let downloaded = Text::new("Path of the downloaded client secret JSON")
            .with_help_message("Leave empty to skip; it is copied to the path above")
            .prompt()?;
        let downloaded = downloaded.trim();
        if downloaded.is_empty() {
            return Ok(false);
        }
        let downloaded = PathBuf::from(expand_tilde_path(downloaded).as_ref());
        match install_client_secret(&downloaded, destination, false) {
            Ok(installed) => {
                println!("Client secret installed at {}", display_path(&installed));
                return Ok(true);
            }
            Err(message) => eprint_error(message),
        }
    }
}

/// Run the Google sign-in (and the inbox check) for the wizard, first deleting the
/// old token cache when `replace_existing_cache` is set. Returns whether it worked;
/// a failure is printed, never returned, so the wizard carries on.
fn sign_in_from_wizard(
    client_secret_path: &Path,
    token_cache_path: &Path,
    replace_existing_cache: bool,
) -> Result<bool, CliError> {
    if replace_existing_cache {
        remove_token_cache(token_cache_path)?;
    }
    match run_blocking(sign_in_and_verify(client_secret_path, token_cache_path))? {
        Ok(()) => Ok(true),
        Err(error) => {
            eprint_error(error);
            Ok(false)
        }
    }
}

/// After the Gmail paths are set, help the user get both credential files in place:
/// use the built-in client or install a downloaded client secret, then offer the Google sign-in (or a fresh
/// one when already signed in). Skipping or a failure only prints how to finish
/// later with `rust-bot gmail-auth`; the wizard is never cancelled.
fn offer_gmail_credentials_setup(gmail: &GmailToolConfig) -> Result<(), CliError> {
    let client_secret_path = gmail.client_secret_path();
    let token_cache_path = gmail.token_cache_path();
    if let Err(error) = install_built_in_client_secret(&client_secret_path) {
        eprint_error(error.to_string());
    }
    let state = gmail_credential_state(&client_secret_path, &token_cache_path);
    let ready = match state {
        GmailCredentialState::MissingClientSecret => {
            prompt_install_client_secret(&client_secret_path)?
                && Confirm::new("Sign in to Google now?")
                    .with_default(true)
                    .with_help_message("Opens a sign-in link and writes the token cache")
                    .prompt()?
                && sign_in_from_wizard(&client_secret_path, &token_cache_path, false)?
        }
        GmailCredentialState::NotAuthorised => {
            Confirm::new("Sign in to Google now?")
                .with_default(true)
                .with_help_message("Opens a sign-in link and writes the token cache")
                .prompt()?
                && sign_in_from_wizard(&client_secret_path, &token_cache_path, false)?
        }
        GmailCredentialState::Authorised => {
            let reauthorise = Confirm::new("Already signed in to Google. Sign in again?")
                .with_default(false)
                .prompt()?;
            !reauthorise || sign_in_from_wizard(&client_secret_path, &token_cache_path, true)?
        }
    };
    if !ready {
        println!(
            "Note: the Gmail tools stay disabled (with a start-up warning) until you run \n             `rust-bot gmail-auth -c {}`.",
            display_path(&get_config_path())
        );
    }
    Ok(())
}

fn configure_web_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let web = &mut tools.web;

    web.enable = Confirm::new("Enable web tools?")
        .with_default(web.enable)
        .with_help_message("Web search and related HTTP tools")
        .prompt()?;

    if !web.enable {
        // No need to configure anything else
        return Ok(());
    }

    let current_proxy = web.proxy.clone().unwrap_or_default();
    let proxy = Text::new("HTTP/SOCKS5 proxy URL")
        .with_default(current_proxy.as_str())
        .with_help_message("e.g. http://127.0.0.1:7890 — leave empty for none")
        .prompt()?;
    web.proxy = {
        let trimmed = proxy.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    web.timeout = CustomType::<u32>::new("Web tools HTTP timeout (seconds)")
        .with_default(web.timeout)
        .with_help_message("Per-request timeout for web_search and web_fetch (≥ 1)")
        .with_error_message("Please enter a positive integer")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    let provider_idx = WEB_SEARCH_PROVIDERS
        .iter()
        .position(|p| *p == web.search.provider.as_str())
        .unwrap_or(0);
    let provider = Select::new("Web search provider", WEB_SEARCH_PROVIDERS.to_vec())
        .with_starting_cursor(provider_idx)
        .with_help_message("exa_free (default, no API key), duckduckgo, brave, or exa")
        .prompt()?;
    web.search.provider = match provider {
        "duckduckgo" => WebSearchProvider::DuckDuckGo,
        "brave" => WebSearchProvider::Brave,
        "exa" => WebSearchProvider::Exa,
        _ => WebSearchProvider::ExaFree,
    };

    if matches!(
        web.search.provider,
        WebSearchProvider::DuckDuckGo | WebSearchProvider::ExaFree
    ) {
        web.search.api_key.clear();
    } else {
        let api_key = web.search.api_key.clone();
        web.search.api_key = Text::new("Search provider API key")
            .with_default(api_key.as_str())
            .with_help_message("Required for brave/exa; leave empty if unused")
            .prompt()?;
    }

    let base_url = web.search.base_url.clone();
    web.search.base_url = Text::new("Search provider base URL")
        .with_default(base_url.as_str())
        .with_help_message("Optional endpoint override; leave empty for provider defaults")
        .prompt()?;

    web.search.max_results = CustomType::<u32>::new("Web search max results")
        .with_default(web.search.max_results)
        .with_help_message("Maximum results returned per query (≥ 1)")
        .with_error_message("Please enter a positive integer")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    web.search.timeout = CustomType::<u32>::new("Web search timeout (seconds)")
        .with_default(web.search.timeout)
        .with_help_message("Wall-clock timeout per search (≥ 1)")
        .with_error_message("Please enter a positive integer")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    Ok(())
}

fn configure_exec_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let exec = &mut tools.exec;

    exec.enable = Confirm::new("Enable shell exec tool?")
        .with_default(exec.enable)
        .with_help_message("Allows the agent to run shell commands")
        .prompt()?;

    if !exec.enable {
        return Ok(());
    }

    exec.timeout = CustomType::<u32>::new("Exec timeout (seconds)")
        .with_default(exec.timeout)
        .with_help_message("Command execution timeout (≥ 1)")
        .with_error_message("Please enter a positive integer")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    let path_append = exec.path_append.clone();
    exec.path_append = Text::new("PATH append")
        .with_default(path_append.as_str())
        .with_help_message(
            "Extra directories appended to PATH inside the subprocess; leave empty for none",
        )
        .prompt()?;

    let sandbox_idx = if exec.sandbox == "bwrap" { 1 } else { 0 };
    let sandbox = Select::new("Sandbox backend", EXEC_SANDBOX_OPTIONS.to_vec())
        .with_starting_cursor(sandbox_idx)
        .with_help_message("none = no sandbox; bwrap = Bubblewrap (Linux)")
        .prompt()?;
    exec.sandbox = if sandbox == "none" {
        String::new()
    } else {
        sandbox.to_string()
    };

    Ok(())
}

fn configure_ocr_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let ocr = &mut tools.ocr;

    ocr.enable = Confirm::new("Enable OCR tool?")
        .with_default(ocr.enable)
        .with_help_message("Extract text from images via an LLM vision model")
        .prompt()?;

    if !ocr.enable {
        return Ok(());
    }

    let provider_idx = OCR_PROVIDERS
        .iter()
        .position(|p| *p == ocr.provider.as_str())
        .unwrap_or(0);
    let provider = Select::new("OCR provider", OCR_PROVIDERS.to_vec())
        .with_starting_cursor(provider_idx)
        .prompt()?;
    ocr.provider = match provider {
        "anthropic" => OcrProvider::Anthropic,
        _ => OcrProvider::Anthropic,
    };

    let api_key = ocr.api_key.clone();
    ocr.api_key = Text::new("OCR API key")
        .with_default(api_key.as_str())
        .with_help_message("Leave empty to use ANTHROPIC_API_KEY at runtime")
        .prompt()?;

    let model = ocr.model.clone();
    ocr.model = Text::new("OCR model")
        .with_default(model.as_str())
        .with_help_message("Vision-capable model for OCR")
        .prompt()?;

    let base_url = ocr.base_url.clone();
    ocr.base_url = Text::new("OCR API base URL")
        .with_default(base_url.as_str())
        .with_help_message("Provider API base URL")
        .prompt()?;

    Ok(())
}

fn configure_docx_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let docx = &mut tools.docx;

    docx.enable = Confirm::new("Enable DOCX conversion tool?")
        .with_default(docx.enable)
        .with_help_message("Convert DOCX documents (e.g. to PDF)")
        .prompt()?;

    Ok(())
}

fn configure_image_generation_tool(tools: &mut ToolsConfig) -> Result<(), CliError> {
    let image_generation = &mut tools.image_generation;

    image_generation.enable = Confirm::new("Enable image generation tool?")
        .with_default(image_generation.enable)
        .with_help_message("Generate images from a text prompt via an image generation API")
        .prompt()?;

    if !image_generation.enable {
        return Ok(());
    }

    let api_key = image_generation.api_key.clone();
    image_generation.api_key = Text::new("Image generation API key")
        .with_default(api_key.as_str())
        .with_help_message("Leave empty to use OPENROUTER_API_KEY at runtime")
        .prompt()?;

    let model = image_generation.model.clone();
    image_generation.model = Text::new("Image generation model")
        .with_default(model.as_str())
        .with_help_message("Image generation model identifier")
        .prompt()?;

    let base_url = image_generation.base_url.clone();
    image_generation.base_url = Text::new("Image generation API base URL")
        .with_default(base_url.as_str())
        .with_help_message("Provider API base URL")
        .prompt()?;

    let size = image_generation.size.clone();
    image_generation.size = Text::new("Default image size")
        .with_default(size.as_str())
        .with_help_message("Optional: a tier (e.g. '1K', '2K') or explicit pixels (e.g. '1024x1024'); leave empty to omit")
        .prompt()?;

    let quality = image_generation.quality.clone();
    image_generation.quality = Text::new("Default image quality")
        .with_default(quality.as_str())
        .with_help_message("Optional: 'auto', 'low', 'medium', or 'high'; leave empty to omit")
        .prompt()?;

    Ok(())
}

fn configure_mcp_servers(tools: &mut ToolsConfig) -> Result<(), CliError> {
    if !tools.mcp_servers.is_empty() {
        let names: Vec<&str> = tools.mcp_servers.keys().map(|s| s.as_str()).collect();
        println!("Current MCP servers: {}", names.join(", "));
    }

    let replace = Confirm::new("Configure MCP servers?")
        .with_default(tools.mcp_servers.is_empty())
        .with_help_message(
            "Adds named MCP server connections; existing entries are replaced if you continue",
        )
        .prompt()?;
    if !replace {
        return Ok(());
    }

    let mut servers = HashMap::new();
    loop {
        let add_more = Confirm::new("Add an MCP server?")
            .with_default(servers.is_empty())
            .with_help_message("y to add a server, n when finished")
            .prompt()?;
        if !add_more {
            break;
        }

        let name = Text::new("MCP server name")
            .with_help_message("Short key used in config, e.g. ems or filesystem")
            .prompt()?;
        let name = name.trim().to_string();
        if name.is_empty() {
            eprint_error("Server name cannot be empty");
            continue;
        }
        if servers.contains_key(&name) {
            eprint_error(format!("Server '{name}' already added"));
            continue;
        }

        let mut server = McpServerConfig::default();

        let transport = Select::new("Transport type", MCP_TRANSPORT_OPTIONS.to_vec())
            .with_help_message(
                "auto detects from command/url; or force stdio / sse / streamableHttp",
            )
            .prompt()?;
        server.transport_type = match transport {
            "stdio" => Some(McpTransportType::Stdio),
            "sse" => Some(McpTransportType::Sse),
            "streamableHttp" => Some(McpTransportType::StreamableHttp),
            _ => None,
        };

        match server.transport_type {
            Some(McpTransportType::Stdio) | None => {
                configure_mcp_stdio(&mut server)?;
                if server.transport_type.is_none() && server.command.is_empty() {
                    configure_mcp_http(&mut server)?;
                }
            }
            Some(McpTransportType::Sse) | Some(McpTransportType::StreamableHttp) => {
                configure_mcp_http(&mut server)?;
            }
        }

        server.tool_timeout = CustomType::<u32>::new("Tool timeout (seconds)")
            .with_default(server.tool_timeout)
            .with_help_message("Seconds before a tool call is cancelled (≥ 1)")
            .with_error_message("Please enter a positive integer")
            .with_validator(|v: &u32| {
                if *v >= 1 {
                    Ok(Validation::Valid)
                } else {
                    Ok(Validation::Invalid("Must be at least 1".into()))
                }
            })
            .prompt()?;

        let enabled_tools = Text::new("Enabled tools")
            .with_default("*")
            .with_help_message("Comma-separated tool names, or * for all")
            .prompt()?;
        server.enabled_tools = parse_csv_list(&enabled_tools);
        if server.enabled_tools.is_empty() {
            server.enabled_tools = vec!["*".to_string()];
        }

        servers.insert(name, server);
    }

    tools.mcp_servers = servers;
    Ok(())
}

fn configure_mcp_stdio(server: &mut McpServerConfig) -> Result<(), CliError> {
    server.command = Text::new("Command")
        .with_default(server.command.as_str())
        .with_help_message("Executable to run, e.g. npx or uvx — leave empty to skip stdio")
        .prompt()?;
    if server.command.trim().is_empty() {
        server.command.clear();
        return Ok(());
    }

    let args = Text::new("Arguments")
        .with_default(&server.args.join(","))
        .with_help_message(
            "Comma-separated args, e.g. -y,@modelcontextprotocol/server-filesystem,.",
        )
        .prompt()?;
    server.args = parse_csv_list(&args);

    loop {
        let add_env = Confirm::new("Add an environment variable?")
            .with_default(false)
            .prompt()?;
        if !add_env {
            break;
        }
        let key = Text::new("Env var name").prompt()?;
        let key = key.trim().to_string();
        if key.is_empty() {
            eprint_error("Env var name cannot be empty");
            continue;
        }
        let value = Text::new(&format!("Value for '{key}'")).prompt()?;
        server.env.insert(key, value);
    }

    Ok(())
}

fn configure_mcp_http(server: &mut McpServerConfig) -> Result<(), CliError> {
    server.url = Text::new("MCP server URL")
        .with_default(server.url.as_str())
        .with_help_message("e.g. https://example.com/mcp")
        .prompt()?;

    loop {
        let add_header = Confirm::new("Add an HTTP header?")
            .with_default(false)
            .prompt()?;
        if !add_header {
            break;
        }
        let header_name = Text::new("Header name")
            .with_help_message("e.g. Authorization")
            .prompt()?;
        let header_name = header_name.trim().to_string();
        if header_name.is_empty() {
            eprint_error("Header name cannot be empty");
            continue;
        }
        let value = Text::new(&format!("Value for '{header_name}'")).prompt()?;
        server.headers.insert(header_name, value);
    }

    Ok(())
}

fn configure_api(config: &mut Config) -> Result<(), CliError> {
    let api = &mut config.api;

    let current_host = api.host.clone();
    api.host = Text::new("API host")
        .with_default(current_host.as_str())
        .with_help_message("Bind address for the OpenAI-compatible API server (e.g. 127.0.0.1)")
        .prompt()?
        .trim()
        .to_string();

    api.port = CustomType::<u16>::new("API port")
        .with_default(api.port)
        .with_help_message("TCP port the API server listens on (1–65535)")
        .with_error_message("Please enter a port between 1 and 65535")
        .with_validator(|v: &u16| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Port must be at least 1".into()))
            }
        })
        .prompt()?;

    api.timeout = CustomType::<f64>::new("API request timeout (seconds)")
        .with_default(api.timeout)
        .with_help_message("Per-request timeout in seconds (default 120.0)")
        .with_error_message("Please enter a number ≥ 0")
        .with_validator(|v: &f64| {
            if *v >= 0.0 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Timeout must be ≥ 0".into()))
            }
        })
        .prompt()?;

    Ok(())
}

pub fn configure_gateway(config: &mut Config) -> Result<(), CliError> {
    let gateway = &mut config.gateway;

    let current_host = gateway.host.clone();
    gateway.host = Text::new("Gateway host")
        .with_default(current_host.as_str())
        .with_help_message("e.g. 0.0.0.0 for all interfaces, or 127.0.0.1 for local-only")
        .prompt()?
        .trim()
        .to_string();

    gateway.port = CustomType::<u16>::new("Gateway port")
        .with_default(gateway.port)
        .with_help_message("TCP port the gateway listens on (1–65535)")
        .with_error_message("Please enter a port between 1 and 65535")
        .with_validator(|v: &u16| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Port must be at least 1".into()))
            }
        })
        .prompt()?;

    let heartbeat = &mut gateway.heartbeat;

    heartbeat.enabled = Confirm::new("Enable heartbeat service?")
        .with_default(heartbeat.enabled)
        .with_help_message("Periodic keep-alive / status checks while the gateway is running")
        .prompt()?;

    heartbeat.interval_s = CustomType::<u64>::new("Heartbeat interval (seconds)")
        .with_default(heartbeat.interval_s)
        .with_help_message("Seconds between heartbeats (default 1800 = 30 minutes)")
        .with_error_message("Please enter an integer ≥ 1")
        .with_validator(|v: &u64| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    heartbeat.keep_recent_messages = CustomType::<u32>::new("Heartbeat keep recent messages")
        .with_default(heartbeat.keep_recent_messages)
        .with_help_message("Number of recent messages retained for heartbeat context (≥ 1)")
        .with_error_message("Please enter an integer ≥ 1")
        .with_validator(|v: &u32| {
            if *v >= 1 {
                Ok(Validation::Valid)
            } else {
                Ok(Validation::Invalid("Must be at least 1".into()))
            }
        })
        .prompt()?;

    Ok(())
}

fn view_configuration_summary(config: &Config) -> Result<(), CliError> {
    fn pretty(value: &impl serde::Serialize) -> Result<String, CliError> {
        serde_json::to_string_pretty(value).map_err(|e| {
            CliError::Inquire(inquire::InquireError::InvalidConfiguration(e.to_string()))
        })
    }

    println!("Configuration Summary:");
    println!("LLM Provider:\n{}", pretty(&config.providers)?);
    println!("Chat Channels:\n{}", pretty(&config.channels)?);
    println!("Agent Settings:\n{}", pretty(&config.agents)?);
    println!("Model Presets:\n{}", pretty(&config.model_presets)?);
    println!("API:\n{}", pretty(&config.api)?);
    println!("Gateway:\n{}", pretty(&config.gateway)?);
    println!("Tools:\n{}", pretty(&config.tools)?);
    println!("Subagent:\n{}", pretty(&config.subagent)?);
    Ok(())
}

fn configure_subagent(config: &mut Config) -> Result<(), CliError> {
    let subagent = &mut config.subagent;
    subagent.fail_on_tool_error = Confirm::new("Fail the subagent if a tool call fails?")
        .with_default(subagent.fail_on_tool_error)
        .with_help_message(
            "If enabled, a failed tool call aborts the subagent run instead of continuing",
        )
        .prompt()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_menu_offers_dream_skills_and_consolidator_after_agent_settings() {
        let agent_settings_index = WIZARD_OPTIONS
            .iter()
            .position(|option| *option == AGENT_SETTINGS)
            .unwrap();
        assert_eq!(
            WIZARD_OPTIONS[agent_settings_index + 1..agent_settings_index + 4],
            [DREAM, SKILLS, CONSOLIDATOR]
        );
    }

    #[test]
    fn every_offered_role_choice_parses() {
        for choice in USER_ROLE_CHOICES {
            assert!(choice.parse::<UserRole>().is_ok(), "{choice}");
        }
    }

    #[test]
    fn expand_and_absolutize_keeps_absolute_paths() {
        let absolute = std::env::temp_dir().join("rust-bot-abs");
        assert_eq!(expand_and_absolutize(&absolute), absolute);
    }

    #[test]
    fn expand_and_absolutize_anchors_relative_paths_to_current_dir() {
        let resolved = expand_and_absolutize(std::path::Path::new("./.rust-bot/workspace"));
        assert!(resolved.is_absolute());
        assert!(
            resolved.ends_with(".rust-bot/workspace") || resolved.ends_with(r".rust-bot\workspace")
        );
    }

    #[test]
    fn expand_and_absolutize_removes_current_dir_segments() {
        let resolved = expand_and_absolutize(std::path::Path::new("./.rust-bot/config.json"));
        assert!(
            !resolved
                .components()
                .any(|component| component == std::path::Component::CurDir)
        );
    }

    #[test]
    fn workspace_override_is_stored_as_absolute_path() {
        let config = apply_workspace_override(Config::default(), PathBuf::from("./ws"));
        assert!(std::path::Path::new(&config.agents.workspace).is_absolute());
    }

    #[test]
    fn container_instance_writes_keys_and_users_on_the_host_but_records_data_paths() {
        let host_dir = tempfile::tempdir().unwrap();
        let layout = InstanceLayout::container(host_dir.path(), "/data");
        let mut config = Config::default();
        config.rebase_default_paths_with(|parts| layout.config_path(parts));

        let keys = run_generate_keypair_with_config(
            &mut config,
            &layout,
            layout.host_path(&["credentials"]),
            false,
        )
        .unwrap();
        assert!(keys.private_key_path.is_file());
        assert_eq!(
            config.api.jwt.private_key_path,
            "/data/credentials/private_key.pem"
        );
        assert_eq!(
            config.api.jwt.public_key_path,
            "/data/credentials/public_key.pem"
        );

        // The token is minted with the host key: `/data/...` does not exist on this machine.
        let websocket = WebSocketConfig::default();
        register_first_web_ui_user(
            &mut config,
            &layout,
            &websocket,
            &keys.private_key_path,
            WebUiUser {
                email: "admin@example.com".to_string(),
                password: "correct horse".to_string(),
                role: UserRole::Admin,
            },
        )
        .unwrap();

        assert_eq!(config.api.users_file, "/data/users.json");
        let users = std::fs::read_to_string(layout.host_path(&["users.json"])).unwrap();
        assert!(users.contains("admin@example.com"), "{users}");
        assert!(
            !users.contains("correct horse"),
            "the password must be hashed"
        );
    }

    #[test]
    fn native_instance_records_the_host_paths_it_wrote() {
        let host_dir = tempfile::tempdir().unwrap();
        let layout = InstanceLayout::native(host_dir.path());
        let mut config = Config::default();

        let keys = run_generate_keypair_with_config(
            &mut config,
            &layout,
            layout.host_path(&["credentials"]),
            false,
        )
        .unwrap();

        assert_eq!(
            config.api.jwt.private_key_path,
            crate::cli::commands::path_for_config(keys.private_key_path)
                .display()
                .to_string()
        );
    }

    #[test]
    fn interactive_web_ui_options_fix_nothing() {
        let options = WebUiOptions::interactive(true);
        assert_eq!(options.fixed_bind_host, None);
        assert_eq!(options.fixed_port, None);
        assert!(!options.force_jwt);
        assert!(options.jwt_default);
        assert!(!options.force_login);
        assert!(!options.replace_existing_keys);
    }

    #[test]
    fn provider_config_slot_maps_credentialed_providers() {
        for provider in [
            PROVIDER_OPENROUTER,
            PROVIDER_ANTHROPIC,
            PROVIDER_TOGETHER,
            PROVIDER_OPENAI,
        ] {
            assert_eq!(provider_config_slot(provider), Some(provider));
        }
        assert_eq!(provider_config_slot("not-a-provider"), None);
    }

    #[test]
    fn provider_config_mut_points_at_the_slot_of_the_choice() {
        let mut config = Config::default();
        provider_config_mut(&mut config, PROVIDER_REQUESTY)
            .unwrap()
            .api_key = "custom-key".to_string();
        provider_config_mut(&mut config, PROVIDER_OPENAI)
            .unwrap()
            .api_key = "openai-key".to_string();
        assert_eq!(config.providers.custom.api_key, "custom-key");
        assert_eq!(config.providers.openai.api_key, "openai-key");
        assert!(provider_config_mut(&mut config, "not-a-provider").is_none());
    }

    #[test]
    fn provider_back_end_choices_start_with_automatic_and_map_back() {
        let choices = provider_back_end_choices();
        assert_eq!(choices.len(), ProviderBackend::ALL.len() + 1);
        assert!(choices[0].starts_with("automatic"));
        assert_eq!(provider_back_end_for_choice(0), None);
        assert_eq!(provider_back_end_choice_index(None), 0);
        for (index, backend) in ProviderBackend::ALL.into_iter().enumerate() {
            assert!(choices[index + 1].starts_with(backend.config_name()));
            assert_eq!(provider_back_end_for_choice(index + 1), Some(backend));
            assert_eq!(provider_back_end_choice_index(Some(backend)), index + 1);
        }
        assert_eq!(provider_back_end_for_choice(choices.len()), None);
    }

    #[test]
    fn openai_defaults_to_the_direct_api_endpoint() {
        assert_eq!(
            default_endpoint(PROVIDER_OPENAI),
            OpenAICompatProvider::DEFAULT_API_BASE
        );
        assert_eq!(default_endpoint(PROVIDER_TOGETHER), TOGETHER_API_BASE);
        assert_eq!(default_endpoint("unknown"), "");
    }
}
