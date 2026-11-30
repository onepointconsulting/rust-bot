//! Create, enable, disable and delete Bots.
//!
//! One implementation for the CLI (`rust-bot bots ...`) and the supervisor's
//! admin HTTP API. Every operation changes only the disk, under the bots-root
//! lock; a running supervisor notices the change on its next reconcile and
//! starts or stops processes to match.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::supervisor::create::{
    BotConfigTarget, TemplateError, TemplateSource, bot_config_from_template,
    ensure_shared_credentials, load_template,
};
use crate::supervisor::registry::{
    BotManifest, BotStore, RegistryError, allocate_port, port_is_free, validate_bot_name,
};
use crate::utils::fs::write_atomic;

/// How long an operation waits for another one to release the bots root.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How often a waiting operation retries the lock.
const LOCK_POLL: Duration = Duration::from_millis(50);

/// A request to create a Bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateBotRequest {
    pub name: String,
    /// Display name; the name when `None`.
    pub title: Option<String>,
    pub description: String,
    pub template: TemplateSource,
    /// A fixed port; the next free one from `firstBotPort` when `None`.
    pub port: Option<u16>,
    /// Switch off the template's MCP servers.
    pub minimal: bool,
}

/// Why a lifecycle operation was refused. Each kind maps to one HTTP status
/// (see [`crate::supervisor::server`]).
#[derive(Debug)]
pub enum LifecycleError {
    NotFound(String),
    AlreadyExists(String),
    InvalidName(String),
    /// Only a disabled Bot may be deleted.
    StillEnabled(String),
    /// The root already holds `maxBots` Bots.
    LimitReached(usize),
    UnknownTemplate(String),
    InvalidTemplate(String),
    /// The requested port is taken, or no port is free.
    PortUnavailable(String),
    /// Another operation held the bots root for too long.
    Busy,
    Io(io::Error),
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LifecycleError::NotFound(name) => write!(f, "no Bot named '{name}'"),
            LifecycleError::AlreadyExists(name) => write!(f, "a Bot named '{name}' already exists"),
            LifecycleError::InvalidName(message) => write!(f, "invalid Bot name {message}"),
            LifecycleError::StillEnabled(name) => {
                write!(f, "Bot '{name}' is enabled; disable it before deleting it")
            }
            LifecycleError::LimitReached(max) => {
                write!(f, "the bots root already holds the maximum of {max} Bots")
            }
            LifecycleError::UnknownTemplate(name) => write!(f, "unknown template '{name}'"),
            LifecycleError::InvalidTemplate(message) => write!(f, "{message}"),
            LifecycleError::PortUnavailable(message) => write!(f, "{message}"),
            LifecycleError::Busy => write!(f, "another Bot operation is in progress; try again"),
            LifecycleError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LifecycleError {}

impl From<io::Error> for LifecycleError {
    fn from(error: io::Error) -> Self {
        LifecycleError::Io(error)
    }
}

impl From<RegistryError> for LifecycleError {
    fn from(error: RegistryError) -> Self {
        match error {
            RegistryError::InvalidName(message) => LifecycleError::InvalidName(message),
            RegistryError::NotFound(name) => LifecycleError::NotFound(name),
            RegistryError::Damaged(message) => LifecycleError::Io(io::Error::other(message)),
            RegistryError::Io(error) => LifecycleError::Io(error),
        }
    }
}

impl From<TemplateError> for LifecycleError {
    fn from(error: TemplateError) -> Self {
        match error {
            TemplateError::Unknown(name) => LifecycleError::UnknownTemplate(name),
            TemplateError::Invalid(message) => LifecycleError::InvalidTemplate(message),
            TemplateError::Io(error) => LifecycleError::Io(error),
        }
    }
}

/// Exclusive hold on the bots root for one lifecycle operation. Released on
/// drop, or by the operating system if the process dies.
pub struct RootLock(File);

impl RootLock {
    /// Take the lock, waiting up to `wait` for another operation to finish.
    pub fn acquire(store: &BotStore, wait: Duration) -> Result<Self, LifecycleError> {
        fs::create_dir_all(store.root())?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(store.lock_path())?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) if started.elapsed() >= wait => {
                    return Err(LifecycleError::Busy);
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_POLL),
            }
        }
    }
}

impl Drop for RootLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Create a Bot: its folder, its config from the template and its manifest.
/// New Bots are enabled. A failure part-way removes the half-built folder.
pub fn create(store: &BotStore, request: &CreateBotRequest) -> Result<BotManifest, LifecycleError> {
    validate_bot_name(&request.name)?;
    let _lock = RootLock::acquire(store, LOCK_WAIT)?;
    let settings = store.settings()?;
    let existing = store.list();
    if existing.len() >= settings.max_bots {
        return Err(LifecycleError::LimitReached(settings.max_bots));
    }
    let port = choose_port(
        request.port,
        &existing,
        settings.port,
        settings.first_bot_port,
    )?;

    let bot_dir = store.bot_dir(&request.name);
    match fs::create_dir(&bot_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(LifecycleError::AlreadyExists(request.name.clone()));
        }
        Err(error) => return Err(error.into()),
    }
    let result = write_new_bot(store, request, port);
    if result.is_err() {
        let _ = fs::remove_dir_all(&bot_dir);
    }
    result
}

/// Enable or disable a Bot.
pub fn set_enabled(
    store: &BotStore,
    name: &str,
    enabled: bool,
) -> Result<BotManifest, LifecycleError> {
    let _lock = RootLock::acquire(store, LOCK_WAIT)?;
    let mut manifest = store.get(name)?;
    if manifest.enabled != enabled {
        manifest.enabled = enabled;
        store.write_manifest(&manifest)?;
    }
    Ok(manifest)
}

/// Soft-delete a disabled Bot: move its folder to `<root>/.trash/<name>-<time>/`.
/// Returns where it went. Fails while the Bot is enabled; on Windows it also
/// fails while the Bot's process still has files open.
pub fn delete(store: &BotStore, name: &str) -> Result<PathBuf, LifecycleError> {
    let _lock = RootLock::acquire(store, LOCK_WAIT)?;
    let manifest = store.get(name)?;
    if manifest.enabled {
        return Err(LifecycleError::StillEnabled(name.to_string()));
    }
    fs::create_dir_all(store.trash_dir())?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let destination = store.trash_dir().join(format!("{name}-{stamp}"));
    fs::rename(store.bot_dir(name), &destination)?;
    Ok(destination)
}

/// Write the config and manifest of a Bot whose folder was just created.
fn write_new_bot(
    store: &BotStore,
    request: &CreateBotRequest,
    port: u16,
) -> Result<BotManifest, LifecycleError> {
    ensure_shared_credentials(store)?;
    let (template, template_dir) = load_template(store, &request.template)?;
    let target = BotConfigTarget {
        instance_dir: store.instance_dir(&request.name),
        port,
        private_key_path: store.private_key_path(),
        public_key_path: store.public_key_path(),
        users_file: store.users_file(),
        minimal: request.minimal,
    };
    let config = bot_config_from_template(template, template_dir.as_deref(), &target)?;
    let text = serde_json::to_vec_pretty(&config).map_err(io::Error::other)?;
    fs::create_dir_all(store.instance_dir(&request.name))?;
    write_atomic(&store.config_path(&request.name), &text)?;

    let manifest = BotManifest {
        name: request.name.clone(),
        title: request
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| request.name.clone()),
        description: request.description.clone(),
        port,
        enabled: true,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    store.write_manifest(&manifest)?;
    Ok(manifest)
}

/// The port for a new Bot: the requested one if it is free and not another
/// Bot's or the supervisor's, otherwise the next free one.
fn choose_port(
    requested: Option<u16>,
    existing: &[BotManifest],
    supervisor_port: u16,
    first_bot_port: u16,
) -> Result<u16, LifecycleError> {
    let mut taken: BTreeSet<u16> = existing.iter().map(|bot| bot.port).collect();
    taken.insert(supervisor_port);
    match requested {
        Some(port) if taken.contains(&port) || !port_is_free(port) => Err(
            LifecycleError::PortUnavailable(format!("port {port} is already in use")),
        ),
        Some(port) => Ok(port),
        None => allocate_port(first_bot_port, &taken, port_is_free).ok_or_else(|| {
            LifecycleError::PortUnavailable(format!("no free port from {first_bot_port} upwards"))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::registry::SETTINGS_FILE;

    fn request(name: &str) -> CreateBotRequest {
        CreateBotRequest {
            name: name.to_string(),
            title: Some(format!("{name} title")),
            description: "test bot".to_string(),
            template: TemplateSource::Default,
            port: None,
            minimal: false,
        }
    }

    fn store() -> (tempfile::TempDir, BotStore) {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        (root, store)
    }

    #[test]
    fn create_writes_config_manifest_and_shared_keys() {
        let (_root, store) = store();
        let manifest = create(&store, &request("alpha")).unwrap();
        assert!(manifest.enabled);
        assert_eq!(manifest.title, "alpha title");
        assert!(store.config_path("alpha").is_file());
        assert!(store.public_key_path().is_file());
        assert_eq!(store.get("alpha").unwrap(), manifest);
    }

    #[test]
    fn two_bots_get_different_ports() {
        let (_root, store) = store();
        let alpha = create(&store, &request("alpha")).unwrap();
        let beta = create(&store, &request("beta")).unwrap();
        assert_ne!(alpha.port, beta.port);
    }

    #[test]
    fn create_refuses_a_duplicate_a_bad_name_and_an_unknown_template() {
        let (_root, store) = store();
        create(&store, &request("alpha")).unwrap();
        assert!(matches!(
            create(&store, &request("alpha")),
            Err(LifecycleError::AlreadyExists(_))
        ));
        assert!(matches!(
            create(&store, &request("Bad Name")),
            Err(LifecycleError::InvalidName(_))
        ));
        let unknown = CreateBotRequest {
            template: TemplateSource::Named("nope".into()),
            ..request("gamma")
        };
        assert!(matches!(
            create(&store, &unknown),
            Err(LifecycleError::UnknownTemplate(_))
        ));
        assert!(
            !store.bot_dir("gamma").exists(),
            "a failed create leaves nothing behind"
        );
    }

    #[test]
    fn create_stops_at_max_bots() {
        let (root, store) = store();
        fs::write(root.path().join(SETTINGS_FILE), r#"{"maxBots": 1}"#).unwrap();
        create(&store, &request("alpha")).unwrap();
        assert!(matches!(
            create(&store, &request("beta")),
            Err(LifecycleError::LimitReached(1))
        ));
    }

    #[test]
    fn create_refuses_another_bots_port() {
        let (_root, store) = store();
        let alpha = create(&store, &request("alpha")).unwrap();
        let clash = CreateBotRequest {
            port: Some(alpha.port),
            ..request("beta")
        };
        assert!(matches!(
            create(&store, &clash),
            Err(LifecycleError::PortUnavailable(_))
        ));
    }

    #[test]
    fn set_enabled_rewrites_the_manifest() {
        let (_root, store) = store();
        create(&store, &request("alpha")).unwrap();
        assert!(!set_enabled(&store, "alpha", false).unwrap().enabled);
        assert!(!store.get("alpha").unwrap().enabled);
        assert!(set_enabled(&store, "alpha", true).unwrap().enabled);
        assert!(matches!(
            set_enabled(&store, "missing", true),
            Err(LifecycleError::NotFound(_))
        ));
    }

    #[test]
    fn delete_refuses_an_enabled_bot_and_moves_a_disabled_one_to_trash() {
        let (_root, store) = store();
        create(&store, &request("alpha")).unwrap();
        assert!(matches!(
            delete(&store, "alpha"),
            Err(LifecycleError::StillEnabled(_))
        ));
        set_enabled(&store, "alpha", false).unwrap();
        let trashed = delete(&store, "alpha").unwrap();
        assert!(trashed.starts_with(store.trash_dir()));
        assert!(trashed.join("bot.json").is_file());
        assert!(!store.bot_dir("alpha").exists());
        assert!(store.list().is_empty());
    }

    #[test]
    fn a_held_root_lock_makes_an_operation_busy() {
        let (_root, store) = store();
        let _held = RootLock::acquire(&store, Duration::ZERO).unwrap();
        assert!(matches!(
            RootLock::acquire(&store, Duration::from_millis(100)),
            Err(LifecycleError::Busy)
        ));
    }
}
