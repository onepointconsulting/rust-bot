//! Clap definitions of every `rust-bot` subcommand and its arguments, plus the
//! default config-path resolution they share.

use crate::security::jwt::{DEFAULT_EXPIRES_IN_MONTHS, UserRole};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Default `--config` path when the flag is omitted.
pub const DEFAULT_CONFIG_PATH: &str = "./.rust-bot/config.json";

/// Environment variable that names the config file when `--config` is omitted.
///
/// It exists for containers, where the config lives on a mounted volume and the
/// command line is fixed by the image.
pub const CONFIG_PATH_ENV_VAR: &str = "RUST_BOT_CONFIG";

/// Per-user config location (`~/.rust-bot/config.json`) written by the one-line installer.
pub(crate) const HOME_CONFIG_RELATIVE_PATH: &str = ".rust-bot/config.json";

/// Pick the config path used when `--config` is omitted.
///
/// A project-local config (`local_config`) always wins. Otherwise the per-user config
/// under `home_dir` is used when it exists, so a globally installed `rust-bot` works from
/// any directory. With neither present the local path is returned, which lets
/// `rust-bot onboard` create it in the current directory.
pub(crate) fn select_default_config_path(
    local_config: &std::path::Path,
    home_dir: Option<&std::path::Path>,
) -> PathBuf {
    let home_config = home_dir.map(|home| home.join(HOME_CONFIG_RELATIVE_PATH));
    match home_config {
        Some(home_config) if !local_config.exists() && home_config.exists() => home_config,
        _ => local_config.to_path_buf(),
    }
}

/// Pick the default config path, letting a non-empty `env_override` (the value of
/// [`CONFIG_PATH_ENV_VAR`]) win over the local and per-user search of
/// [`select_default_config_path`].
pub(crate) fn resolve_default_config_path(
    env_override: Option<std::ffi::OsString>,
    local_config: &std::path::Path,
    home_dir: Option<&std::path::Path>,
) -> PathBuf {
    match env_override.filter(|value| !value.is_empty()) {
        Some(explicit) => PathBuf::from(explicit),
        None => select_default_config_path(local_config, home_dir),
    }
}

/// Default `--config` value for every subcommand; see [`resolve_default_config_path`].
pub fn default_config_path() -> PathBuf {
    resolve_default_config_path(
        std::env::var_os(CONFIG_PATH_ENV_VAR),
        std::path::Path::new(DEFAULT_CONFIG_PATH),
        home::home_dir().as_deref(),
    )
}

/// Arguments of `rust-bot gateway`.
#[derive(Debug, Parser)]
pub struct GatewayArgs {
    /// Workspace directory
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,

    /// Set logging to debug during runtime.
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    pub verbose: bool,

    /// JSON configuration file path
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Bind address for the combined login + WebSocket gateway server.
    /// Overrides `gateway.host`. Only relevant when a `"websocket"` channel
    /// is declared in the config — otherwise nothing binds this port.
    #[arg(long)]
    pub host: Option<String>,

    /// Port for the combined login + WebSocket gateway server. Overrides
    /// `gateway.port`. Only relevant when a `"websocket"` channel is
    /// declared in the config — otherwise nothing binds this port.
    #[arg(long)]
    pub port: Option<u16>,

    /// Run under a Bot supervisor (`rust-bot bots serve`). Closing stdin
    /// starts a graceful shutdown, and a restart request exits with
    /// `RESTART_REQUESTED` so the supervisor starts the gateway again, instead
    /// of the gateway re-executing itself. Internal: set by the supervisor.
    #[arg(long, hide = true, default_value_t = false)]
    pub supervised: bool,

    /// Directory of pre-built websockets-chat static assets (`index.html`,
    /// `*.js`, `*.wasm`) to serve instead of the UI compiled into this binary.
    /// Falls back to `gateway.webRoot` in the config file, then to the
    /// embedded bundle. Unlike `api --web-root`, this does **not** default
    /// to `./web` (that folder is the REST UI).
    #[arg(long = "web-root")]
    pub web_root: Option<PathBuf>,
}

/// Top-level `rust-bot` command line.
/// Every `rust-bot` subcommand.
/// Arguments of `rust-bot check-config`.
/// Arguments of `rust-bot subagents`.
/// Arguments of `rust-bot agent`.
/// Arguments of `rust-bot api`.
#[derive(Debug, Parser)]
#[command(
    name = "rust-bot",
    version = env!("CARGO_PKG_VERSION"),
    about = "Personal AI agent with workspace tools, interactive console, API, and gateway",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run the agent from the command line
    Agent(AgentArgs),

    /// Run the API server
    Api(ApiArgs),

    /// Run the gateway server
    Gateway(GatewayArgs),

    /// Serve rust-bot as an Agent Client Protocol (ACP) agent over stdio
    /// (launched by an ACP client such as Zed)
    Acp(AcpArgs),

    /// Perform interactive channel login (e.g. WhatsApp QR pairing)
    Login(LoginArgs),

    /// Initialize configuration and workspace
    Onboard(OnboardArgs),

    /// Generate an Ed25519 keypair and update api.jwt key paths in the config file
    GenerateJwtKeypair(GenerateJwtKeypairArgs),

    /// Mint an EdDSA JWT using the private key path from the config file and generate the corresponding user.
    GenerateJwtToken(GenerateJwtTokenArgs),

    /// List the ACP child agents stored in the workspace
    Subagents(SubagentsArgs),

    /// Validate the config file (JSON, schema, unset `${VAR}` placeholders) and exit
    CheckConfig(CheckConfigArgs),

    /// Install a Gmail OAuth client secret and sign in to Google for the Gmail tools
    GmailAuth(GmailAuthArgs),

    /// Manage Bots (isolated rust-bot instances) and serve them behind one supervisor
    Bots(BotsArgs),
}

/// Bots root relative to the home folder (`~/.rust-bot/bots`), one component each.
pub(crate) const HOME_BOTS_RELATIVE_PARTS: [&str; 2] = [".rust-bot", "bots"];

/// The bots root under `home_dir`, or `./.rust-bot/bots` when there is no home folder.
/// Joined part by part so the path uses the platform's separator throughout.
pub(crate) fn bots_root_under(home_dir: Option<&std::path::Path>) -> PathBuf {
    let base = home_dir.map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    HOME_BOTS_RELATIVE_PARTS
        .iter()
        .fold(base, |path, part| path.join(part))
}

/// Default `--root` of `rust-bot bots`: `~/.rust-bot/bots`.
pub fn default_bots_root() -> PathBuf {
    bots_root_under(home::home_dir().as_deref())
}

/// Arguments of `rust-bot bots`.
#[derive(Debug, Parser)]
pub struct BotsArgs {
    /// Bots root folder: every Bot's folder plus the shared keys and users
    #[arg(long, global = true, default_value_os_t = default_bots_root())]
    pub root: PathBuf,

    #[command(subcommand)]
    pub command: BotsCommand,
}

/// Every `rust-bot bots` subcommand. Lifecycle commands change the disk only; a
/// running supervisor applies the change within a few seconds.
#[derive(Debug, Subcommand)]
pub enum BotsCommand {
    /// Create a Bot from a template config (enabled)
    Create(BotsCreateArgs),
    /// Enable a Bot, so the supervisor runs it
    Enable(BotNameArgs),
    /// Disable a Bot, so the supervisor stops it
    Disable(BotNameArgs),
    /// Move a disabled Bot to the bots root's .trash folder
    Delete(BotNameArgs),
    /// List the Bots on disk
    List,
    /// Add a web UI login shared by every Bot
    AddUser(BotsAddUserArgs),
    /// Print a supervisor-admin token for the lifecycle HTTP API
    AdminToken(BotsAdminTokenArgs),
    /// Run the supervisor: start the enabled Bots and serve them on one address
    Serve(BotsServeArgs),
}

/// A single Bot name.
#[derive(Debug, Parser)]
pub struct BotNameArgs {
    /// Bot name
    pub name: String,
}

/// Arguments of `rust-bot bots create`.
#[derive(Debug, Parser)]
pub struct BotsCreateArgs {
    /// Folder and URL name: lowercase letters, digits, '-' and '_'
    pub name: String,

    /// Display name in the roster (default: the name)
    #[arg(long)]
    pub title: Option<String>,

    /// What the Bot is for
    #[arg(long, default_value = "")]
    pub description: String,

    /// Copy this config.json as the template (e.g. an existing instance's)
    #[arg(long, value_name = "CONFIG", conflicts_with = "template")]
    pub from: Option<PathBuf>,

    /// Use <root>/templates/<TEMPLATE>.json as the template
    #[arg(long)]
    pub template: Option<String>,

    /// Fixed gateway port (default: the next free one)
    #[arg(long)]
    pub port: Option<u16>,

    /// Switch off the template's MCP servers
    #[arg(long)]
    pub minimal: bool,

    /// Copy this users.json into the bots root when it has none yet
    #[arg(long, value_name = "USERS_JSON")]
    pub users_from: Option<PathBuf>,
}

/// Arguments of `rust-bot bots add-user`.
#[derive(Debug, Parser)]
pub struct BotsAddUserArgs {
    /// Login email (asked when omitted)
    #[arg(long)]
    pub email: Option<String>,

    /// Role: admin may change a Bot's settings and restart it from the web UI
    #[arg(long)]
    pub role: Option<UserRole>,

    /// Read the password from the first line of stdin instead of asking
    #[arg(long)]
    pub password_stdin: bool,
}

/// Arguments of `rust-bot bots admin-token`.
#[derive(Debug, Parser)]
pub struct BotsAdminTokenArgs {
    /// Who the token is for (stored as its subject)
    #[arg(long)]
    pub email: String,

    /// Months until the token expires
    #[arg(long, default_value_t = DEFAULT_EXPIRES_IN_MONTHS)]
    pub months: u32,
}

/// Arguments of `rust-bot bots serve`.
#[derive(Debug, Parser)]
pub struct BotsServeArgs {
    /// Bind address; only loopback addresses are accepted
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Port (default: supervisor.json's, else 18790)
    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(Debug, Parser)]
pub struct GmailAuthArgs {
    /// JSON configuration file path (its `tools.gmail` paths are used)
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Downloaded OAuth Desktop client JSON to install at `tools.gmail.clientSecretPath`
    #[arg(long, value_name = "PATH")]
    pub client_secret: Option<PathBuf>,

    /// Replace an existing different client secret and sign in again even when a
    /// token cache already exists
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Parser)]
pub struct CheckConfigArgs {
    /// JSON configuration file path
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,
}

#[derive(Debug, Parser)]
pub struct SubagentsArgs {
    /// JSON configuration file path
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Workspace directory (overrides the config; the config file is then not read)
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Parser)]
pub struct AgentArgs {
    /// Message to send to the agent
    #[arg(short, long)]
    pub message: Option<String>,

    /// Session ID
    #[arg(short, long, default_value = "cli:direct")]
    pub session: String,

    /// Pick a previous CLI session to resume; optional search text (an exact
    /// key or a single match resumes directly)
    #[arg(
        short = 'r',
        long = "resume",
        value_name = "QUERY",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with = "session"
    )]
    pub resume: Option<String>,

    /// Workspace directory
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,

    /// JSON configuration file path
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Render assistant output as Markdown
    #[arg(long, default_value_t = true, action = clap::ArgAction::SetTrue)]
    #[arg(
        long = "no-markdown",
        action = clap::ArgAction::SetFalse,
        overrides_with = "markdown"
    )]
    pub markdown: bool,

    /// Show rust-bot runtime logs during chat
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    #[arg(
        long = "no-logs",
        action = clap::ArgAction::SetFalse,
        overrides_with = "logs"
    )]
    pub logs: bool,
}

#[derive(Debug, Parser)]
pub struct ApiArgs {
    /// Port to listen on
    #[arg(short, long, default_value = "8900")]
    pub port: Option<u16>,

    /// Bind address to listen on
    #[arg(long, default_value = "0.0.0.0")]
    pub host: Option<String>,

    /// Timeout for API requests
    #[arg(short, long, default_value = "60")]
    pub timeout: u64,

    #[arg(short, long, default_value = "api:default")]
    pub session: String,

    /// Directory of pre-built web-chat static assets (index.html, *.js, *.wasm)
    /// to serve alongside the API. Falls back to `api.webRoot` in the config
    /// file, then to `./web` if that directory exists.
    #[arg(long = "web-root")]
    pub web_root: Option<PathBuf>,

    /// JSON configuration file path (workspace is taken from `agents.workspace`)
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,
}

/// Directory name that holds a rust-bot instance (config, workspace, runtime data).
const INSTANCE_DIR_NAME: &str = ".rust-bot";

/// Directory name of a Docker instance (compose file, `.env.docker`, `data/`) in the current directory.
pub const DOCKER_INSTANCE_DIR_NAME: &str = "rust-bot-docker";

/// Folder inside a Docker instance that the container mounts as `/data` (config and all state).
pub const DOCKER_DATA_DIR_NAME: &str = "data";

/// Default compose project and container name of a Docker instance (`--name`).
pub const DEFAULT_DOCKER_PROJECT_NAME: &str = "rust-bot";

/// Default host port a Docker instance publishes the web UI on (`--port`).
pub const DEFAULT_DOCKER_HOST_PORT: u16 = 18790;

/// Where `rust-bot onboard` creates the instance directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OnboardMode {
    /// Install in the current directory: `./.rust-bot/` (config and workspace).
    Local,
    /// Install for the current user: `~/.rust-bot/` (config and workspace).
    User,
    /// Create a Docker instance: `./rust-bot-docker/` with a compose file, `.env.docker` and
    /// `data/` (mounted as `/data`), then start it. The web UI and its login are always on.
    Docker,
}

impl OnboardMode {
    /// Instance directory for this mode: `current_dir/.rust-bot`, `home_dir/.rust-bot`, or
    /// `current_dir/rust-bot-docker`.
    ///
    /// # Errors
    ///
    /// `User` mode fails when the home directory is unknown.
    pub(crate) fn instance_dir(
        self,
        current_dir: &std::path::Path,
        home_dir: Option<&std::path::Path>,
    ) -> Result<PathBuf, String> {
        match self {
            OnboardMode::Local => Ok(current_dir.join(INSTANCE_DIR_NAME)),
            OnboardMode::User => home_dir
                .map(|home| home.join(INSTANCE_DIR_NAME))
                .ok_or_else(|| {
                    "Cannot resolve the home directory for `--mode user`; set HOME.".to_string()
                }),
            OnboardMode::Docker => Ok(current_dir.join(DOCKER_INSTANCE_DIR_NAME)),
        }
    }

    /// Directory of the config file within [`Self::instance_dir`]: the instance directory itself,
    /// or its `data/` folder for a Docker instance.
    pub(crate) fn config_dir(
        self,
        current_dir: &std::path::Path,
        home_dir: Option<&std::path::Path>,
    ) -> Result<PathBuf, String> {
        let instance_dir = self.instance_dir(current_dir, home_dir)?;
        Ok(match self {
            OnboardMode::Docker => instance_dir.join(DOCKER_DATA_DIR_NAME),
            OnboardMode::Local | OnboardMode::User => instance_dir,
        })
    }
}

/// Default for `--lock-wait-secs`.
pub const DEFAULT_LOCK_WAIT_SECS: u64 = 30;

/// Arguments of `rust-bot acp`.
#[derive(Debug, Parser)]
pub struct AcpArgs {
    /// JSON configuration file path. Use an absolute path when a client launches rust-bot.
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Workspace directory (overrides the config)
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,

    /// Write rust-bot runtime logs to stderr (or to `RUST_LOG_FILE`). Never to stdout.
    #[arg(long, default_value_t = false)]
    pub logs: bool,

    /// Run as a child of another rust-bot: `--config` is the parent's config and
    /// this file is a JSON merge patch applied on top of it. Only a short
    /// allowlist of settings may be overridden, and only towards less power (see
    /// `config::overlay`). Repeat it for a child of a child: the overlays apply in
    /// the order given, outermost first, each checked against the one before.
    /// Needs `--workspace`: a child has its own home, it must never share its
    /// parent's memory and sessions.
    #[arg(long, requires = "workspace")]
    pub overlay: Vec<PathBuf>,

    /// How long to wait for another `rust-bot acp` process to release the workspace
    /// before failing `initialize` with an error that names it.
    #[arg(long, default_value_t = DEFAULT_LOCK_WAIT_SECS)]
    pub lock_wait_secs: u64,

    /// A folder the file tools must refuse, e.g. the parent's own home when the
    /// project a child works on contains it. Repeatable. Set by a parent rust-bot.
    #[arg(long = "deny-path")]
    pub deny_path: Vec<PathBuf>,
}

/// Arguments of `rust-bot onboard`.
#[derive(Debug, Parser)]
pub struct OnboardArgs {
    /// Install location: `local` = `./.rust-bot/` in the current directory, `user` =
    /// `~/.rust-bot/`. Config and workspace are both placed there. Without it, an
    /// existing local or per-user config is reused, else `./.rust-bot/` is created.
    /// `docker` = a Docker instance in `./rust-bot-docker/` (see the Docker options below).
    #[arg(long, value_enum, conflicts_with = "config")]
    pub mode: Option<OnboardMode>,

    /// Workspace directory (default: `workspace/` next to the config file)
    #[arg(short, long)]
    pub workspace: Option<PathBuf>,

    /// JSON configuration file path (cannot be combined with `--mode`)
    #[arg(short, long)]
    pub config: Option<PathBuf>,

    /// Use interactive setup wizard
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    pub wizard: bool,

    #[command(flatten)]
    pub docker: OnboardDockerOptions,
}

/// Flags that only apply to `rust-bot onboard --mode docker`.
///
/// Every field is optional so [`validate_onboard_args`] can tell a flag that was given from one
/// that was not; the defaults are applied when the Docker instance is set up.
#[derive(Debug, Clone, Default, clap::Args)]
#[command(next_help_heading = "Docker (with --mode docker)")]
pub struct OnboardDockerOptions {
    /// Instance folder for the compose file, `.env.docker` and `data/` [default: ./rust-bot-docker]
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Compose project and container name [default: rust-bot]
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Host port the web UI is published on, on 127.0.0.1 only [default: 18790]
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Image to run instead of gilf/rust-bot:<this version>
    #[arg(long, value_name = "IMAGE", conflicts_with = "build")]
    pub image: Option<String>,

    /// Build the image from this rust-bot source checkout instead of pulling it
    #[arg(long, value_name = "SOURCE_DIR")]
    pub build: Option<PathBuf>,

    /// Only write the files; do not pull or start anything
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    pub no_start: bool,
}

impl OnboardDockerOptions {
    /// Command-line names of the Docker flags that were given.
    fn given_flags(&self) -> Vec<&'static str> {
        let given = [
            ("--dir", self.dir.is_some()),
            ("--name", self.name.is_some()),
            ("--port", self.port.is_some()),
            ("--image", self.image.is_some()),
            ("--build", self.build.is_some()),
            ("--no-start", self.no_start),
        ];
        given
            .into_iter()
            .filter_map(|(flag, is_given)| is_given.then_some(flag))
            .collect()
    }
}

/// Reject `onboard` flag combinations that clap cannot express: Docker flags without
/// `--mode docker`, and `--mode docker` together with `--wizard` or `--workspace` (a Docker
/// instance's workspace is always `/data/workspace`, and the wizard could undo the settings
/// the container depends on).
pub fn validate_onboard_args(args: &OnboardArgs) -> Result<(), String> {
    let is_docker = args.mode == Some(OnboardMode::Docker);
    if !is_docker {
        let given = args.docker.given_flags();
        if !given.is_empty() {
            let verb = if given.len() == 1 { "applies" } else { "apply" };
            return Err(format!(
                "{} only {verb} with `--mode docker`",
                given.join(", ")
            ));
        }
        return Ok(());
    }
    if args.wizard {
        return Err("`--mode docker` cannot be combined with `--wizard`".to_string());
    }
    if args.workspace.is_some() {
        return Err(
            "`--mode docker` cannot be combined with `--workspace`: the container's workspace is always /data/workspace"
                .to_string(),
        );
    }
    Ok(())
}

/// Arguments of `rust-bot login`.
#[derive(Debug, Parser)]
pub struct LoginArgs {
    /// Channel to log in to (e.g. whatsapp)
    #[arg(long)]
    pub channel: String,

    /// Ignore existing credentials and force re-authentication
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    pub force: bool,

    /// JSON configuration file path
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,
}

/// Arguments of `rust-bot generate-jwt-keypair`.
#[derive(Debug, Parser)]
pub struct GenerateJwtKeypairArgs {
    /// Path to the rust-bot JSON configuration file
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Directory where private_key.pem and public_key.pem are written
    /// (default: `credentials/` next to the config file)
    #[arg(long)]
    pub credentials_dir: Option<PathBuf>,

    /// Overwrite existing key files
    #[arg(long, default_value_t = false, action = clap::ArgAction::SetTrue)]
    pub force: bool,
}

/// Arguments of `rust-bot generate-jwt-token`.
#[derive(Debug, Parser)]
pub struct GenerateJwtTokenArgs {
    /// Path to the rust-bot JSON configuration file
    #[arg(short, long, default_value_os_t = default_config_path())]
    pub config: PathBuf,

    /// Override issuer (defaults to api.jwt.iss from config)
    #[arg(long)]
    pub iss: Option<String>,

    /// Override audience (defaults to api.jwt.aud from config; empty omits claim)
    #[arg(long)]
    pub aud: Option<String>,

    /// Purpose claim marking what this token was minted for (e.g. "webui"
    /// for a WebSocket-connecting WebUI frontend); omitted when unset
    #[arg(long)]
    pub purpose: Option<String>,

    /// Token lifetime in months (default: 6)
    #[arg(long, default_value_t = DEFAULT_EXPIRES_IN_MONTHS)]
    pub expires_in_months: u32,

    /// The email of the user for whom the token is being generated
    #[arg(long, required = true)]
    pub user_email: String,

    /// Password; stored as an Argon2id hash in the users file
    #[arg(long, required = true)]
    pub password: String,

    /// Role stamped into the token and stored with the user: `admin` may
    /// change settings and restart the bot, `user` may not
    #[arg(long, default_value = "user")]
    pub role: UserRole,

    /// Path to the JSON user registry file (email -> token map)
    #[arg(long, required = true)]
    pub users_file: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates `<root>/.rust-bot/config.json` and returns its path.
    fn write_config_under(root: &std::path::Path) -> PathBuf {
        let config_path = root.join(HOME_CONFIG_RELATIVE_PATH);
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "{}").unwrap();
        config_path
    }

    #[test]
    fn gmail_auth_parses_its_options() {
        let Commands::GmailAuth(args) = Cli::try_parse_from([
            "rust-bot",
            "gmail-auth",
            "-c",
            "cfg.json",
            "--client-secret",
            "download.json",
            "--force",
        ])
        .unwrap()
        .command
        else {
            panic!("expected gmail-auth");
        };
        assert_eq!(args.config, PathBuf::from("cfg.json"));
        assert_eq!(args.client_secret, Some(PathBuf::from("download.json")));
        assert!(args.force);
    }

    #[test]
    fn gmail_auth_defaults_to_no_secret_and_no_force() {
        let Commands::GmailAuth(args) = Cli::try_parse_from(["rust-bot", "gmail-auth"])
            .unwrap()
            .command
        else {
            panic!("expected gmail-auth");
        };
        assert_eq!(args.client_secret, None);
        assert!(!args.force);
    }

    #[test]
    fn default_config_prefers_local_over_home() {
        let local_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let local_config = write_config_under(local_dir.path());
        write_config_under(home_dir.path());
        assert_eq!(
            select_default_config_path(&local_config, Some(home_dir.path())),
            local_config
        );
    }

    #[test]
    fn default_config_falls_back_to_home_when_local_missing() {
        let local_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home_config = write_config_under(home_dir.path());
        let missing_local = local_dir.path().join(HOME_CONFIG_RELATIVE_PATH);
        assert_eq!(
            select_default_config_path(&missing_local, Some(home_dir.path())),
            home_config
        );
    }

    #[test]
    fn default_config_keeps_local_when_nothing_exists() {
        let local_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let missing_local = local_dir.path().join(HOME_CONFIG_RELATIVE_PATH);
        assert_eq!(
            select_default_config_path(&missing_local, Some(home_dir.path())),
            missing_local
        );
        assert_eq!(
            select_default_config_path(&missing_local, None),
            missing_local
        );
    }

    #[test]
    fn env_override_wins_over_local_and_home_config() {
        let local_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let local_config = write_config_under(local_dir.path());
        write_config_under(home_dir.path());
        assert_eq!(
            resolve_default_config_path(
                Some("/data/config.json".into()),
                &local_config,
                Some(home_dir.path())
            ),
            PathBuf::from("/data/config.json")
        );
    }

    #[test]
    fn empty_or_missing_env_override_falls_back_to_the_search() {
        let local_dir = tempfile::tempdir().unwrap();
        let local_config = write_config_under(local_dir.path());
        for env_override in [None, Some(std::ffi::OsString::new())] {
            assert_eq!(
                resolve_default_config_path(env_override, &local_config, None),
                local_config
            );
        }
    }

    #[test]
    fn onboard_mode_parses_and_conflicts_with_config() {
        let local = Cli::try_parse_from(["rust-bot", "onboard", "--mode", "local"]).unwrap();
        let Commands::Onboard(args) = local.command else {
            panic!("expected the onboard command");
        };
        assert_eq!(args.mode, Some(OnboardMode::Local));

        let user = Cli::try_parse_from(["rust-bot", "onboard", "--mode", "user"]).unwrap();
        let Commands::Onboard(args) = user.command else {
            panic!("expected the onboard command");
        };
        assert_eq!(args.mode, Some(OnboardMode::User));

        assert!(
            Cli::try_parse_from(["rust-bot", "onboard", "--mode", "local", "-c", "x.json"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["rust-bot", "onboard", "--mode", "bogus"]).is_err());
    }

    /// Parse `rust-bot onboard <args>` and return the onboard arguments.
    fn parse_onboard(args: &[&str]) -> OnboardArgs {
        let argv = ["rust-bot", "onboard"].iter().chain(args).copied();
        let Commands::Onboard(onboard) = Cli::try_parse_from(argv).unwrap().command else {
            panic!("expected the onboard command");
        };
        onboard
    }

    #[test]
    fn docker_mode_parses_with_its_flags() {
        let args = parse_onboard(&[
            "--mode",
            "docker",
            "--dir",
            "bots/one",
            "--name",
            "bot-one",
            "--port",
            "18800",
            "--no-start",
        ]);
        assert_eq!(args.mode, Some(OnboardMode::Docker));
        assert_eq!(args.docker.dir, Some(PathBuf::from("bots/one")));
        assert_eq!(args.docker.name.as_deref(), Some("bot-one"));
        assert_eq!(args.docker.port, Some(18800));
        assert!(args.docker.no_start);
        assert_eq!(validate_onboard_args(&args), Ok(()));
    }

    #[test]
    fn docker_image_and_build_conflict() {
        let result = Cli::try_parse_from([
            "rust-bot", "onboard", "--mode", "docker", "--image", "x:1", "--build", ".",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn docker_flags_without_docker_mode_are_rejected() {
        let error =
            validate_onboard_args(&parse_onboard(&["--mode", "local", "--port", "1"])).unwrap_err();
        assert!(error.contains("--port"), "{error}");
        assert!(validate_onboard_args(&parse_onboard(&["--no-start"])).is_err());
        assert_eq!(
            validate_onboard_args(&parse_onboard(&["--mode", "local"])),
            Ok(())
        );
        assert_eq!(validate_onboard_args(&parse_onboard(&[])), Ok(()));
    }

    #[test]
    fn docker_mode_rejects_wizard_and_workspace() {
        assert!(validate_onboard_args(&parse_onboard(&["--mode", "docker", "--wizard"])).is_err());
        assert!(validate_onboard_args(&parse_onboard(&["--mode", "docker", "-w", "ws"])).is_err());
    }

    #[test]
    fn docker_mode_keeps_its_config_in_the_data_folder() {
        let cwd = std::path::Path::new("/project");
        assert_eq!(
            OnboardMode::Docker.config_dir(cwd, None).unwrap(),
            cwd.join("rust-bot-docker").join("data")
        );
        assert_eq!(
            OnboardMode::Local.config_dir(cwd, None).unwrap(),
            cwd.join(".rust-bot")
        );
    }

    #[test]
    fn subagents_command_parses_with_and_without_flags() {
        let bare = Cli::try_parse_from(["rust-bot", "subagents"]).unwrap();
        let Commands::Subagents(args) = bare.command else {
            panic!("expected the subagents command");
        };
        assert_eq!(args.workspace, None);

        let with_workspace =
            Cli::try_parse_from(["rust-bot", "subagents", "--workspace", "some/dir"]).unwrap();
        let Commands::Subagents(args) = with_workspace.command else {
            panic!("expected the subagents command");
        };
        assert_eq!(args.workspace, Some(PathBuf::from("some/dir")));
    }

    /// Parse `rust-bot agent <args>` into its [`AgentArgs`].
    fn parse_agent(args: &[&str]) -> Result<AgentArgs, clap::Error> {
        let argv = ["rust-bot", "agent"].iter().chain(args).copied();
        let Commands::Agent(agent) = Cli::try_parse_from(argv)?.command else {
            panic!("expected the agent command");
        };
        Ok(agent)
    }

    #[test]
    fn agent_resume_flag_takes_an_optional_query() {
        assert_eq!(parse_agent(&[]).unwrap().resume, None);
        assert_eq!(parse_agent(&["-r"]).unwrap().resume.as_deref(), Some(""));
        assert_eq!(
            parse_agent(&["--resume", "foo"]).unwrap().resume.as_deref(),
            Some("foo")
        );
        assert_eq!(
            parse_agent(&["-r", "foo"]).unwrap().resume.as_deref(),
            Some("foo")
        );
        let with_message = parse_agent(&["-r", "-m", "hi"]).unwrap();
        assert_eq!(with_message.resume.as_deref(), Some(""));
        assert_eq!(with_message.message.as_deref(), Some("hi"));
    }

    #[test]
    fn agent_resume_conflicts_with_session() {
        let error = parse_agent(&["-r", "-s", "x"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn gateway_args_parses_web_root_flag() {
        let args = GatewayArgs::try_parse_from([
            "rust-bot",
            "--config",
            "config.json",
            "--web-root",
            "./websockets-chat-web",
        ])
        .unwrap();
        assert_eq!(args.web_root, Some(PathBuf::from("./websockets-chat-web")));
    }

    #[test]
    fn gateway_args_web_root_defaults_to_none() {
        let args = GatewayArgs::try_parse_from(["rust-bot", "--config", "config.json"]).unwrap();
        assert_eq!(args.web_root, None);
    }

    #[test]
    fn gateway_args_are_unsupervised_by_default() {
        let args = GatewayArgs::try_parse_from(["rust-bot", "--config", "config.json"]).unwrap();
        assert!(!args.supervised);
    }

    #[test]
    fn gateway_args_parse_the_supervised_flag() {
        let Commands::Gateway(args) = Cli::try_parse_from([
            "rust-bot",
            "gateway",
            "--config",
            "config.json",
            "--port",
            "18811",
            "--supervised",
        ])
        .unwrap()
        .command
        else {
            panic!("expected gateway");
        };
        assert!(args.supervised);
        assert_eq!(args.port, Some(18811));
    }

    /// Parse `rust-bot bots <args...>`.
    fn parse_bots(args: &[&str]) -> BotsArgs {
        let command_line = ["rust-bot", "bots"].iter().chain(args.iter());
        match Cli::try_parse_from(command_line).unwrap().command {
            Commands::Bots(bots) => bots,
            other => panic!("expected bots, got {other:?}"),
        }
    }

    #[test]
    fn bots_root_defaults_under_home_and_accepts_root_after_the_subcommand() {
        assert_eq!(
            bots_root_under(Some(std::path::Path::new("/home/me"))),
            std::path::Path::new("/home/me")
                .join(".rust-bot")
                .join("bots")
        );
        assert_eq!(parse_bots(&["list"]).root, default_bots_root());
        let bots = parse_bots(&["list", "--root", "/srv/bots"]);
        assert_eq!(bots.root, PathBuf::from("/srv/bots"));
    }

    #[test]
    fn bots_create_parses_its_options() {
        let bots = parse_bots(&[
            "--root",
            "r",
            "create",
            "alpha",
            "--title",
            "Alpha",
            "--from",
            "cfg.json",
            "--port",
            "18811",
            "--minimal",
            "--users-from",
            "users.json",
        ]);
        let BotsCommand::Create(args) = bots.command else {
            panic!("expected create");
        };
        assert_eq!(args.name, "alpha");
        assert_eq!(args.title.as_deref(), Some("Alpha"));
        assert_eq!(args.from, Some(PathBuf::from("cfg.json")));
        assert_eq!(args.port, Some(18811));
        assert!(args.minimal);
        assert_eq!(args.users_from, Some(PathBuf::from("users.json")));
    }

    #[test]
    fn bots_create_refuses_both_a_file_and_a_named_template() {
        let result = Cli::try_parse_from([
            "rust-bot",
            "bots",
            "create",
            "alpha",
            "--from",
            "a.json",
            "--template",
            "t",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn bots_lifecycle_and_token_commands_parse() {
        assert!(matches!(
            parse_bots(&["enable", "alpha"]).command,
            BotsCommand::Enable(BotNameArgs { name }) if name == "alpha"
        ));
        assert!(matches!(
            parse_bots(&["disable", "alpha"]).command,
            BotsCommand::Disable(_)
        ));
        assert!(matches!(
            parse_bots(&["delete", "alpha"]).command,
            BotsCommand::Delete(_)
        ));
        let BotsCommand::AdminToken(token) =
            parse_bots(&["admin-token", "--email", "a@b.c"]).command
        else {
            panic!("expected admin-token");
        };
        assert_eq!(token.email, "a@b.c");
        assert_eq!(token.months, DEFAULT_EXPIRES_IN_MONTHS);
        let BotsCommand::AddUser(user) = parse_bots(&[
            "add-user",
            "--email",
            "u@b.c",
            "--role",
            "admin",
            "--password-stdin",
        ])
        .command
        else {
            panic!("expected add-user");
        };
        assert_eq!(user.role, Some(UserRole::Admin));
        assert!(user.password_stdin);
    }

    #[test]
    fn bots_serve_defaults_to_loopback_and_the_settings_port() {
        let BotsCommand::Serve(serve) = parse_bots(&["serve"]).command else {
            panic!("expected serve");
        };
        assert_eq!(serve.host, "127.0.0.1");
        assert_eq!(serve.port, None);
    }

    #[test]
    fn acp_args_default_to_the_standard_config_path() {
        let args = AcpArgs::try_parse_from(["acp"]).unwrap();
        assert_eq!(args.config, default_config_path());
        assert!(!args.logs);
        assert!(args.workspace.is_none());
        assert_eq!(args.lock_wait_secs, DEFAULT_LOCK_WAIT_SECS);
        assert!(args.deny_path.is_empty());
    }

    #[test]
    fn deny_path_can_be_repeated() {
        let args =
            AcpArgs::try_parse_from(["acp", "--deny-path", "/a", "--deny-path", "/b"]).unwrap();
        assert_eq!(
            args.deny_path,
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }
}
