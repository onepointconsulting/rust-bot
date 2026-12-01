//! The supervisor's HTTP server (`rust-bot bots serve`).
//!
//! Routes:
//! - `POST /supervisor/v1/login`: forwarded to a running Bot's `/v1/login`,
//!   so the roster page can sign in before it knows any Bot's name.
//! - `GET /supervisor/v1/bots`: the roster (chat token).
//! - `POST /supervisor/v1/bots`, `POST .../{name}/enable|disable`,
//!   `DELETE .../{name}`: lifecycle (supervisor-admin token).
//! - `/bots/{name}/ws` and `/bots/{name}/v1/...`: forwarded to that Bot's
//!   gateway without any token check here; the gateway authorizes them.
//! - Everything else: the embedded web UI, so `/` and `/bots/{name}/` load the
//!   same single-page app.

use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::api::rest::SecurityAddon;
use crate::cli::shutdown::wait_for_shutdown_signal;
use crate::supervisor::auth::{
    AuthError, bearer_token, check_admin_token, check_chat_token, error_response,
};
use crate::supervisor::create::{TemplateSource, ensure_shared_credentials};
use crate::supervisor::lifecycle::{self, CreateBotRequest, LifecycleError};
use crate::supervisor::process::{BotManager, BotState};
use crate::supervisor::proxy::{HttpClient, forward_http, new_http_client, proxy_websocket};
use crate::supervisor::registry::{BotManifest, BotStore, RegistryError, SETTINGS_FILE};
use crate::utils::embedded_gateway_ui::BundledGatewayUi;
use crate::utils::embedded_static::fallback_router;

/// How often the supervisor compares the disk with its running Bots.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
/// Template name meaning "a fresh default config".
const DEFAULT_TEMPLATE: &str = "default";

/// Shared by every request. Holds no per-client state.
#[derive(Clone)]
pub struct SupervisorState {
    store: BotStore,
    manager: Arc<BotManager>,
    http: HttpClient,
    public_key_pem: Arc<Vec<u8>>,
}

impl SupervisorState {
    pub fn new(store: BotStore, manager: Arc<BotManager>, public_key_pem: Vec<u8>) -> Self {
        Self {
            store,
            manager,
            http: new_http_client(),
            public_key_pem: Arc::new(public_key_pem),
        }
    }

    fn require_chat_user(&self, headers: &HeaderMap) -> Result<(), AuthError> {
        check_chat_token(bearer_token(headers), &self.public_key_pem).map(|_| ())
    }

    fn require_admin(&self, headers: &HeaderMap) -> Result<(), AuthError> {
        check_admin_token(bearer_token(headers), &self.public_key_pem).map(|_| ())
    }

    async fn summary(&self, manifest: BotManifest) -> BotSummary {
        let state = self.manager.state_of(&manifest.name).await;
        BotSummary::new(manifest, state)
    }

    /// The port to forward to, or the response explaining why there is none.
    async fn proxy_port(&self, name: &str) -> Result<u16, Response> {
        let manifest = match self.store.get(name) {
            Ok(manifest) => manifest,
            Err(RegistryError::NotFound(_) | RegistryError::InvalidName(_)) => {
                return Err(error_response(
                    StatusCode::NOT_FOUND,
                    format!("no Bot named '{name}'"),
                ));
            }
            Err(error) => {
                return Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                ));
            }
        };
        if !manifest.enabled {
            return Err(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Bot '{name}' is disabled"),
            ));
        }
        match self.manager.state_of(name).await {
            BotState::Running => Ok(manifest.port),
            other => Err(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Bot '{name}' is {}", state_label(other)),
            )),
        }
    }
}

/// The port of the first enabled, running Bot in `manifests`. Any Bot can
/// answer a login, because every Bot shares the bots root's users and keys.
pub fn first_running_port(
    manifests: &[BotManifest],
    states: &std::collections::BTreeMap<String, BotState>,
) -> Option<u16> {
    manifests
        .iter()
        .find(|manifest| manifest.enabled && states.get(&manifest.name) == Some(&BotState::Running))
        .map(|manifest| manifest.port)
}

/// One Bot in the roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BotSummary {
    pub name: String,
    pub title: String,
    pub description: String,
    pub enabled: bool,
    pub state: BotState,
}

impl BotSummary {
    fn new(manifest: BotManifest, state: BotState) -> Self {
        Self {
            name: manifest.name,
            title: manifest.title,
            description: manifest.description,
            enabled: manifest.enabled,
            state,
        }
    }
}

/// Body of `POST /supervisor/v1/bots`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateBotBody {
    /// Folder and URL name: lowercase letters, digits, `-` and `_`.
    pub name: String,
    /// Display name; the name when omitted.
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    /// A template in `<root>/templates/`, or `default` (the default) for a
    /// fresh config. Paths are not accepted over HTTP.
    pub template: Option<String>,
    /// A fixed port; the next free one when omitted.
    pub port: Option<u16>,
}

/// The template a create request names. Only names from the templates
/// folder are possible: [`TemplateSource::File`] is CLI-only.
pub fn template_from_request(template: Option<&str>) -> TemplateSource {
    match template.map(str::trim) {
        None | Some("") | Some(DEFAULT_TEMPLATE) => TemplateSource::Default,
        Some(name) => TemplateSource::Named(name.to_string()),
    }
}

/// The HTTP status of each lifecycle refusal.
pub fn lifecycle_status(error: &LifecycleError) -> StatusCode {
    match error {
        LifecycleError::NotFound(_) => StatusCode::NOT_FOUND,
        LifecycleError::InvalidName(_)
        | LifecycleError::UnknownTemplate(_)
        | LifecycleError::InvalidTemplate(_) => StatusCode::BAD_REQUEST,
        LifecycleError::AlreadyExists(_)
        | LifecycleError::StillEnabled(_)
        | LifecycleError::LimitReached(_)
        | LifecycleError::PortUnavailable(_)
        | LifecycleError::Busy => StatusCode::CONFLICT,
        LifecycleError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn state_label(state: BotState) -> &'static str {
    match state {
        BotState::Starting => "starting",
        BotState::Running => "running",
        BotState::Restarting => "restarting",
        BotState::Failed => "failed",
        BotState::Stopped => "stopped",
    }
}

fn lifecycle_response(error: LifecycleError) -> Response {
    error_response(lifecycle_status(&error), error.to_string())
}

/// Run a blocking lifecycle operation off the async runtime.
async fn run_lifecycle<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, LifecycleError> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(lifecycle_response(error)),
        Err(join_error) => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            join_error.to_string(),
        )),
    }
}

/// List every Bot with its state.
#[utoipa::path(
    get,
    path = "/supervisor/v1/bots",
    responses(
        (status = 200, description = "Every Bot in the bots root", body = [BotSummary]),
        (status = 401, description = "Missing or invalid token"),
    ),
    security(("bearerAuth" = [])),
    tag = "bots"
)]
async fn list_bots(State(state): State<SupervisorState>, headers: HeaderMap) -> Response {
    if let Err(error) = state.require_chat_user(&headers) {
        return error.into_response();
    }
    let store = state.store.clone();
    let manifests = tokio::task::spawn_blocking(move || store.list())
        .await
        .unwrap_or_default();
    let states = state.manager.states().await;
    let roster: Vec<BotSummary> = manifests
        .into_iter()
        .map(|manifest| {
            let bot_state = states
                .get(&manifest.name)
                .copied()
                .unwrap_or(BotState::Stopped);
            BotSummary::new(manifest, bot_state)
        })
        .collect();
    Json(roster).into_response()
}

/// Create a Bot from a template. It is enabled and started.
#[utoipa::path(
    post,
    path = "/supervisor/v1/bots",
    request_body = CreateBotBody,
    responses(
        (status = 201, description = "The Bot was created", body = BotSummary),
        (status = 400, description = "Invalid name or template"),
        (status = 401, description = "Missing or invalid token"),
        (status = 403, description = "Not a supervisor-admin token"),
        (status = 409, description = "Name or port taken, or the Bot limit is reached"),
    ),
    security(("bearerAuth" = [])),
    tag = "bots"
)]
async fn create_bot(
    State(state): State<SupervisorState>,
    headers: HeaderMap,
    Json(body): Json<CreateBotBody>,
) -> Response {
    if let Err(error) = state.require_admin(&headers) {
        return error.into_response();
    }
    let request = CreateBotRequest {
        name: body.name,
        title: body.title,
        description: body.description,
        template: template_from_request(body.template.as_deref()),
        port: body.port,
        minimal: false,
    };
    let store = state.store.clone();
    match run_lifecycle(move || lifecycle::create(&store, &request)).await {
        Ok(manifest) => {
            state.manager.reconcile().await;
            (StatusCode::CREATED, Json(state.summary(manifest).await)).into_response()
        }
        Err(response) => response,
    }
}

/// Enable a Bot and start it.
#[utoipa::path(
    post,
    path = "/supervisor/v1/bots/{name}/enable",
    params(("name" = String, Path, description = "Bot name")),
    responses(
        (status = 200, description = "The Bot is enabled", body = BotSummary),
        (status = 403, description = "Not a supervisor-admin token"),
        (status = 404, description = "No such Bot"),
    ),
    security(("bearerAuth" = [])),
    tag = "bots"
)]
async fn enable_bot(
    State(state): State<SupervisorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    set_enabled(state, headers, name, true).await
}

/// Disable a Bot and stop its process (waits for the stop).
#[utoipa::path(
    post,
    path = "/supervisor/v1/bots/{name}/disable",
    params(("name" = String, Path, description = "Bot name")),
    responses(
        (status = 200, description = "The Bot is disabled and stopped", body = BotSummary),
        (status = 403, description = "Not a supervisor-admin token"),
        (status = 404, description = "No such Bot"),
    ),
    security(("bearerAuth" = [])),
    tag = "bots"
)]
async fn disable_bot(
    State(state): State<SupervisorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    set_enabled(state, headers, name, false).await
}

async fn set_enabled(
    state: SupervisorState,
    headers: HeaderMap,
    name: String,
    enabled: bool,
) -> Response {
    if let Err(error) = state.require_admin(&headers) {
        return error.into_response();
    }
    let store = state.store.clone();
    match run_lifecycle(move || lifecycle::set_enabled(&store, &name, enabled)).await {
        Ok(manifest) => {
            state.manager.reconcile().await;
            Json(state.summary(manifest).await).into_response()
        }
        Err(response) => response,
    }
}

/// Move a disabled, stopped Bot to the bots root's `.trash` folder.
#[utoipa::path(
    delete,
    path = "/supervisor/v1/bots/{name}",
    params(("name" = String, Path, description = "Bot name")),
    responses(
        (status = 200, description = "The Bot was moved to .trash"),
        (status = 403, description = "Not a supervisor-admin token"),
        (status = 404, description = "No such Bot"),
        (status = 409, description = "The Bot is still enabled or still stopping"),
    ),
    security(("bearerAuth" = [])),
    tag = "bots"
)]
async fn delete_bot(
    State(state): State<SupervisorState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(error) = state.require_admin(&headers) {
        return error.into_response();
    }
    match state.store.get(&name) {
        Ok(manifest) if manifest.enabled => {
            return lifecycle_response(LifecycleError::StillEnabled(name));
        }
        Ok(_) => {}
        Err(error) => return lifecycle_response(error.into()),
    }
    let bot_state = state.manager.state_of(&name).await;
    if bot_state != BotState::Stopped {
        return error_response(
            StatusCode::CONFLICT,
            format!(
                "Bot '{name}' is still {}; try again shortly",
                state_label(bot_state)
            ),
        );
    }
    let store = state.store.clone();
    let deleted = name.clone();
    match run_lifecycle(move || lifecycle::delete(&store, &deleted)).await {
        Ok(trashed_to) => {
            Json(json!({ "name": name, "trashedTo": trashed_to.display().to_string() }))
                .into_response()
        }
        Err(response) => response,
    }
}

/// Sign in once for every Bot. The supervisor does not check the password
/// itself: it forwards the request to a running Bot's `/v1/login`, whose
/// token every Bot accepts (shared users and keys).
#[utoipa::path(
    post,
    path = "/supervisor/v1/login",
    request_body(content = serde_json::Value, description = "`{\"email\", \"password\"}`, as a Bot's `/v1/login` takes"),
    responses(
        (status = 200, description = "A chat token, as a Bot's `/v1/login` returns it"),
        (status = 401, description = "Wrong email or password"),
        (status = 503, description = "No Bot is running to check the login"),
    ),
    tag = "bots"
)]
async fn login(State(state): State<SupervisorState>, request: Request<Body>) -> Response {
    let store = state.store.clone();
    let manifests = tokio::task::spawn_blocking(move || store.list())
        .await
        .unwrap_or_default();
    let states = state.manager.states().await;
    match first_running_port(&manifests, &states) {
        Some(port) => forward_http(&state.http, port, "/v1/login", request).await,
        None => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no Bot is running, so nobody can sign in yet",
        ),
    }
}

/// Forward a WebSocket connection to the Bot's gateway.
async fn bot_websocket(
    State(state): State<SupervisorState>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    upgrade: WebSocketUpgrade,
) -> Response {
    match state.proxy_port(&name).await {
        Ok(port) => proxy_websocket(upgrade, port, query.as_deref()).await,
        Err(response) => response,
    }
}

/// Forward an HTTP request (`/bots/{name}/v1/...`) to the Bot's gateway.
async fn bot_http(
    State(state): State<SupervisorState>,
    Path((name, rest)): Path<(String, String)>,
    request: Request<Body>,
) -> Response {
    match state.proxy_port(&name).await {
        Ok(port) => forward_http(&state.http, port, &format!("/v1/{rest}"), request).await,
        Err(response) => response,
    }
}

/// The supervisor's OpenAPI document (lifecycle and roster only; forwarded
/// Bot routes are documented by each gateway).
#[derive(OpenApi)]
#[openapi(
    paths(login, list_bots, create_bot, enable_bot, disable_bot, delete_bot),
    components(schemas(BotSummary, CreateBotBody, BotState)),
    modifiers(&SecurityAddon),
    tags((name = "bots", description = "Bot roster and lifecycle")),
)]
pub struct SupervisorApiDoc;

/// The supervisor's routes.
pub fn router(state: SupervisorState) -> Router {
    Router::new()
        .route("/supervisor/v1/login", post(login))
        .route("/supervisor/v1/bots", get(list_bots).post(create_bot))
        .route("/supervisor/v1/bots/{name}", delete(delete_bot))
        .route("/supervisor/v1/bots/{name}/enable", post(enable_bot))
        .route("/supervisor/v1/bots/{name}/disable", post(disable_bot))
        .route("/bots/{name}/ws", get(bot_websocket))
        .route("/bots/{name}/v1/{*rest}", any(bot_http))
        .with_state(state)
        .merge(SwaggerUi::new("/supervisor/swagger-ui").url(
            "/supervisor/api-docs/openapi.json",
            SupervisorApiDoc::openapi(),
        ))
        .fallback_service(fallback_router::<BundledGatewayUi>())
}

/// Where and how `serve` listens.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The bots root.
    pub root: PathBuf,
    /// Bind address; must be loopback.
    pub host: String,
    /// Port; `supervisor.json`'s when `None`.
    pub port: Option<u16>,
}

/// Why the supervisor could not run.
#[derive(Debug)]
pub enum ServeError {
    /// The bind address is not loopback (see [`require_loopback`]).
    NotLoopback(String),
    /// The bots root could not be prepared.
    Setup(String),
    /// Another program already listens on the supervisor's address.
    PortInUse {
        address: SocketAddr,
        /// `<root>/supervisor.json`, where the default port can be changed.
        settings_file: PathBuf,
    },
    /// The supervisor's address could not be bound for another reason
    /// (e.g. a port Windows reserves).
    Bind {
        address: SocketAddr,
        error: io::Error,
    },
    Io(io::Error),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServeError::NotLoopback(host) => write!(
                f,
                "the supervisor only binds to loopback addresses, not '{host}': every request it forwards reaches a Bot from 127.0.0.1, which the Bot treats as local"
            ),
            ServeError::Setup(message) => write!(f, "{message}"),
            ServeError::PortInUse {
                address,
                settings_file,
            } => write!(
                f,
                "port {} on {} is already in use by another program, so no Bot was started. Choose another port with --port, or set \"port\" in {}",
                address.port(),
                address.ip(),
                settings_file.display()
            ),
            ServeError::Bind { address, error } => write!(
                f,
                "cannot listen on {address} ({error}), so no Bot was started. Choose another port with --port"
            ),
            ServeError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ServeError {}

impl From<io::Error> for ServeError {
    fn from(error: io::Error) -> Self {
        ServeError::Io(error)
    }
}

/// Parse `host` and accept only loopback addresses (`127.0.0.1`, `::1`, `localhost`).
pub fn require_loopback(host: &str) -> Result<IpAddr, ServeError> {
    let address = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.parse::<IpAddr>()
            .map_err(|_| ServeError::NotLoopback(host.to_string()))?
    };
    if address.is_loopback() {
        Ok(address)
    } else {
        Err(ServeError::NotLoopback(host.to_string()))
    }
}

/// Listen on the supervisor's address, turning a taken port into
/// [`ServeError::PortInUse`] and any other failure into [`ServeError::Bind`].
pub async fn bind_listener(
    bind: SocketAddr,
    settings_file: PathBuf,
) -> Result<tokio::net::TcpListener, ServeError> {
    tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => ServeError::PortInUse {
                address: bind,
                settings_file,
            },
            _ => ServeError::Bind {
                address: bind,
                error,
            },
        })
}

/// Run the supervisor until Ctrl-C / SIGTERM, then stop every Bot.
///
/// The address is bound before any Bot starts, so a taken port fails fast
/// without starting (and then stopping) every Bot.
pub async fn serve(options: ServeOptions) -> Result<(), ServeError> {
    let address = require_loopback(&options.host)?;
    let store = BotStore::new(&options.root);
    fs::create_dir_all(store.root())?;
    let settings = store
        .settings()
        .map_err(|e| ServeError::Setup(e.to_string()))?;
    let bind = SocketAddr::new(address, options.port.unwrap_or(settings.port));
    let listener = bind_listener(bind, store.root().join(SETTINGS_FILE)).await?;

    ensure_shared_credentials(&store)?;
    let public_key_pem = fs::read(store.public_key_path())?;
    let program = std::env::current_exe()?;

    let manager = Arc::new(BotManager::new(store.clone(), program));
    manager.reconcile().await;
    let ticker = tokio::spawn(reconcile_periodically(Arc::clone(&manager)));

    log::info!(
        "Bot supervisor for {} listening on http://{bind} (Swagger UI: http://{bind}/supervisor/swagger-ui)",
        store.root().display()
    );
    println!("Bot supervisor listening on http://{bind}");

    let app = router(SupervisorState::new(
        store,
        Arc::clone(&manager),
        public_key_pem,
    ));
    let stopping = Arc::clone(&manager);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let signal = wait_for_shutdown_signal().await;
            println!("{signal} received, stopping all Bots...");
            ticker.abort();
            // Stopping the Bots also ends every forwarded WebSocket, which
            // lets the server finish its own graceful shutdown.
            stopping.stop_all().await;
        })
        .await?;
    Ok(())
}

/// Reconcile every [`RECONCILE_INTERVAL`], so changes made with the CLI while
/// the supervisor runs take effect without a restart.
async fn reconcile_periodically(manager: Arc<BotManager>) {
    let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
    interval.tick().await;
    loop {
        interval.tick().await;
        manager.reconcile().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::auth::mint_admin_token;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    /// A bots root with keys and a router over it. Bots are created on disk
    /// only; no gateway process is started (the manager's program does not exist).
    struct Harness {
        _root: tempfile::TempDir,
        store: BotStore,
        app: Router,
    }

    impl Harness {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let store = BotStore::new(root.path());
            ensure_shared_credentials(&store).unwrap();
            let pem = fs::read(store.public_key_path()).unwrap();
            let manager = Arc::new(BotManager::new(
                store.clone(),
                root.path().join("no-such-rust-bot.exe"),
            ));
            let app = router(SupervisorState::new(store.clone(), manager, pem));
            Self {
                _root: root,
                store,
                app,
            }
        }

        fn admin_token(&self) -> String {
            mint_admin_token(&self.store, "admin@example.test", 1).unwrap()
        }

        fn chat_token(&self) -> String {
            crate::security::jwt::generate_jwt_token(
                self.store.private_key_path(),
                crate::supervisor::create::TOKEN_ISSUER,
                "/ws",
                "webui",
                1,
                Some("user@example.test".into()),
                Some(crate::security::jwt::UserRole::Admin),
            )
            .unwrap()
            .token
        }

        async fn call(
            &self,
            method: &str,
            uri: &str,
            token: Option<&str>,
            body: Option<serde_json::Value>,
        ) -> (StatusCode, serde_json::Value) {
            let mut request = Request::builder().method(method).uri(uri);
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let request = match body {
                Some(body) => request
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string())),
                None => request.body(Body::empty()),
            }
            .unwrap();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }
    }

    #[tokio::test]
    async fn the_roster_needs_a_chat_token() {
        let harness = Harness::new();
        let (status, _) = harness.call("GET", "/supervisor/v1/bots", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, roster) = harness
            .call(
                "GET",
                "/supervisor/v1/bots",
                Some(&harness.chat_token()),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(roster, json!([]));
    }

    #[tokio::test]
    async fn lifecycle_routes_refuse_chat_tokens() {
        let harness = Harness::new();
        let chat = harness.chat_token();
        let body = json!({"name": "alpha"});
        let calls = [
            ("POST", "/supervisor/v1/bots", Some(body)),
            ("POST", "/supervisor/v1/bots/alpha/enable", None),
            ("POST", "/supervisor/v1/bots/alpha/disable", None),
            ("DELETE", "/supervisor/v1/bots/alpha", None),
        ];
        for (method, uri, body) in calls {
            let (status, _) = harness.call(method, uri, Some(&chat), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
        assert!(harness.store.list().is_empty());
    }

    #[tokio::test]
    async fn an_admin_creates_disables_and_deletes_a_bot() {
        let harness = Harness::new();
        let admin = harness.admin_token();

        let (status, created) = harness
            .call(
                "POST",
                "/supervisor/v1/bots",
                Some(&admin),
                Some(json!({"name": "alpha", "title": "Alpha"})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["title"], "Alpha");
        assert_eq!(created["enabled"], true);

        let (status, _) = harness
            .call("DELETE", "/supervisor/v1/bots/alpha", Some(&admin), None)
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "an enabled Bot cannot be deleted"
        );

        let (status, disabled) = harness
            .call(
                "POST",
                "/supervisor/v1/bots/alpha/disable",
                Some(&admin),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["state"], "stopped");

        let (status, deleted) = harness
            .call("DELETE", "/supervisor/v1/bots/alpha", Some(&admin), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(deleted["trashedTo"].as_str().unwrap().contains(".trash"));
        assert!(harness.store.list().is_empty());
    }

    #[tokio::test]
    async fn http_create_refuses_unknown_templates_and_bad_names() {
        let harness = Harness::new();
        let admin = harness.admin_token();
        let (status, _) = harness
            .call(
                "POST",
                "/supervisor/v1/bots",
                Some(&admin),
                Some(json!({"name": "a", "template": "../../etc/x"})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = harness
            .call(
                "POST",
                "/supervisor/v1/bots",
                Some(&admin),
                Some(json!({"name": "Not Valid"})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn bot_traffic_for_unknown_or_unavailable_bots_is_refused() {
        let harness = Harness::new();
        let (status, _) = harness
            .call("GET", "/bots/ghost/v1/auth/config", None, None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let admin = harness.admin_token();
        harness
            .call(
                "POST",
                "/supervisor/v1/bots",
                Some(&admin),
                Some(json!({"name": "alpha"})),
            )
            .await;
        harness
            .call(
                "POST",
                "/supervisor/v1/bots/alpha/disable",
                Some(&admin),
                None,
            )
            .await;
        let (status, body) = harness
            .call("GET", "/bots/alpha/v1/auth/config", None, None)
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["message"], "Bot 'alpha' is disabled");
    }

    #[tokio::test]
    async fn login_without_a_running_bot_is_unavailable() {
        let harness = Harness::new();
        let (status, body) = harness
            .call(
                "POST",
                "/supervisor/v1/login",
                None,
                Some(json!({"email": "a@b.c", "password": "x"})),
            )
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no Bot")
        );
    }

    #[test]
    fn logins_go_to_the_first_enabled_running_bot() {
        let manifest = |name: &str, port: u16, enabled: bool| BotManifest {
            name: name.to_string(),
            title: name.to_string(),
            description: String::new(),
            port,
            enabled,
            created_at: String::new(),
        };
        let manifests = [
            manifest("alpha", 1, true),
            manifest("beta", 2, false),
            manifest("gamma", 3, true),
            manifest("delta", 4, true),
        ];
        let states = std::collections::BTreeMap::from([
            ("alpha".to_string(), BotState::Starting),
            ("beta".to_string(), BotState::Running),
            ("gamma".to_string(), BotState::Running),
            ("delta".to_string(), BotState::Running),
        ]);
        assert_eq!(first_running_port(&manifests, &states), Some(3));
        assert_eq!(
            first_running_port(&manifests, &std::collections::BTreeMap::new()),
            None
        );
    }

    #[test]
    fn templates_from_http_are_names_never_paths() {
        assert_eq!(template_from_request(None), TemplateSource::Default);
        assert_eq!(
            template_from_request(Some("default")),
            TemplateSource::Default
        );
        assert_eq!(
            template_from_request(Some("helper")),
            TemplateSource::Named("helper".into())
        );
    }

    #[test]
    fn only_loopback_addresses_are_accepted() {
        for host in ["127.0.0.1", "::1", "localhost"] {
            assert!(require_loopback(host).is_ok(), "{host}");
        }
        for host in ["0.0.0.0", "192.168.1.10", "example.com"] {
            assert!(
                matches!(require_loopback(host), Err(ServeError::NotLoopback(_))),
                "{host}"
            );
        }
    }

    /// A listener holding a loopback port, as another program would.
    fn occupy_a_port() -> std::net::TcpListener {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap()
    }

    #[tokio::test]
    async fn a_taken_port_is_reported_with_how_to_choose_another() {
        let taken = occupy_a_port();
        let address = taken.local_addr().unwrap();
        let settings_file = PathBuf::from("bots").join(SETTINGS_FILE);

        let error = bind_listener(address, settings_file.clone())
            .await
            .expect_err("the port is taken");

        assert!(
            matches!(&error, ServeError::PortInUse { address: reported, .. } if *reported == address),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(&address.port().to_string()), "{message}");
        assert!(message.contains("no Bot was started"), "{message}");
        assert!(message.contains("--port"), "{message}");
        assert!(
            message.contains(&settings_file.display().to_string()),
            "{message}"
        );
    }

    #[tokio::test]
    async fn serve_on_a_taken_port_stops_before_preparing_any_bot() {
        let root = tempfile::tempdir().unwrap();
        let taken = occupy_a_port();

        let result = serve(ServeOptions {
            root: root.path().to_path_buf(),
            host: "127.0.0.1".into(),
            port: Some(taken.local_addr().unwrap().port()),
        })
        .await;

        assert!(
            matches!(result, Err(ServeError::PortInUse { .. })),
            "{result:?}"
        );
        let store = BotStore::new(root.path());
        assert!(
            !store.public_key_path().exists(),
            "the shared keys are created only once the port is ours"
        );
    }
}
