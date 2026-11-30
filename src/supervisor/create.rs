//! Turning a template config into a Bot's own config.
//!
//! A template is any rust-bot `config.json`. The Bot gets a copy with its own
//! paths, its own port, only the `websocket` channel switched on (a copied
//! email or WhatsApp channel would answer every message twice) and JWT checked
//! against the shared key pair, so one login works on every Bot.
//!
//! The template is read as JSON and parsed with serde only: the loader's
//! `${VAR}` expansion is not applied, so secrets stay as placeholders in the
//! Bot's file instead of being copied into it.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::channels::websocket::config_file::validate_config_text;
use crate::channels::websocket::types::{DEFAULT_AUD, WebSocketConfig};
use crate::config::schema::{Config, JwtConfig};
use crate::security::jwt::generate_jwt_keypair;
use crate::supervisor::registry::{BotStore, validate_bot_name};

/// Name of the WebSocket channel entry in `channels`.
const WEBSOCKET_CHANNEL: &str = "websocket";
/// Issuer of every token in a bots root: the gateway login, the supervisor and
/// each Bot must agree on it.
pub const TOKEN_ISSUER: &str = "rust-bot";
/// Every Bot binds its gateway to loopback; only the supervisor is reachable.
const LOOPBACK: &str = "127.0.0.1";

/// Where a new Bot's config comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSource {
    /// A fresh default config. A provider and model still have to be set
    /// before the Bot can answer.
    Default,
    /// `<root>/templates/<name>.json`. The only kind the HTTP API accepts.
    Named(String),
    /// Any config file on this machine. CLI only.
    File(PathBuf),
}

/// What [`bot_config_from_template`] points the new config at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotConfigTarget {
    /// The Bot's instance folder (`<root>/<name>/.rust-bot`).
    pub instance_dir: PathBuf,
    /// Loopback port of the Bot's gateway.
    pub port: u16,
    /// Shared private key.
    pub private_key_path: PathBuf,
    /// Shared public key.
    pub public_key_path: PathBuf,
    /// Shared login registry.
    pub users_file: PathBuf,
    /// Switch off every MCP server copied from the template.
    pub minimal: bool,
}

/// Why a template could not become a Bot config.
#[derive(Debug)]
pub enum TemplateError {
    /// The named template does not exist (or the name is not valid).
    Unknown(String),
    /// The template is not a usable config.
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateError::Unknown(name) => write!(f, "unknown template '{name}'"),
            TemplateError::Invalid(message) => write!(f, "unusable template: {message}"),
            TemplateError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TemplateError {}

/// Read a template as raw JSON. Also returns the folder the template lives in,
/// so paths inside it that point at that folder can be moved to the new Bot.
pub fn load_template(
    store: &BotStore,
    source: &TemplateSource,
) -> Result<(Value, Option<PathBuf>), TemplateError> {
    let path = match source {
        TemplateSource::Default => {
            let value = serde_json::to_value(Config::default())
                .map_err(|e| TemplateError::Invalid(e.to_string()))?;
            return Ok((value, None));
        }
        TemplateSource::Named(name) => {
            validate_bot_name(name).map_err(|_| TemplateError::Unknown(name.clone()))?;
            let path = store.template_path(name);
            if !path.is_file() {
                return Err(TemplateError::Unknown(name.clone()));
            }
            path
        }
        TemplateSource::File(path) => path.clone(),
    };
    let text = fs::read_to_string(&path).map_err(TemplateError::Io)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| TemplateError::Invalid(format!("{}: {e}", path.display())))?;
    Ok((value, path.parent().map(Path::to_path_buf)))
}

/// Build a Bot's config from `template`.
///
/// Strings that point into `template_dir` are moved to the Bot's instance
/// folder first; then every instance path, the gateway binding, the channels
/// and JWT are set explicitly, whatever the template said. The result is
/// checked with the same validation the WebUI config editor uses.
pub fn bot_config_from_template(
    mut template: Value,
    template_dir: Option<&Path>,
    target: &BotConfigTarget,
) -> Result<Value, TemplateError> {
    if let Some(dir) = template_dir {
        replace_in_strings(
            &mut template,
            &dir.display().to_string(),
            &target.instance_dir.display().to_string(),
        );
    }
    let mut config: Config =
        serde_json::from_value(template).map_err(|e| TemplateError::Invalid(e.to_string()))?;

    point_paths_at_bot(&mut config, target);
    config.gateway.host = LOOPBACK.to_string();
    config.gateway.port = target.port;
    keep_only_websocket_channel(&mut config, target)?;
    if target.minimal {
        for server in config.tools.mcp_servers.values_mut() {
            server.enabled = false;
        }
    }

    let value = serde_json::to_value(&config).map_err(|e| TemplateError::Invalid(e.to_string()))?;
    let text = serde_json::to_string(&value).map_err(|e| TemplateError::Invalid(e.to_string()))?;
    validate_config_text(&text).map_err(TemplateError::Invalid)?;
    Ok(value)
}

/// Create the shared JWT key pair once. Existing keys are kept.
pub fn ensure_shared_credentials(store: &BotStore) -> io::Result<()> {
    if store.private_key_path().is_file() && store.public_key_path().is_file() {
        return Ok(());
    }
    generate_jwt_keypair(store.credentials_dir(), false)
        .map(|_| ())
        .map_err(|e| io::Error::other(e.to_string()))
}

/// Set every per-instance path to the Bot's folder, and the key pair and
/// users file to the shared ones in the bots root.
fn point_paths_at_bot(config: &mut Config, target: &BotConfigTarget) {
    let in_instance = |parts: &[&str]| {
        parts
            .iter()
            .fold(target.instance_dir.clone(), |path, part| path.join(part))
            .display()
            .to_string()
    };
    config.agents.workspace = in_instance(&["workspace"]);
    config.tools.mcp_presets_path = in_instance(&["mcp_presets.json"]);
    config.tools.gmail.client_secret_path = in_instance(&["credentials", "client_secret.json"]);
    config.tools.gmail.token_cache_path = in_instance(&["credentials", "token_cache.json"]);
    config.api.users_file = target.users_file.display().to_string();
    config.api.jwt.private_key_path = target.private_key_path.display().to_string();
    config.api.jwt.public_key_path = target.public_key_path.display().to_string();
    config.api.jwt.iss = TOKEN_ISSUER.to_string();
}

/// Switch off every channel but `websocket`, and set `websocket` up for the
/// supervisor: loopback, the Bot's port, login required, shared keys.
fn keep_only_websocket_channel(
    config: &mut Config,
    target: &BotConfigTarget,
) -> Result<(), TemplateError> {
    for (name, channel) in config.channels.extra.iter_mut() {
        if name != WEBSOCKET_CHANNEL
            && let Some(object) = channel.as_object_mut()
        {
            object.insert("enabled".to_string(), Value::Bool(false));
        }
    }
    let mut websocket: WebSocketConfig = match config.channels.extra.get(WEBSOCKET_CHANNEL) {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| TemplateError::Invalid(format!("channels.websocket: {e}")))?,
        None => WebSocketConfig::default(),
    };
    websocket.enabled = true;
    websocket.host = LOOPBACK.to_string();
    websocket.port = target.port;
    websocket.path = DEFAULT_AUD.to_string();
    websocket.require_auth = true;
    // `aud` must be set: a gateway with an empty audience would also accept
    // supervisor-admin tokens, whose audience is `/supervisor`.
    websocket.jwt = JwtConfig {
        enabled: true,
        private_key_path: target.private_key_path.display().to_string(),
        public_key_path: target.public_key_path.display().to_string(),
        iss: TOKEN_ISSUER.to_string(),
        aud: DEFAULT_AUD.to_string(),
    };
    let value =
        serde_json::to_value(&websocket).map_err(|e| TemplateError::Invalid(e.to_string()))?;
    config
        .channels
        .extra
        .insert(WEBSOCKET_CHANNEL.to_string(), value);
    // An empty list makes the gateway refuse to start; login still guards access.
    if config.channels.allow_from.is_empty() {
        config.channels.allow_from = vec!["*".to_string()];
    }
    Ok(())
}

/// Replace `from` with `to` inside every string of `value`.
fn replace_in_strings(value: &mut Value, from: &str, to: &str) {
    if from.is_empty() {
        return;
    }
    match value {
        Value::String(text) if text.contains(from) => *text = text.replace(from, to),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_in_strings(item, from, to)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| replace_in_strings(item, from, to)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(root: &Path) -> BotConfigTarget {
        BotConfigTarget {
            instance_dir: root.join("alpha").join(".rust-bot"),
            port: 18811,
            private_key_path: root.join("credentials").join("private_key.pem"),
            public_key_path: root.join("credentials").join("public_key.pem"),
            users_file: root.join("users.json"),
            minimal: false,
        }
    }

    /// A template shaped like a real instance: its own paths, an email
    /// channel, a websocket channel on another port, an MCP server and an
    /// API key placeholder.
    fn instance_template(dir: &Path) -> Value {
        let d = dir.display().to_string();
        json!({
            "agents": {"workspace": format!("{d}/workspace"), "model": "m", "provider": "custom"},
            "providers": {"custom": {"apiKey": "${CUSTOM_API_KEY}", "apiBase": "https://example.test/v1"}},
            "channels": {
                "allowFrom": ["*"],
                "email": {"enabled": true, "imapHost": "imap.example.test"},
                "websocket": {"enabled": true, "host": "0.0.0.0", "port": 18796, "path": "/ws",
                              "jwt": {"enabled": true, "privateKeyPath": format!("{d}/credentials/private_key.pem"),
                                      "publicKeyPath": format!("{d}/credentials/public_key.pem"),
                                      "iss": "rust-bot", "aud": "/ws"}}
            },
            "gateway": {"host": "0.0.0.0", "port": 18796},
            "tools": {"mcpServers": {"docs": {"enabled": true, "transportType": "sse", "url": "https://mcp.example.test"}}}
        })
    }

    fn convert(template: Value, template_dir: Option<&Path>, target: &BotConfigTarget) -> Config {
        let value = bot_config_from_template(template, template_dir, target).unwrap();
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_bot_config_uses_its_own_folder_port_and_the_shared_keys() {
        let root = tempfile::tempdir().unwrap();
        let template_dir = root.path().join("source");
        let target = target(root.path());
        let config = convert(
            instance_template(&template_dir),
            Some(&template_dir),
            &target,
        );

        assert_eq!(
            config.agents.workspace,
            target.instance_dir.join("workspace").display().to_string()
        );
        assert_eq!(config.gateway.host, "127.0.0.1");
        assert_eq!(config.gateway.port, 18811);
        assert_eq!(
            config.api.users_file,
            target.users_file.display().to_string()
        );
        let websocket: WebSocketConfig =
            serde_json::from_value(config.channels.extra["websocket"].clone()).unwrap();
        assert_eq!(
            (websocket.host.as_str(), websocket.port),
            ("127.0.0.1", 18811)
        );
        assert!(websocket.require_auth && websocket.jwt.enabled);
        assert_eq!(websocket.jwt.aud, "/ws");
        assert_eq!(
            websocket.jwt.public_key_path,
            target.public_key_path.display().to_string()
        );
    }

    #[test]
    fn only_the_websocket_channel_stays_enabled() {
        let root = tempfile::tempdir().unwrap();
        let config = convert(instance_template(root.path()), None, &target(root.path()));
        assert_eq!(config.channels.extra["email"]["enabled"], json!(false));
        assert_eq!(config.channels.extra["websocket"]["enabled"], json!(true));
    }

    #[test]
    fn secrets_stay_placeholders() {
        let root = tempfile::tempdir().unwrap();
        let value =
            bot_config_from_template(instance_template(root.path()), None, &target(root.path()))
                .unwrap();
        assert!(value.to_string().contains("${CUSTOM_API_KEY}"));
    }

    #[test]
    fn minimal_switches_off_mcp_servers_and_the_default_keeps_them() {
        let root = tempfile::tempdir().unwrap();
        let kept = convert(instance_template(root.path()), None, &target(root.path()));
        assert!(kept.tools.mcp_servers["docs"].enabled);
        let minimal_target = BotConfigTarget {
            minimal: true,
            ..target(root.path())
        };
        let minimal = convert(instance_template(root.path()), None, &minimal_target);
        assert!(!minimal.tools.mcp_servers["docs"].enabled);
    }

    #[test]
    fn the_default_template_gets_a_websocket_channel_and_an_allow_list() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        let (template, dir) = load_template(&store, &TemplateSource::Default).unwrap();
        assert!(dir.is_none());
        let config = convert(template, None, &target(root.path()));
        assert!(config.channels.extra.contains_key("websocket"));
        assert_eq!(config.channels.allow_from, ["*"]);
    }

    #[test]
    fn named_templates_come_only_from_the_templates_folder() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        assert!(matches!(
            load_template(&store, &TemplateSource::Named("missing".into())),
            Err(TemplateError::Unknown(_))
        ));
        assert!(matches!(
            load_template(&store, &TemplateSource::Named("../etc".into())),
            Err(TemplateError::Unknown(_))
        ));
        fs::create_dir_all(root.path().join("templates")).unwrap();
        fs::write(store.template_path("helper"), "{}").unwrap();
        let (value, dir) = load_template(&store, &TemplateSource::Named("helper".into())).unwrap();
        assert_eq!(value, json!({}));
        assert_eq!(dir.unwrap(), root.path().join("templates"));
    }

    #[test]
    fn shared_credentials_are_created_once() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        ensure_shared_credentials(&store).unwrap();
        let first = fs::read(store.public_key_path()).unwrap();
        ensure_shared_credentials(&store).unwrap();
        assert_eq!(fs::read(store.public_key_path()).unwrap(), first);
    }
}
