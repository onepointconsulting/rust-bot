//! Running Bot gateway processes.
//!
//! [`BotHandle`] owns one Bot's process: it starts `rust-bot gateway
//! --supervised`, marks the Bot running once its gateway answers, restarts it
//! when it asks to be restarted or crashes (with backoff, giving up after
//! repeated crashes), and stops it by closing its stdin, then killing it after
//! a grace period. [`BotManager`] holds the handles of all Bots and applies the
//! reconcile plan.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::io::{AsyncBufReadExt, AsyncRead, BufReader};
use serde::Serialize;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::agent::acp::transport::{ChildSpec, RunningChild};
use crate::config::child_env::{MissingEnvVars, child_environment};
use crate::config::schema::Config;
use crate::supervisor::reconcile::{ReconcileAction, plan_reconcile};
use crate::supervisor::registry::{BotManifest, BotStore};
use crate::utils::exit_codes::RESTART_REQUESTED;

/// Unauthenticated gateway route polled to tell when a Bot is ready.
pub const READY_PATH: &str = "/v1/auth/config";
/// How long a starting gateway may take before readiness polling gives up.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Pause between readiness polls.
const READY_POLL: Duration = Duration::from_millis(250);
/// Added to a Bot's `gateway.shutdownGraceSecs` before it is killed, so the
/// gateway's own drain always finishes first.
const STOP_MARGIN: Duration = Duration::from_secs(5);
/// Crashes older than this no longer count towards giving up.
const CRASH_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Crashes within [`CRASH_WINDOW`] after which a Bot is marked failed.
const MAX_CRASHES: usize = 5;
/// Longest wait before restarting a crashed Bot.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// What a Bot's process is doing, as shown in the roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BotState {
    /// The process is starting; its gateway does not answer yet.
    Starting,
    /// The gateway answers.
    Running,
    /// It exited and will be started again.
    Restarting,
    /// It cannot be started or kept running; disable and enable it to retry.
    Failed,
    /// Not running.
    Stopped,
}

/// Everything needed to run one Bot's gateway.
#[derive(Debug, Clone)]
pub struct BotLaunch {
    pub name: String,
    /// The rust-bot executable.
    pub program: PathBuf,
    pub config_path: PathBuf,
    pub port: u16,
    /// The Bot's folder, so a relative `.env` or `./logs` resolves per Bot.
    pub working_dir: PathBuf,
    /// The child's entire environment.
    pub env: BTreeMap<String, String>,
    /// How long it may take to stop before it is killed.
    pub grace: Duration,
}

/// The command line of a supervised Bot gateway.
pub fn gateway_args(config_path: &Path, port: u16) -> Vec<OsString> {
    vec![
        OsString::from("gateway"),
        OsString::from("--config"),
        config_path.as_os_str().to_os_string(),
        OsString::from("--port"),
        OsString::from(port.to_string()),
        OsString::from("--supervised"),
    ]
}

/// How to start the process for `launch`.
pub fn bot_child_spec(launch: &BotLaunch) -> ChildSpec {
    ChildSpec {
        program: launch.program.clone(),
        args: gateway_args(&launch.config_path, launch.port),
        env: launch.env.clone(),
        current_dir: Some(launch.working_dir.clone()),
    }
}

/// The environment of a Bot's gateway: what its config references, the
/// provider keys it uses and the basics every program needs (see
/// [`child_environment`]), plus its own log file. The supervisor's other
/// variables, such as `RUST_BOT_CONFIG` or `RUST_BOT_DATA_DIR`, are not passed:
/// they would point every Bot at the same instance.
pub fn bot_environment(
    config: &Config,
    parent_env: &HashMap<String, String>,
    log_path: &Path,
) -> Result<BTreeMap<String, String>, MissingEnvVars> {
    let mut env: BTreeMap<String, String> = child_environment(config, 0, parent_env)?
        .into_iter()
        .collect();
    env.insert("RUST_LOG_FILE".to_string(), log_path.display().to_string());
    env.entry("RUST_LOG".to_string())
        .or_insert_with(|| "info".to_string());
    Ok(env)
}

/// Read a Bot's config without expanding `${VAR}` placeholders, so its
/// environment can be derived from the variables it references.
pub fn read_bot_config(path: &Path) -> Result<Config, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("{} is not a valid config: {e}", path.display()))
}

/// What to do after a Bot's process exited without being asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterExit {
    /// It asked to be restarted.
    RestartNow,
    /// It crashed; start it again after the delay.
    RestartAfter(Duration),
    /// It crashed too often; leave it failed.
    GiveUp,
}

/// Recent crashes of one Bot.
#[derive(Debug, Default)]
pub struct CrashHistory(VecDeque<Instant>);

impl CrashHistory {
    /// Decide what follows an exit with `exit_code` (`None`: no code, or the
    /// process could not be started at all). A restart request is not a
    /// crash; anything else is, including a clean exit nobody asked for.
    pub fn after_exit(&mut self, exit_code: Option<i32>, now: Instant) -> AfterExit {
        if exit_code == Some(RESTART_REQUESTED) {
            return AfterExit::RestartNow;
        }
        self.0.push_back(now);
        while self
            .0
            .front()
            .is_some_and(|crash| now.duration_since(*crash) > CRASH_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= MAX_CRASHES {
            AfterExit::GiveUp
        } else {
            AfterExit::RestartAfter(backoff(self.0.len()))
        }
    }
}

/// 1 s after the first recent crash, then 2, 4, 8 ... up to [`MAX_BACKOFF`].
fn backoff(recent_crashes: usize) -> Duration {
    let exponent = recent_crashes.saturating_sub(1).min(16) as u32;
    Duration::from_secs(2u64.pow(exponent)).min(MAX_BACKOFF)
}

/// A running (or failed) Bot process.
pub struct BotHandle {
    port: u16,
    state: watch::Receiver<BotState>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl BotHandle {
    /// Start running `launch` in the background.
    pub fn start(launch: BotLaunch) -> Self {
        let port = launch.port;
        let (state_tx, state_rx) = watch::channel(BotState::Starting);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run_bot(launch, Arc::new(state_tx), stop_rx));
        Self {
            port,
            state: state_rx,
            stop: stop_tx,
            task: Some(task),
        }
    }

    /// A Bot that could not even be prepared (unreadable config, missing
    /// environment variables). It stays failed until it is stopped.
    pub fn failed(port: u16) -> Self {
        let (_state_tx, state_rx) = watch::channel(BotState::Failed);
        let (stop_tx, _stop_rx) = watch::channel(false);
        Self {
            port,
            state: state_rx,
            stop: stop_tx,
            task: None,
        }
    }

    /// The port the Bot's gateway was started on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// What the process is doing now.
    pub fn state(&self) -> BotState {
        *self.state.borrow()
    }

    /// Stop the process (graceful, then killed after its grace period) and
    /// wait until it is gone.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for BotHandle {
    /// A handle dropped without [`BotHandle::stop`] (a cancelled reconcile)
    /// still stops its process: the background task sees the request and
    /// shuts the gateway down, so no Bot is left running unattended.
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// The life of one Bot: start, watch, restart, until asked to stop.
async fn run_bot(
    launch: BotLaunch,
    state: Arc<watch::Sender<BotState>>,
    mut stop: watch::Receiver<bool>,
) {
    let spec = bot_child_spec(&launch);
    let mut crashes = CrashHistory::default();
    loop {
        state.send_replace(BotState::Starting);
        let exit_code = match RunningChild::spawn(&spec, launch.grace, Box::new(())) {
            Err(error) => {
                log::error!("Bot '{}': cannot start its gateway: {error}", launch.name);
                None
            }
            Ok(mut child) => {
                if let Some(stdout) = child.take_stdout() {
                    tokio::spawn(forward_output(launch.name.clone(), stdout));
                }
                let readiness = tokio::spawn(mark_running_when_ready(
                    launch.name.clone(),
                    launch.port,
                    Arc::clone(&state),
                ));
                let exited = tokio::select! {
                    status = child.wait() => Some(status),
                    _ = stop.wait_for(|stopping| *stopping) => None,
                };
                readiness.abort();
                let Some(status) = exited else {
                    let report = child.shutdown().await;
                    if let Ok(report) = report
                        && report.killed
                    {
                        log::warn!("Bot '{}' did not stop in time and was killed", launch.name);
                    }
                    state.send_replace(BotState::Stopped);
                    return;
                };
                let code = status.and_then(|status| status.code());
                log::warn!("Bot '{}' exited (code {code:?})", launch.name);
                code
            }
        };

        match crashes.after_exit(exit_code, Instant::now()) {
            AfterExit::RestartNow => {
                log::info!("Bot '{}' asked to be restarted", launch.name);
                state.send_replace(BotState::Restarting);
            }
            AfterExit::RestartAfter(delay) => {
                log::warn!(
                    "Bot '{}' will be restarted in {}s",
                    launch.name,
                    delay.as_secs()
                );
                state.send_replace(BotState::Restarting);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = stop.wait_for(|stopping| *stopping) => {
                        state.send_replace(BotState::Stopped);
                        return;
                    }
                }
            }
            AfterExit::GiveUp => {
                log::error!(
                    "Bot '{}' crashed {MAX_CRASHES} times within {}s; giving up until it is disabled and enabled again",
                    launch.name,
                    CRASH_WINDOW.as_secs()
                );
                state.send_replace(BotState::Failed);
                let _ = stop.wait_for(|stopping| *stopping).await;
                state.send_replace(BotState::Stopped);
                return;
            }
        }
    }
}

/// Poll the gateway until it answers, then mark the Bot running.
async fn mark_running_when_ready(name: String, port: u16, state: Arc<watch::Sender<BotState>>) {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return;
    };
    let url = format!("http://127.0.0.1:{port}{READY_PATH}");
    let started = Instant::now();
    while started.elapsed() < READY_TIMEOUT {
        if let Ok(response) = client.get(&url).send().await
            && response.status().is_success()
        {
            state.send_if_modified(|current| {
                let starting = *current == BotState::Starting;
                if starting {
                    *current = BotState::Running;
                }
                starting
            });
            log::info!("Bot '{name}' is running on port {port}");
            return;
        }
        tokio::time::sleep(READY_POLL).await;
    }
    log::warn!(
        "Bot '{name}' did not answer on port {port} within {}s",
        READY_TIMEOUT.as_secs()
    );
}

/// Keep reading a Bot's stdout (it would block on a full pipe) and log it.
async fn forward_output(name: String, stdout: impl AsyncRead + Unpin) {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(Ok(line)) = lines.next().await {
        if !line.trim().is_empty() {
            log::info!("[{name}] {line}");
        }
    }
}

/// The processes of every Bot in one bots root.
pub struct BotManager {
    store: BotStore,
    program: PathBuf,
    parent_env: HashMap<String, String>,
    bots: Mutex<BTreeMap<String, BotHandle>>,
    /// One reconcile (or stop-all) at a time. Holds `true` once
    /// [`BotManager::stop_all`] ran, after which reconcile starts nothing.
    reconciling: Mutex<bool>,
}

impl BotManager {
    /// A manager that starts Bots with `program` (normally the running
    /// rust-bot executable) and derives their environments from this process's.
    pub fn new(store: BotStore, program: PathBuf) -> Self {
        Self {
            store,
            program,
            parent_env: std::env::vars().collect(),
            bots: Mutex::new(BTreeMap::new()),
            reconciling: Mutex::new(false),
        }
    }

    /// The state of every Bot with a process (or a failed attempt at one).
    pub async fn states(&self) -> BTreeMap<String, BotState> {
        self.bots
            .lock()
            .await
            .iter()
            .map(|(name, handle)| (name.clone(), handle.state()))
            .collect()
    }

    /// One Bot's state; [`BotState::Stopped`] when it has no process.
    pub async fn state_of(&self, name: &str) -> BotState {
        self.bots
            .lock()
            .await
            .get(name)
            .map_or(BotState::Stopped, BotHandle::state)
    }

    /// Start and stop processes so they match the manifests on disk.
    pub async fn reconcile(&self) {
        let stopped_for_good = self.reconciling.lock().await;
        if *stopped_for_good {
            return;
        }
        let store = self.store.clone();
        let manifests = tokio::task::spawn_blocking(move || store.list())
            .await
            .unwrap_or_default();
        let running: BTreeMap<String, u16> = self
            .bots
            .lock()
            .await
            .iter()
            .map(|(name, handle)| (name.clone(), handle.port()))
            .collect();
        for action in plan_reconcile(&manifests, &running) {
            match action {
                ReconcileAction::Stop(name) => self.stop_bot(&name).await,
                ReconcileAction::Start(manifest) => self.start_bot(&manifest).await,
                ReconcileAction::Restart(manifest) => {
                    self.stop_bot(&manifest.name).await;
                    self.start_bot(&manifest).await;
                }
            }
        }
    }

    /// Stop every Bot, in parallel, and wait until all are gone. Later
    /// reconciles do nothing, so a timer firing during shutdown cannot start
    /// Bots again.
    pub async fn stop_all(&self) {
        let mut stopped_for_good = self.reconciling.lock().await;
        *stopped_for_good = true;
        let handles = std::mem::take(&mut *self.bots.lock().await);
        futures::future::join_all(handles.into_values().map(BotHandle::stop)).await;
    }

    async fn stop_bot(&self, name: &str) {
        let handle = self.bots.lock().await.remove(name);
        if let Some(handle) = handle {
            log::info!("Stopping Bot '{name}'");
            handle.stop().await;
        }
    }

    async fn start_bot(&self, manifest: &BotManifest) {
        let handle = match self.launch_for(manifest) {
            Ok(launch) => {
                log::info!("Starting Bot '{}' on port {}", manifest.name, manifest.port);
                BotHandle::start(launch)
            }
            Err(message) => {
                log::error!("Bot '{}' cannot be started: {message}", manifest.name);
                BotHandle::failed(manifest.port)
            }
        };
        self.bots.lock().await.insert(manifest.name.clone(), handle);
    }

    fn launch_for(&self, manifest: &BotManifest) -> Result<BotLaunch, String> {
        let config_path = self.store.config_path(&manifest.name);
        let config = read_bot_config(&config_path)?;
        let env = bot_environment(
            &config,
            &self.parent_env,
            &self.store.log_path(&manifest.name),
        )
        .map_err(|e| e.to_string())?;
        Ok(BotLaunch {
            name: manifest.name.clone(),
            program: self.program.clone(),
            config_path,
            port: manifest.port,
            working_dir: self.store.bot_dir(&manifest.name),
            env,
            grace: Duration::from_secs(config.gateway.shutdown_grace_secs) + STOP_MARGIN,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> BotLaunch {
        BotLaunch {
            name: "alpha".to_string(),
            program: PathBuf::from("rust-bot"),
            config_path: PathBuf::from("/bots/alpha/.rust-bot/config.json"),
            port: 18811,
            working_dir: PathBuf::from("/bots/alpha"),
            env: BTreeMap::new(),
            grace: Duration::from_secs(13),
        }
    }

    #[test]
    fn the_child_runs_a_supervised_gateway_in_the_bots_folder() {
        let spec = bot_child_spec(&launch());
        let args: Vec<String> = spec
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "gateway",
                "--config",
                "/bots/alpha/.rust-bot/config.json",
                "--port",
                "18811",
                "--supervised"
            ]
        );
        assert_eq!(spec.current_dir, Some(PathBuf::from("/bots/alpha")));
    }

    #[test]
    fn the_environment_has_the_bots_log_file_and_not_the_supervisors_instance() {
        let parent: HashMap<String, String> = [
            ("RUST_BOT_CONFIG", "/somewhere/config.json"),
            ("RUST_BOT_DATA_DIR", "/somewhere"),
            ("UNRELATED_SECRET", "x"),
            ("RUST_LOG_FILE", "./logs/supervisor.log"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        let log = PathBuf::from("/bots/alpha/.rust-bot/logs/rust-bot.log");
        let env = bot_environment(&Config::default(), &parent, &log).unwrap();
        assert_eq!(env["RUST_LOG_FILE"], log.display().to_string());
        assert_eq!(env["RUST_LOG"], "info");
        for absent in ["RUST_BOT_CONFIG", "RUST_BOT_DATA_DIR", "UNRELATED_SECRET"] {
            assert!(!env.contains_key(absent), "{absent} must not reach a Bot");
        }
    }

    #[test]
    fn a_restart_request_is_not_a_crash() {
        let mut history = CrashHistory::default();
        let now = Instant::now();
        for _ in 0..10 {
            assert_eq!(
                history.after_exit(Some(RESTART_REQUESTED), now),
                AfterExit::RestartNow
            );
        }
        assert_eq!(
            history.after_exit(Some(1), now),
            AfterExit::RestartAfter(Duration::from_secs(1))
        );
    }

    #[test]
    fn crashes_back_off_then_give_up() {
        let mut history = CrashHistory::default();
        let now = Instant::now();
        let delays: Vec<AfterExit> = (0..5).map(|_| history.after_exit(Some(1), now)).collect();
        assert_eq!(
            delays,
            [
                AfterExit::RestartAfter(Duration::from_secs(1)),
                AfterExit::RestartAfter(Duration::from_secs(2)),
                AfterExit::RestartAfter(Duration::from_secs(4)),
                AfterExit::RestartAfter(Duration::from_secs(8)),
                AfterExit::GiveUp,
            ]
        );
    }

    #[test]
    fn old_crashes_are_forgotten() {
        let mut history = CrashHistory::default();
        let start = Instant::now();
        for _ in 0..4 {
            history.after_exit(None, start);
        }
        let later = start + CRASH_WINDOW + Duration::from_secs(1);
        assert_eq!(
            history.after_exit(None, later),
            AfterExit::RestartAfter(Duration::from_secs(1))
        );
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(20), MAX_BACKOFF);
    }

    #[tokio::test]
    async fn a_failed_bot_reports_failed_and_stops_at_once() {
        let handle = BotHandle::failed(18800);
        assert_eq!(handle.state(), BotState::Failed);
        assert_eq!(handle.port(), 18800);
        tokio::time::timeout(Duration::from_secs(1), handle.stop())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn after_stop_all_a_reconcile_starts_nothing() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        let request = crate::supervisor::lifecycle::CreateBotRequest {
            name: "alpha".to_string(),
            title: None,
            description: String::new(),
            template: crate::supervisor::create::TemplateSource::Default,
            port: None,
            minimal: false,
        };
        crate::supervisor::lifecycle::create(&store, &request).unwrap();
        let manager = BotManager::new(store, root.path().join("no-such-rust-bot.exe"));
        manager.stop_all().await;
        manager.reconcile().await;
        assert!(manager.states().await.is_empty());
    }

    #[tokio::test]
    async fn a_manager_without_bots_reconciles_to_nothing() {
        let root = tempfile::tempdir().unwrap();
        let manager = BotManager::new(BotStore::new(root.path()), PathBuf::from("rust-bot"));
        manager.reconcile().await;
        assert!(manager.states().await.is_empty());
        assert_eq!(manager.state_of("alpha").await, BotState::Stopped);
    }
}
