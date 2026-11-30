//! The Bot registry: manifests and settings read from the bots root.
//!
//! The directory is the registry. A Bot is a folder `<root>/<name>/` holding
//! `bot.json`; Bots are found by scanning, so there is no index to keep in step
//! with the folders (the same approach as [`crate::agent::acp::store`]).

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::acp::store::{StoreError, validate_agent_name};
use crate::utils::fs::write_atomic;

/// A Bot's manifest file inside its folder.
pub const MANIFEST_FILE: &str = "bot.json";
/// Supervisor settings file in the bots root.
pub const SETTINGS_FILE: &str = "supervisor.json";
/// The rust-bot instance folder inside a Bot's folder.
pub const INSTANCE_DIR: &str = ".rust-bot";
/// Folder of soft-deleted Bots in the bots root.
pub const TRASH_DIR: &str = ".trash";
/// Folder of approved templates in the bots root.
pub const TEMPLATES_DIR: &str = "templates";
/// Folder of the shared JWT key pair in the bots root.
pub const CREDENTIALS_DIR: &str = "credentials";
/// Shared login registry in the bots root.
pub const USERS_FILE: &str = "users.json";
/// Lock file held while a lifecycle operation changes the bots root.
pub const LOCK_FILE: &str = ".bots.lock";

/// Default port of the supervisor itself.
pub const DEFAULT_SUPERVISOR_PORT: u16 = 18790;
/// Default limit on the number of Bots.
pub const DEFAULT_MAX_BOTS: usize = 10;
/// Default first port tried for a new Bot.
pub const DEFAULT_FIRST_BOT_PORT: u16 = 18800;

/// Folder names in the bots root that can never be Bot names.
const RESERVED_NAMES: [&str; 2] = [TEMPLATES_DIR, CREDENTIALS_DIR];

/// Who a Bot is and where its gateway listens. Stored as `<root>/<name>/bot.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotManifest {
    /// Folder name and the name used in URLs (`/bots/<name>/`).
    pub name: String,
    /// Display name shown in the roster.
    pub title: String,
    /// What the Bot is for, shown in the roster.
    #[serde(default)]
    pub description: String,
    /// Loopback port of the Bot's gateway.
    pub port: u16,
    /// Whether the supervisor runs the Bot.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// RFC 3339 creation time.
    #[serde(default)]
    pub created_at: String,
}

fn enabled_by_default() -> bool {
    true
}

/// Supervisor settings, `<root>/supervisor.json`. Every field is optional on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SupervisorSettings {
    /// Port the supervisor listens on.
    pub port: u16,
    /// Most Bots the root may hold.
    pub max_bots: usize,
    /// First port tried when a new Bot gets a port automatically.
    pub first_bot_port: u16,
}

impl Default for SupervisorSettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_SUPERVISOR_PORT,
            max_bots: DEFAULT_MAX_BOTS,
            first_bot_port: DEFAULT_FIRST_BOT_PORT,
        }
    }
}

/// Why the registry could not answer.
#[derive(Debug)]
pub enum RegistryError {
    /// The name cannot be a Bot name.
    InvalidName(String),
    /// No Bot with that name.
    NotFound(String),
    /// A file exists but cannot be parsed.
    Damaged(String),
    Io(io::Error),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::InvalidName(message) => write!(f, "invalid Bot name {message}"),
            RegistryError::NotFound(name) => write!(f, "no Bot named '{name}'"),
            RegistryError::Damaged(message) => write!(f, "{message}"),
            RegistryError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<io::Error> for RegistryError {
    fn from(error: io::Error) -> Self {
        RegistryError::Io(error)
    }
}

/// Check a Bot name. It becomes a folder name and a URL path segment, so it
/// follows the child-agent name rules (lowercase letters, digits, `-`, `_`)
/// and must not collide with the bots root's own folders.
pub fn validate_bot_name(name: &str) -> Result<(), RegistryError> {
    validate_agent_name(name).map_err(|error| match error {
        StoreError::InvalidName(message) => RegistryError::InvalidName(message),
        other => RegistryError::InvalidName(other.to_string()),
    })?;
    if RESERVED_NAMES.contains(&name) {
        return Err(RegistryError::InvalidName(format!(
            "'{name}': it is reserved for the bots root's own '{name}' folder"
        )));
    }
    Ok(())
}

/// Paths and reads of one bots root.
#[derive(Debug, Clone)]
pub struct BotStore {
    root: PathBuf,
}

impl BotStore {
    /// A store over `root`, made absolute so every path handed to a child
    /// process is independent of the working directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            root: std::path::absolute(&root).unwrap_or(root),
        }
    }

    /// The bots root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A Bot's folder.
    pub fn bot_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// A Bot's manifest.
    pub fn manifest_path(&self, name: &str) -> PathBuf {
        self.bot_dir(name).join(MANIFEST_FILE)
    }

    /// A Bot's rust-bot instance folder.
    pub fn instance_dir(&self, name: &str) -> PathBuf {
        self.bot_dir(name).join(INSTANCE_DIR)
    }

    /// A Bot's gateway config.
    pub fn config_path(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("config.json")
    }

    /// The log file a Bot's gateway writes to.
    pub fn log_path(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("logs").join("rust-bot.log")
    }

    /// Folder of the shared JWT key pair.
    pub fn credentials_dir(&self) -> PathBuf {
        self.root.join(CREDENTIALS_DIR)
    }

    /// Shared private key, used to mint tokens.
    pub fn private_key_path(&self) -> PathBuf {
        self.credentials_dir().join("private_key.pem")
    }

    /// Shared public key, used by every Bot and the supervisor to check tokens.
    pub fn public_key_path(&self) -> PathBuf {
        self.credentials_dir().join("public_key.pem")
    }

    /// Shared login registry.
    pub fn users_file(&self) -> PathBuf {
        self.root.join(USERS_FILE)
    }

    /// An approved template.
    pub fn template_path(&self, template: &str) -> PathBuf {
        self.root
            .join(TEMPLATES_DIR)
            .join(format!("{template}.json"))
    }

    /// Folder of soft-deleted Bots.
    pub fn trash_dir(&self) -> PathBuf {
        self.root.join(TRASH_DIR)
    }

    /// Lock file for lifecycle operations.
    pub fn lock_path(&self) -> PathBuf {
        self.root.join(LOCK_FILE)
    }

    /// The supervisor settings; defaults when `supervisor.json` is missing.
    pub fn settings(&self) -> Result<SupervisorSettings, RegistryError> {
        let path = self.root.join(SETTINGS_FILE);
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| RegistryError::Damaged(format!("{} is damaged: {e}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(SupervisorSettings::default())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// One Bot's manifest.
    pub fn get(&self, name: &str) -> Result<BotManifest, RegistryError> {
        validate_bot_name(name)?;
        let path = self.manifest_path(name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RegistryError::NotFound(name.to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        serde_json::from_str(&text).map_err(|e| {
            RegistryError::Damaged(format!("Bot '{name}' has a damaged {MANIFEST_FILE}: {e}"))
        })
    }

    /// Every Bot, sorted by name. Folders that are not Bots (no manifest,
    /// not a valid name, the root's own folders) are skipped; damaged
    /// manifests are skipped and logged.
    pub fn list(&self) -> Vec<BotManifest> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut manifests: Vec<BotManifest> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if validate_bot_name(&name).is_err() {
                    return None;
                }
                match self.get(&name) {
                    Ok(manifest) => Some(manifest),
                    Err(RegistryError::NotFound(_)) => None,
                    Err(error) => {
                        log::warn!("skipping Bot folder '{name}': {error}");
                        None
                    }
                }
            })
            .collect();
        manifests.sort_by(|a, b| a.name.cmp(&b.name));
        manifests
    }

    /// Write a manifest atomically.
    pub fn write_manifest(&self, manifest: &BotManifest) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
        write_atomic(&self.manifest_path(&manifest.name), &bytes)
    }
}

/// `true` when nothing listens on `127.0.0.1:<port>`.
pub fn port_is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The first port from `first` upwards that is neither `taken` nor in use
/// according to `is_free`. `None` when every port is unavailable.
pub fn allocate_port(
    first: u16,
    taken: &BTreeSet<u16>,
    is_free: impl Fn(u16) -> bool,
) -> Option<u16> {
    (first..=u16::MAX).find(|port| !taken.contains(port) && is_free(*port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(name: &str, port: u16) -> BotManifest {
        BotManifest {
            name: name.to_string(),
            title: name.to_uppercase(),
            description: String::new(),
            port,
            enabled: true,
            created_at: String::new(),
        }
    }

    #[test]
    fn written_manifests_are_listed_sorted_by_name() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        for (name, port) in [("beta", 18802), ("alpha", 18801)] {
            fs::create_dir_all(store.bot_dir(name)).unwrap();
            store.write_manifest(&manifest(name, port)).unwrap();
        }
        let names: Vec<String> = store.list().into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(store.get("alpha").unwrap().port, 18801);
    }

    #[test]
    fn folders_that_are_not_bots_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        fs::create_dir_all(store.credentials_dir()).unwrap();
        fs::create_dir_all(store.trash_dir().join("old-1")).unwrap();
        fs::create_dir_all(store.bot_dir("no-manifest")).unwrap();
        fs::create_dir_all(store.bot_dir("damaged")).unwrap();
        fs::write(store.manifest_path("damaged"), "{not json").unwrap();
        fs::create_dir_all(store.bot_dir("good")).unwrap();
        store.write_manifest(&manifest("good", 18800)).unwrap();

        let names: Vec<String> = store.list().into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["good"]);
        assert!(matches!(
            store.get("damaged"),
            Err(RegistryError::Damaged(_))
        ));
        assert!(matches!(
            store.get("no-manifest"),
            Err(RegistryError::NotFound(_))
        ));
    }

    #[test]
    fn a_manifest_without_enabled_is_enabled() {
        let parsed: BotManifest =
            serde_json::from_str(r#"{"name":"a","title":"A","port":18800}"#).unwrap();
        assert!(parsed.enabled);
    }

    #[test]
    fn missing_settings_file_gives_defaults_and_a_partial_file_fills_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        assert_eq!(store.settings().unwrap(), SupervisorSettings::default());
        fs::write(root.path().join(SETTINGS_FILE), r#"{"maxBots": 3}"#).unwrap();
        let settings = store.settings().unwrap();
        assert_eq!(settings.max_bots, 3);
        assert_eq!(settings.port, DEFAULT_SUPERVISOR_PORT);
    }

    #[test]
    fn bot_names_follow_the_agent_rules_and_avoid_root_folders() {
        assert!(validate_bot_name("research-bot_2").is_ok());
        for bad in [
            "",
            "Alpha",
            "../x",
            ".trash",
            "a b",
            "templates",
            "credentials",
        ] {
            assert!(validate_bot_name(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn allocate_port_skips_taken_and_busy_ports() {
        let taken = BTreeSet::from([18800, 18801]);
        let busy = |port: u16| port != 18802;
        assert_eq!(allocate_port(18800, &taken, busy), Some(18803));
    }

    #[test]
    fn allocate_port_gives_up_when_nothing_is_free() {
        assert_eq!(allocate_port(u16::MAX, &BTreeSet::new(), |_| false), None);
    }
}
