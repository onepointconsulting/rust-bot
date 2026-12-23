//! Top-level signal-driven composition: login, the gateway WebSocket
//! connection lifecycle (connect / reconnect-with-backoff / manual retry),
//! and dispatching inbound [`ServerEvent`]s into the `entries` transcript
//! via `state.rs`'s pure reducers.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

// Aliased/anonymous imports: `leptos::prelude::*` (below) also re-exports
// `reactive_graph::owner::{LocalStorage, Storage}` — the arena-storage
// marker type and trait used for `RwSignal<T, LocalStorage>` (see
// `WsContext::ws_sender`) — which would otherwise collide with gloo_storage's
// unrelated same-named browser-storage type/trait.
use gloo_storage::LocalStorage as BrowserLocalStorage;
use gloo_storage::SessionStorage;
use gloo_storage::Storage as _;
use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use chat_ui::api::login;
use chat_ui::components::{BotSwitcher, LoginForm};
use chat_ui::models::{
    now_rfc3339, AcpAgentSummary, BotChoice, ChatEntry, ImageAttachment, McpCustomServerSummary,
    McpPresetSummary, OutgoingMessage, Role, SessionListItem, SessionSummaryPopup,
    SessionTokenUsage, SkillSummary, SpawnTaskSummary, ToolSummary, WorkspaceDialogState,
    WorkspaceDirectoryEntry,
};

use crate::api::{self, WsSender};
use crate::bot_base::{self, BotBase};
use crate::bot_roster::{fetch_roster, RosterProbe};
use crate::components::{
    add_server_success_message, after_reconnect, apply_enabled, apply_mcp_server, apply_on_demand,
    apply_tool_config, dismiss_startup_warnings, insert_mcp_server, model_preset_notice,
    model_preset_picker_names, provider_notice, visible_startup_warnings, ChatShell,
    McpChangeRequest, ProviderAddRequest, ProviderExtras, ProviderModelsState, SettingsActions,
    SettingsPage, SettingsPanel, ToggleRequest, ToolConfigChange, ADD_BUSY_KEY,
    MODEL_PRESET_ADD_BUSY_KEY, PROVIDER_ADD_BUSY_KEY,
};
use crate::protocol::{self, ServerEvent};
use crate::state::{self, startup_view, ConfigFileView, ConnectionStatus, MainView, StartupView};
use crate::storage_keys::CHAT_ID_STORAGE_KEY;
use crate::storage_keys::CHAT_OPEN_STORAGE_KEY;
use crate::storage_keys::EMAIL_STORAGE_KEY;
use crate::storage_keys::EXPANDED_STORAGE_KEY;
use crate::storage_keys::SIDEBAR_OPEN_STORAGE_KEY;
use crate::storage_keys::TOKEN_STORAGE_KEY;

const ENTRIES_STORAGE_KEY: &str = "rust-bot-websockets-chat-entries";
const EMBED_STORAGE_KEY: &str = "rust-bot-websockets-chat-embed";

/// Persisted in `LocalStorage` (survives across tabs and reloads, unlike
/// `SessionStorage`) because the gateway's `allow_from` allow-list is keyed
/// by `client_id` — a reconnect should present the same identity it used
/// before, not a fresh random one on every page load.
const CLIENT_ID_STORAGE_KEY: &str = "rust-bot-websockets-chat-client-id";

/// The gateway WebSocket path this app connects to. Must match the backend
/// config's `channels.extra["websocket"].path` (`WebSocketConfig::path`
/// server-side) — there's no discovery mechanism, so a mismatch here means
/// every connection attempt is rejected at the upgrade.
///
/// Deliberately NOT the server-side default of `"/"`: the gateway registers
/// the WebSocket upgrade handler as a literal route at `channels.websocket.path`,
/// which takes priority over the static-file fallback that serves this app's
/// own `index.html` when `gateway.webRoot` points at this app's built `dist/`.
/// With path `"/"`, a plain browser page-load GET to `/` always lands on the
/// upgrade handler instead of the SPA shell, and axum rejects it with
/// "Connection header did not include 'upgrade'" — the SPA never loads. Using
/// a non-root path here (and in the backend config's `channels.websocket.path`
/// + matching `jwt.aud`, which must always equal it) leaves `/` free for the
/// static UI while the WebSocket lives at its own path.
const GATEWAY_WS_PATH: &str = "/ws";

/// Max user/assistant exchanges kept in `SessionStorage` across a refresh.
const MAX_STORED_TURNS: usize = 10;

fn read_stored_token() -> Option<String> {
    SessionStorage::get::<String>(TOKEN_STORAGE_KEY).ok()
}

fn read_stored_email() -> Option<String> {
    SessionStorage::get::<String>(EMAIL_STORAGE_KEY).ok()
}

fn persist_email(email: &str) {
    let _ = SessionStorage::set(EMAIL_STORAGE_KEY, email);
}

/// The transcript's storage key, scoped to this page's Bot (see `bot_base`).
fn entries_storage_key() -> String {
    bot_base::scoped_storage_key(ENTRIES_STORAGE_KEY, bot_base::page_bot().as_ref())
}

/// The current chat id's storage key, scoped to this page's Bot.
fn chat_id_storage_key() -> String {
    bot_base::scoped_storage_key(CHAT_ID_STORAGE_KEY, bot_base::page_bot().as_ref())
}

fn read_stored_entries() -> Vec<ChatEntry> {
    SessionStorage::get::<Vec<ChatEntry>>(&entries_storage_key()).unwrap_or_default()
}

/// `data:` attachments are re-encoded, in-memory image bytes; they are far
/// too large (and pointless) to round-trip through SessionStorage, so only
/// `http(s)://` attachments survive a page refresh.
fn strip_data_url_attachments(entries: &[ChatEntry]) -> Vec<ChatEntry> {
    entries
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            entry
                .attachments
                .retain(|attachment| !attachment.url.starts_with("data:"));
            entry
        })
        .collect()
}

/// Snapshot `entries` to SessionStorage for the next page load.
///
/// Trimmed as well as sanitized: an `attached` history snapshot can be up to
/// the gateway's `MAX_HISTORY_MESSAGES` (500) rows, which is fine to hold in
/// memory but would push a long chat past the ~5 MB storage quota and fail
/// the whole write. The push path has already trimmed by the time it calls
/// here, so this is a no-op there.
fn persist_entries(entries: &[ChatEntry]) {
    let sanitized = strip_data_url_attachments(entries);
    let trimmed = trim_to_max_turns(sanitized, MAX_STORED_TURNS);
    let _ = SessionStorage::set(entries_storage_key(), &trimmed);
}

fn clear_stored_entries() {
    SessionStorage::delete(entries_storage_key());
}

fn next_entry_id(entries: &[ChatEntry]) -> u64 {
    entries
        .iter()
        .map(|e| e.id)
        .max()
        .map(|id| id + 1)
        .unwrap_or(0)
}

/// Keep the last `max_turns` user messages and everything after the first kept user message.
fn trim_to_max_turns(entries: Vec<ChatEntry>, max_turns: usize) -> Vec<ChatEntry> {
    let user_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.role == Role::User)
        .map(|(index, _)| index)
        .collect();

    if user_indices.len() <= max_turns {
        return entries;
    }

    let start = user_indices[user_indices.len() - max_turns];
    entries[start..].to_vec()
}

/// Read (once) or mint a stable per-browser `client_id`.
fn read_stored_chat_id() -> Option<String> {
    BrowserLocalStorage::get::<String>(&chat_id_storage_key())
        .ok()
        .filter(|id| !id.is_empty())
}

fn persist_chat_id(chat_id: &str) {
    let _ = BrowserLocalStorage::set(chat_id_storage_key(), &chat_id.to_string());
}

fn clear_stored_chat_id() {
    BrowserLocalStorage::delete(chat_id_storage_key());
}

/// Remember `chat_id` in memory and localStorage so a refresh or browser
/// restart keeps appending to the same gateway session.
fn adopt_chat_id(ctx: &WsContext, chat_id: String) {
    persist_chat_id(&chat_id);
    ctx.chat_id.set(Some(chat_id));
}

/// Ask the gateway for the model-preset catalogue. The `model_presets` reply fills the
/// composer's model picker (and the Models settings page); it is not role-restricted.
fn request_model_presets(ctx: &WsContext) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_model_presets(),
        "Failed to encode the model presets request.",
    );
}

fn read_or_create_client_id() -> String {
    if let Ok(existing) = BrowserLocalStorage::get::<String>(CLIENT_ID_STORAGE_KEY) {
        if !existing.is_empty() {
            return existing;
        }
    }
    let generated = Uuid::new_v4().to_string();
    let _ = BrowserLocalStorage::set(CLIENT_ID_STORAGE_KEY, &generated);
    generated
}

/// Read `#token=` off the page URL, persist it, and strip the hash so the
/// JWT is not left in history/referrer. Returns the token when present.
fn consume_hash_token() -> Option<String> {
    let window = web_sys::window()?;
    let location = window.location();
    let hash = location.hash().ok()?;
    let token = crate::sso_handoff::token_from_hash(&hash)?;
    if let (Ok(history), Ok(pathname), Ok(search)) =
        (window.history(), location.pathname(), location.search())
    {
        let url = format!("{pathname}{search}");
        let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&url));
    }
    Some(token)
}

fn read_embed_mode() -> bool {
    SessionStorage::get::<bool>(EMBED_STORAGE_KEY).unwrap_or(false)
}

fn persist_embed_mode(embed: bool) {
    let _ = SessionStorage::set(EMBED_STORAGE_KEY, &embed);
}

/// Parse an optional `?wsBase=...` query parameter off the current page
/// URL, letting local dev point the WebSocket connection at a gateway
/// running on a different port than the one Trunk itself serves from (e.g.
/// `trunk serve --open` then visiting
/// `http://127.0.0.1:8902/?wsBase=ws://127.0.0.1:18790`). Read once at
/// startup; a single well-known key doesn't need a query-string crate.
fn read_ws_base_override() -> Option<String> {
    let window = web_sys::window()?;
    let search = window.location().search().ok()?;
    let query = search.strip_prefix('?')?;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next()?;
        if key == "wsBase" {
            let raw_value = parts.next().unwrap_or_default();
            let decoded = js_sys::decode_uri_component(raw_value)
                .ok()
                .and_then(|value| value.as_string())
                .unwrap_or_else(|| raw_value.to_string());
            return (!decoded.is_empty()).then_some(decoded);
        }
    }
    None
}

/// Build the gateway WebSocket URL for the current page's origin (or the
/// `?wsBase=` override), [`GATEWAY_WS_PATH`], and the given `client_id`/`token`.
/// `token` is `None` for a guest connection (see [`WsContext::require_login`]).
fn build_gateway_ws_url(
    client_id: &str,
    token: Option<&str>,
    ws_base_override: Option<&str>,
) -> String {
    let (scheme, host) = web_sys::window()
        .map(|window| {
            let location = window.location();
            let scheme = location.protocol().unwrap_or_else(|_| "http:".to_string());
            let host = location.host().unwrap_or_default();
            (scheme.trim_end_matches(':').to_string(), host)
        })
        .unwrap_or_else(|| ("http".to_string(), String::new()));
    state::build_ws_url(
        &scheme,
        &host,
        &chat_ui::api::api_url(&bot_base::page_prefix(), GATEWAY_WS_PATH),
        client_id,
        token,
        ws_base_override,
    )
}

/// The sidebar's Bot switcher on `bot`'s page. The roster is loaded whenever
/// a token arrives (it needs one); choosing navigates to the chosen page.
fn bot_switcher_for(bot: BotBase, token: RwSignal<Option<String>>) -> BotSwitcher {
    let bots = RwSignal::new(Vec::<BotChoice>::new());
    Effect::new(move |_| {
        let Some(jwt) = token.get() else {
            return;
        };
        spawn_local(async move {
            if let RosterProbe::Roster(roster) = fetch_roster(Some(&jwt)).await {
                bots.set(roster);
            }
        });
    });
    BotSwitcher {
        current: bot.name,
        bots: bots.into(),
        on_switch: Callback::new(|choice: String| {
            bot_base::navigate_to(&bot_base::switch_target_path(&choice));
        }),
    }
}

/// A server event's `/v1/media/...` URLs as attachments this page can load:
/// under the page's Bot prefix and stamped with the session token.
fn media_attachments(ctx: &WsContext, media: Vec<String>) -> Vec<ImageAttachment> {
    state::media_urls_to_attachments(
        media,
        &bot_base::page_prefix(),
        ctx.token.get_untracked().as_deref(),
    )
}

/// The gateway's websocket ingestion (`store_inbound_attachments` in
/// `src/security/attachment_ingress.rs`) only accepts inline `data:` URL
/// attachments shaped as `{"data_url": "data:..."}` — unlike the REST API's
/// more permissive `image_url` shape, it does not accept `http(s)://`
/// references. `http(s)://` attachments therefore stay visible locally (as
/// attachment chips on the user's own bubble) but are not forwarded to the
/// gateway as part of the turn; only `data:` attachments (the common case
/// from the file picker or a paste) are.
fn build_media_payload(attachments: &[ImageAttachment]) -> Option<Vec<serde_json::Value>> {
    let items: Vec<serde_json::Value> = attachments
        .iter()
        .filter(|attachment| attachment.url.starts_with("data:"))
        .map(|attachment| serde_json::json!({ "data_url": attachment.url }))
        .collect();
    (!items.is_empty()).then_some(items)
}

/// Everything the WebSocket connection lifecycle (`open_connection`,
/// `schedule_reconnect`, `dispatch_server_event`, ...) needs, bundled so
/// those free functions take one argument instead of a dozen signals.
///
/// Every field is a `Copy` `RwSignal` handle (the one field that wraps
/// non-`Send`/non-`Sync` data, `ws_sender`, uses `RwSignal::new_local` —
/// see its own doc comment), which makes `WsContext` itself `Copy`. That
/// matters because `chat_ui::components::{LoginForm, ChatInput}` require
/// their callback props (`on_submit`, `on_send`) to be `Fn + 'static +
/// Copy`, and those callbacks close over a `WsContext`.
#[derive(Clone, Copy)]
struct WsContext {
    token: RwSignal<Option<String>>,
    /// This gateway instance's login policy, from `GET /v1/auth/config`.
    /// `None` until the fetch resolves (treated as "assume login required"
    /// wherever that matters — see [`open_connection`] and
    /// [`handle_connection_closed`]); `Some(false)` means the gateway
    /// allows guest connections with no JWT at all.
    require_login: RwSignal<Option<bool>>,
    client_id: RwSignal<String>,
    chat_id: RwSignal<Option<String>>,
    connection_status: RwSignal<ConnectionStatus>,
    entries: RwSignal<Vec<ChatEntry>>,
    next_id: RwSignal<u64>,
    turn_index: RwSignal<HashMap<String, u64>>,
    /// The chat's in-flight turn, if any — not necessarily one this tab
    /// sent: [`ServerEvent::User`] adopts a turn a *different* connection
    /// sent for the same chat the same way [`start_local_turn`] adopts one
    /// sent from here, so a chat this tab is only watching still ends up
    /// with this set while that turn runs.
    ///
    /// `delta`/`stream_end`/`reasoning_delta`/`reasoning_end` events from
    /// the gateway (see `protocol::ServerEvent`) carry only a `stream_id`,
    /// never a `turn_id` — those streaming events aren't scoped to a turn
    /// on the wire at all. Since this UI only ever has one turn in flight
    /// at a time (`ChatInput`'s `pending` prop is `true` while this signal
    /// is `Some`, which also keeps the Stop button up across tool waits),
    /// the active turn is unambiguous, so those events are routed to
    /// whichever turn_id is recorded here rather than to anything parsed
    /// from the event's own payload.
    active_turn_id: RwSignal<Option<String>>,
    /// The turn the user pressed Stop for, until the gateway confirms or
    /// rejects the abort. Streamed text for it is dropped meanwhile (see
    /// [`state::should_render_stream_text`]), so the transcript stops at once
    /// even while a backlog of frames is still arriving.
    stopping_turn_id: RwSignal<Option<String>>,
    chat_error: RwSignal<Option<String>>,
    /// 0-indexed count of reconnect attempts since the last successful
    /// connection, per the convention shared with
    /// [`state::compute_backoff_delay_ms`] and
    /// [`state::reconnect_attempts_exhausted`].
    reconnect_attempt: RwSignal<u32>,
    reconnect_exhausted: RwSignal<bool>,
    ws_base_override: RwSignal<Option<String>>,
    /// The current socket's send half, if connected. `RwSignal::new_local`
    /// (rather than `RwSignal::new`) because `WsSender` wraps a
    /// browser-only `web_sys`/`gloo_net` type that is not `Send`/`Sync`
    /// (unlike every other field here, which is plain, thread-agnostic
    /// data) — `LocalStorage`-backed signals drop the `Send + Sync` bound
    /// in exchange for being pinned to the thread that created them, which
    /// is exactly right for a `wasm32-unknown-unknown` CSR app that only
    /// ever runs on the browser's single JS thread.
    ws_sender: RwSignal<Rc<RefCell<Option<WsSender>>>, LocalStorage>,
    /// Bumped by every [`open_connection`]/[`close_connection`] call. A
    /// receive loop captures this value at open and ignores both inbound
    /// events and `on_close` when it no longer matches — otherwise a
    /// superseded socket whose receive half is still alive would keep
    /// applying `delta`s onto the same transcript (doubled streaming text)
    /// and its close would trigger a redundant reconnect.
    /// See [`handle_connection_closed`].
    generation: RwSignal<u64>,
    /// From the gateway `ready` event: whether this channel will stream
    /// token `delta`s. After the first visible token, drives the in-progress
    /// indicator (blinking cursor vs nothing); the thinking spinner is shown
    /// until then in either mode. Defaults to `false` until `ready` arrives,
    /// matching the server's `WebSocketConfig.streaming` default.
    token_streaming: RwSignal<bool>,
    /// This connection's `websocket:*` chats, for the sessions sidebar.
    /// Refreshed by [`request_chat_list`] on `ready`/`attached` and after
    /// each turn finishes, since title generation runs asynchronously with
    /// no push notification when it completes.
    sessions: RwSignal<Vec<SessionListItem>>,
    /// A sidebar session the user picked while the socket was down, to be
    /// attached as soon as `ready` arrives on the reopened connection. Takes
    /// priority over resuming [`Self::chat_id`], since it is the more recent
    /// intent. Cleared once the `attach` envelope is sent.
    pending_attach: RwSignal<Option<String>>,
    /// When true, the next `delta` / `reasoning_delta` for the active turn
    /// opens a new assistant bubble instead of appending to the one just
    /// closed by a `resuming` `stream_end`. Delayed until that first token
    /// so a following `tool_hint` still attaches to the thought that
    /// requested the tools — matching session history, which stores one
    /// assistant message per LLM round.
    split_stream_on_next_delta: RwSignal<bool>,
    /// The process/session model-preset catalog, from the active chat's
    /// `attached` frame. Empty until the first attach ack (or on an older
    /// gateway that doesn't send it), which hides `ChatInput`'s picker.
    model_presets: RwSignal<Vec<String>>,
    /// This chat's resolved preset selection ("default" when there's no
    /// session override). Applied optimistically by
    /// [`request_set_model_preset`] and reconciled by the `attached` /
    /// `model_preset_set` acks.
    model_preset: RwSignal<String>,
    /// This chat's resolved agent mode (`standard` / `minimal` / `no_mcp`).
    agent_mode: RwSignal<String>,
    /// This chat's lifetime token/cost totals, from the active chat's
    /// `attached` frame and refreshed by `session_updated` after each turn.
    /// `None` hides the usage chip entirely — a brand new chat, a session
    /// that predates usage tracking, or an older gateway that doesn't send
    /// the field yet.
    session_usage: RwSignal<Option<SessionTokenUsage>>,
    /// Skills installed on this process (workspace + builtin), from the
    /// gateway's `skills` event. Empty until the first `ready` round-trip
    /// (or on an older gateway that doesn't send it), which hides
    /// `ChatInput`'s skills popup.
    skills: RwSignal<Vec<SkillSummary>>,
    /// Tools visible under the active chat's agent mode, from the gateway's
    /// `tools` event. Chat- and mode-scoped (unlike `skills`), so it is
    /// re-requested each time the tools popup opens rather than once per
    /// connection. Empty until the first reply.
    tools: RwSignal<Vec<ToolSummary>>,
    /// What fills the main area: the chat or one of the list pages. Always the
    /// chat on page load and not persisted anywhere, so a reload never opens a page.
    main_view: RwSignal<MainView>,
    /// MCP presets from the gateway's `mcp_presets` event. Only filled while
    /// the MCP list is open; cleared whenever it closes.
    mcp_presets: RwSignal<Vec<McpPresetSummary>>,
    /// Configured MCP servers that are not presets, from the same event.
    mcp_custom: RwSignal<Vec<McpCustomServerSummary>>,
    /// Whether the reply to the latest `list_mcp_presets` request has arrived
    /// (drives the page's loading line).
    mcp_loaded: RwSignal<bool>,
    /// Whether the gateway lets this connection change MCP settings (signed in and
    /// running on the gateway machine). The list is read-only when `false`.
    mcp_can_modify: RwSignal<bool>,
    /// The preset a change request is in flight for.
    mcp_busy: RwSignal<Option<String>>,
    /// The last failed change as `(preset name, message)`, shown under that row.
    mcp_row_error: RwSignal<Option<(String, String)>>,
    /// Presets changed since the page was loaded; they need a restart. Kept when the
    /// list closes, since the restart is still pending.
    mcp_changed: RwSignal<Vec<String>>,
    /// The signed-in user's role from the connection's `ready` frame (`None` until
    /// it arrives, or on older gateways). Shown in the account menu; through
    /// [`protocol::is_admin_role`] it also decides whether the Settings button shows.
    user_role: RwSignal<Option<String>>,
    /// Tool sections the gateway left out at start-up, from the latest `ready` frame
    /// (sent to administrators only). Shown in the start-up warnings strip.
    startup_warnings: RwSignal<Vec<protocol::StartupWarning>>,
    /// Whether the Settings dialog is open.
    settings_open: RwSignal<bool>,
    /// What the dialog's configuration file editor shows. Only filled while the
    /// editor is open; the file's text is never kept once it closes.
    config_file: RwSignal<ConfigFileView>,
    /// Whether a save of the configuration file is in flight.
    config_saving: RwSignal<bool>,
    /// The last failed configuration file request, shown in the dialog.
    config_error: RwSignal<Option<String>>,
    /// Whether the "restart the rust-bot process" notice is showing.
    config_saved_notice: RwSignal<bool>,
    /// The Settings dialog's Tools and MCP Servers pages: which one is open and what
    /// they list. Only filled while the dialog is open; cleared whenever it closes.
    settings_panel: SettingsPanel,
    /// Durable ACP child agents from the gateway's `subagents` event. Only filled
    /// while the sub-agents page is open; cleared whenever it closes.
    subagent_agents: RwSignal<Vec<AcpAgentSummary>>,
    /// Spawn tasks from the same event (the ones from the user's own chats).
    spawn_tasks: RwSignal<Vec<SpawnTaskSummary>>,
    /// Whether the gateway has child agents (ACP) switched on.
    subagents_acp_enabled: RwSignal<bool>,
    /// Whether the reply to the latest `list_subagents` request has arrived.
    subagents_loaded: RwSignal<bool>,
    /// How many background sub-agents the active chat has running, from the
    /// `background_agents` field of `goal_status` frames. Reset on attach (the
    /// gateway re-sends a non-zero count right after) and on disconnect.
    background_agents: RwSignal<usize>,
    /// Whether the agent is working on a finished sub-agent's result, from the
    /// `working_on_results` field of `goal_status` frames. Reset like
    /// `background_agents`.
    working_on_results: RwSignal<bool>,
    /// The latest tool call or note of that work, shown under the banner.
    background_hint: RwSignal<Option<String>>,
    /// Sidebar Summary dialog: `None` when closed, `Some` with empty
    /// `text` while the `get_session_summary` reply is in flight.
    summary_popup: RwSignal<Option<SessionSummaryPopup>>,
    /// Sidebar Workspace dialog: `None` when closed, `Some` with `path: None`
    /// while the first `directories` reply is in flight.
    workspace_popup: RwSignal<Option<WorkspaceDialogState>>,
    /// Open `tool_approval_request` for the active chat, shown as the
    /// approval card above the composer. Cleared on `tool_approval_resolved`
    /// and wherever the turn itself ends (see [`clear_turn_prompts`]).
    pending_approval: RwSignal<Option<state::PendingApproval>>,
    /// What the active chat has pre-approved, as the gateway last reported it
    /// (`tool_grants_updated`). Shown as a banner with a revoke button. Reset
    /// when the chat changes; the gateway re-sends it on `attach`.
    tool_grants: RwSignal<state::ToolGrants>,
    /// Open `question_request` for the active chat, shown as the question
    /// card above the composer. Cleared on `question_resolved` and wherever
    /// the turn itself ends (see [`clear_turn_prompts`]).
    pending_question: RwSignal<Option<state::PendingQuestion>>,
    /// Messages typed while a turn was running, sent one at a time (oldest
    /// first) as each turn ends. In memory only: lost on page reload.
    queued_messages: RwSignal<Vec<state::QueuedMessage>>,
    /// While `true` the queue is held back instead of draining — set when a
    /// turn ends by Stop/error (the user may no longer want the follow-ups) or
    /// the connection re-attached (the chat's real state is unknown).
    queue_paused: RwSignal<bool>,
}

/// Drop every queued message and un-pause. Called wherever the chat the
/// queue was typed for goes away (new chat, session switch, logout).
fn clear_message_queue(ctx: &WsContext) {
    ctx.queued_messages.set(Vec::new());
    ctx.queue_paused.set(false);
}

/// Hold queued messages back after an abnormal turn end. A no-op on an empty
/// queue, so a stale pause can't swallow the next message queued later.
fn pause_message_queue(ctx: &WsContext) {
    if !ctx.queued_messages.get_untracked().is_empty() {
        ctx.queue_paused.set(true);
    }
}

/// Drop the approval/question cards. Called alongside every `active_turn_id`
/// reset: once the turn is over, nothing is waiting on an answer anymore.
fn clear_turn_prompts(ctx: &WsContext) {
    ctx.pending_approval.set(None);
    ctx.pending_question.set(None);
    // A turn-wide approval ends with its turn.
    ctx.tool_grants.update(|grants| grants.turn = false);
}

/// Clone the current `entries`/`turn_index` out of their signals, apply a
/// `state.rs` reducer to the plain data, and write the mutated `Vec` back —
/// the bridge the plan calls for between this app's signals and `state.rs`'s
/// signal-free functions.
/// Apply a `state.rs` reducer to `entries` and write the result back into
/// the signal — and, since this is the one bridge every streaming/tool-hint/
/// finalization update goes through, also re-persist to `SessionStorage`.
/// Without this, a delta/stream_end/tool_hint update was visible in the live
/// UI but never survived a refresh: only `push_entry` used to call
/// `persist_entries`, so the stored snapshot stayed frozen at whatever an
/// assistant entry looked like the instant its empty placeholder was
/// created (streaming, no content) — exactly what a refresh would then
/// restore, regardless of how the turn actually finished.
fn update_entries(
    ctx: &WsContext,
    mutator: impl FnOnce(&mut Vec<ChatEntry>, &HashMap<String, u64>),
) {
    let index = ctx.turn_index.get_untracked();
    let mut entries = ctx.entries.get_untracked();
    mutator(&mut entries, &index);
    persist_entries(&entries);
    ctx.entries.set(entries);
}

/// Insert the user bubble and a streaming assistant placeholder for
/// `turn_id`, and make it the chat's in-flight turn — a no-op if `turn_id`
/// is already in `turn_index` (see [`state::begin_turn`]'s doc comment).
///
/// This is the exact sequence a turn *this* tab sends needs (`do_send`) —
/// extracted so [`ServerEvent::User`] (a turn some *other* connection sent
/// for the same chat) can adopt it identically, deduping a same-turn echo
/// of its own optimistic insert rather than double-inserting the bubble.
/// Once this returns, the existing `Delta`/`StreamEnd`/`Reasoning*`/
/// final-`Message` handling in [`dispatch_server_event`] — which all key
/// off [`WsContext::active_turn_id`] — fills the placeholder in without any
/// further turn-specific routing.
fn start_local_turn(
    ctx: &WsContext,
    turn_id: String,
    text: String,
    attachments: Vec<ImageAttachment>,
    user_id: Option<String>,
) {
    let mut entries = ctx.entries.get_untracked();
    let mut turn_index = ctx.turn_index.get_untracked();
    let mut next_id = ctx.next_id.get_untracked();
    let started = state::begin_turn(
        &mut entries,
        &mut turn_index,
        &mut next_id,
        &turn_id,
        text,
        attachments,
        user_id,
    );
    if !started {
        return;
    }
    let timestamp = now_rfc3339();
    for entry in entries.iter_mut().rev().take(2) {
        if entry.timestamp.is_none() {
            entry.timestamp = Some(timestamp.clone());
        }
    }
    let entries = trim_to_max_turns(entries, MAX_STORED_TURNS);
    persist_entries(&entries);
    ctx.entries.set(entries);
    ctx.turn_index.set(turn_index);
    ctx.next_id.set(next_id);
    ctx.active_turn_id.set(Some(turn_id));
    ctx.chat_error.set(None);
    ctx.split_stream_on_next_delta.set(false);
}

/// Re-adopt the turn a re-attached gateway says is still running, so its
/// remaining frames render and the composer shows Stop again. See
/// [`state::resume_turn`] for why `attached` leaves nothing to receive them.
fn adopt_running_turn(ctx: &WsContext, turn_id: &str) {
    let mut entries = ctx.entries.get_untracked();
    let mut turn_index = ctx.turn_index.get_untracked();
    let mut next_id = ctx.next_id.get_untracked();
    if !state::resume_turn(&mut entries, &mut turn_index, &mut next_id, turn_id) {
        return;
    }
    persist_entries(&entries);
    ctx.entries.set(entries);
    ctx.turn_index.set(turn_index);
    ctx.next_id.set(next_id);
    ctx.active_turn_id.set(Some(turn_id.to_string()));
    ctx.split_stream_on_next_delta.set(false);
}

fn append_finished_assistant_entry(
    ctx: &WsContext,
    text: String,
    attachments: Vec<ImageAttachment>,
) {
    let id = ctx.next_id.get_untracked();
    ctx.next_id.set(id + 1);
    ctx.entries.update(|list| {
        list.push(ChatEntry {
            id,
            role: Role::Assistant,
            content: text,
            attachments,
            streaming: false,
            tool_events: None,
            reasoning: None,
            user_id: None,
            timestamp: Some(now_rfc3339()),
        });
    });
    persist_entries(&ctx.entries.get_untracked());
}

/// Handle a `message` event of the agent's work on a finished sub-agent's
/// result. It has no turn of its own on this client, and the user may have a
/// turn pending that it must neither answer nor decorate: a final message becomes
/// its own finished entry, and a tool call or note becomes the banner's hint.
fn handle_background_message(
    ctx: &WsContext,
    text: String,
    kind: Option<String>,
    media: Vec<String>,
) {
    match kind {
        None => {
            let attachments = media_attachments(ctx, media);
            append_finished_assistant_entry(ctx, text, attachments);
            ctx.background_hint.set(None);
            request_chat_list(ctx);
        }
        Some(kind) => {
            if let Some(hint) = state::background_hint_from(&kind, &text) {
                ctx.background_hint.set(Some(hint));
            }
        }
    }
}

/// Handle a `message` event, branching on whether `kind` is present (a live
/// progress/tool-hint update) or absent (the turn's final, non-streaming
/// answer). `media` is ignored on progress/tool-hint frames.
fn handle_message_event(
    ctx: &WsContext,
    text: String,
    reply_to: Option<String>,
    kind: Option<String>,
    tool_events: Option<Vec<chat_ui::models::ToolEvent>>,
    media: Vec<String>,
) {
    match kind {
        None => {
            // A plain, non-streaming final reply behaves exactly like a
            // `stream_end` carrying the authoritative full text, so
            // `apply_stream_end` is reused verbatim instead of duplicating
            // "overwrite content, clear streaming" here.
            let attachments = media_attachments(ctx, media);
            let turn_id = reply_to.or_else(|| ctx.active_turn_id.get_untracked());
            match turn_id {
                Some(turn_id) => {
                    update_entries(ctx, |entries, index| {
                        state::apply_stream_end(entries, index, &turn_id, Some(&text));
                        state::apply_assistant_attachments(
                            entries,
                            index,
                            &turn_id,
                            attachments.clone(),
                        );
                    });
                    ctx.active_turn_id.set(None);
                    clear_turn_prompts(ctx);
                    ctx.split_stream_on_next_delta.set(false);
                    request_chat_list(ctx);
                    schedule_delayed_chat_list_refresh(*ctx);
                }
                None => {
                    // No turn to attach to (a server-initiated message
                    // outside any client-sent turn) — surface it as a new,
                    // already-finished assistant entry rather than
                    // dropping it.
                    append_finished_assistant_entry(ctx, text, attachments);
                }
            }
        }
        Some(kind) => {
            let turn_id = reply_to.or_else(|| ctx.active_turn_id.get_untracked());
            let Some(turn_id) = turn_id else {
                log::info!("{kind} message with no known turn to attach to: {text}");
                return;
            };
            // The backend's `on_tool_calls` hook only ever sends
            // free-text hints — a tool-call line (e.g. `web_search("...")`,
            // `kind: "tool_hint"`) and, whenever no `on_stream` callback is
            // wired up, a narration line (the model's in-between "thinking
            // out loud" text, `kind: "progress"`) — with `tool_events`
            // always left `None`. No code path in the backend populates the
            // structured shape this crate was originally built to render
            // (see `state::synthesize_tool_hint_event`'s doc comment for the
            // full explanation). Fall back to wrapping the text as a single
            // synthetic chip for both known kinds instead of dropping them;
            // any other/future kind with no structured events is still just
            // logged.
            let events = match tool_events {
                Some(events) if !events.is_empty() => events,
                _ if kind == "tool_hint" && !text.is_empty() => {
                    vec![state::synthesize_tool_hint_event(&text)]
                }
                _ if kind == "progress" && !text.is_empty() => {
                    vec![state::synthesize_progress_note_event(&text)]
                }
                _ => {
                    log::info!("{kind} message for turn {turn_id} with no tool_events: {text}");
                    return;
                }
            };
            update_entries(ctx, |entries, index| {
                state::apply_tool_hint(entries, index, &turn_id, events);
            });
        }
    }
}

/// Handle a `stream_end` event.
///
/// `merge_next` means more deltas will arrive on the *same* stream segment
/// (keep the current bubble streaming). `resuming` means tool calls follow
/// and a later LLM round will continue this turn — that round is stored as
/// its own assistant message in the session file, so live UI opens a new
/// bubble on the next token rather than concatenating ("onGood").
///
/// When `text` is present it replaces the live bubble (the gateway's
/// assembled buffer), so a doubled append from a stale second socket still
/// snaps back at the end of the stream. Tokens themselves still arrived as
/// incremental `delta` frames.
fn handle_stream_end(
    ctx: &WsContext,
    text: Option<String>,
    resuming: Option<bool>,
    merge_next: Option<bool>,
) {
    let Some(turn_id) = ctx.active_turn_id.get_untracked() else {
        return;
    };
    let merge_next = merge_next.unwrap_or(false);
    update_entries(ctx, |entries, index| {
        state::apply_stream_end(entries, index, &turn_id, text.as_deref());
        if merge_next {
            state::reopen_streaming(entries, index, &turn_id);
        }
    });
    if state::stream_end_continues_turn(resuming, Some(merge_next)) {
        if merge_next {
            ctx.split_stream_on_next_delta.set(false);
        } else {
            // `resuming`: tool calls follow and the next LLM round continues
            // this turn — open a new bubble when its first delta lands.
            ctx.split_stream_on_next_delta.set(true);
        }
    } else {
        ctx.split_stream_on_next_delta.set(false);
        ctx.active_turn_id.set(None);
        clear_turn_prompts(ctx);
        request_chat_list(ctx);
        schedule_delayed_chat_list_refresh(*ctx);
    }
}

/// If a `resuming` stream_end asked us to start a new bubble, retarget the
/// turn onto a fresh streaming assistant entry before the next tokens land.
fn maybe_begin_next_stream_segment(ctx: &WsContext, turn_id: &str) {
    if !ctx.split_stream_on_next_delta.get_untracked() {
        return;
    }
    ctx.split_stream_on_next_delta.set(false);
    let new_id = ctx.next_id.get_untracked();
    ctx.next_id.set(new_id + 1);
    let mut entries = ctx.entries.get_untracked();
    ctx.turn_index.update(|map| {
        state::begin_next_stream_segment(&mut entries, map, turn_id, new_id);
    });
    if let Some(entry) = entries.last_mut() {
        if entry.timestamp.is_none() {
            entry.timestamp = Some(now_rfc3339());
        }
    }
    persist_entries(&entries);
    ctx.entries.set(entries);
}

/// Handle a `turn_aborted` event: close out the cancelled turn, since nothing
/// else is coming for it — no `stream_end`, no final `message` — and the
/// bubble would otherwise stream forever.
///
/// Keyed off the locally tracked turn rather than the event's own `turn_id`:
/// this client only ever renders a turn it sent itself (see
/// [`WsContext::active_turn_id`]), and that handle is already cleared the
/// moment a turn ends normally. So an abort that lost the race against
/// completion finds nothing to close, instead of stamping a finished answer as
/// stopped. When the event does name a turn, it must be that same one.
fn handle_turn_aborted(ctx: &WsContext, turn_id: Option<String>) {
    ctx.stopping_turn_id.set(None);
    let Some(active_turn_id) = ctx.active_turn_id.get_untracked() else {
        return;
    };
    if turn_id.is_some_and(|named| named != active_turn_id) {
        return;
    }
    update_entries(ctx, |entries, index| {
        state::apply_turn_aborted(entries, index, &active_turn_id);
    });
    pause_message_queue(ctx);
    ctx.active_turn_id.set(None);
    clear_turn_prompts(ctx);
    ctx.split_stream_on_next_delta.set(false);
    // The aborted turn still persisted its user message, so the chat's
    // sidebar ordering (and possibly its generated title) has moved on.
    request_chat_list(ctx);
}

/// Route one parsed [`ServerEvent`] to the appropriate `state.rs` reducer
/// (or, for events with no reducer, a log line) per the dispatch table in
/// the task's plan.
fn dispatch_server_event(ctx: &WsContext, event: ServerEvent) {
    if should_drop_event(ctx, &event) {
        return;
    }
    match event {
        ServerEvent::Ready {
            chat_id,
            client_id,
            streaming,
            role,
            warnings,
        } => {
            log::info!(
                "gateway ready: chat_id={chat_id} client_id={client_id} streaming={streaming} role={role:?}"
            );
            ctx.connection_status.set(ConnectionStatus::Connected);
            ctx.user_role.set(role);
            ctx.startup_warnings.set(warnings);
            settings_after_reconnect(ctx);
            ctx.token_streaming.set(streaming);
            // A fresh connection starts on the chat, never on a list page.
            close_main_view(ctx);
            // The chat list is connection-scoped, not chat-scoped — ask for
            // it on every `ready`, not only after `attached`. A refresh
            // always has a stored `chat_id`, so the previous "list only on
            // the no-resume path" left the sidebar empty whenever attach
            // was slow, rejected, or its follow-up send never ran.
            request_chat_list(ctx);
            // Skills are process-wide, not per-chat — fetch once per
            // connection (including reconnect) rather than on every attach.
            request_skills_list(ctx);
            // The gateway mints a fresh chat_id per connection and
            // subscribes the connection to *that* id. So whenever we mean to
            // continue an existing chat (refresh, reconnect, or a session
            // picked while the socket was down), saying nothing would leave
            // this connection fanned out on a chat nobody is looking at
            // until the next `message` envelope happens to re-attach it.
            let resume = ctx
                .pending_attach
                .get_untracked()
                .or_else(|| ctx.chat_id.get_untracked());
            match resume {
                Some(target) => {
                    ctx.pending_attach.set(None);
                    send_client_envelope(
                        *ctx,
                        protocol::ClientEnvelope::attach(target),
                        "Failed to encode the attach request.",
                    );
                }
                None => {
                    adopt_chat_id(ctx, chat_id);
                    // No `attach` happens on a brand-new agent, so fetch the
                    // catalogue here or the model picker would stay hidden.
                    request_model_presets(ctx);
                }
            }
        }
        ServerEvent::MessageAccepted { chat_id, turn_id } => {
            log::info!("message accepted: chat_id={chat_id} turn_id={turn_id}");
        }
        ServerEvent::User {
            turn_id,
            text,
            media,
            user_id,
            ..
        } => {
            // A no-op when `turn_id` is already in `turn_index` — the echo
            // of a turn this tab itself just sent (see `start_local_turn`'s
            // doc comment), whose optimistic insert already happened.
            let attachments = media_attachments(ctx, media);
            start_local_turn(ctx, turn_id, text, attachments, user_id);
        }
        ServerEvent::GoalStatus {
            chat_id,
            status,
            started_at,
            turn_id,
            background_agents,
            working_on_results,
        } => {
            log::info!(
                "goal status: chat_id={chat_id} status={status} started_at={started_at:?} turn_id={turn_id:?} background_agents={background_agents:?} working_on_results={working_on_results:?}"
            );
            // A re-attach clears the in-flight turn; the gateway replays
            // `running` + `turn_id` so a still-running turn can be followed.
            let active_turn = ctx.active_turn_id.get_untracked();
            if let Some(running_turn) =
                state::running_turn_to_adopt(&status, turn_id.as_deref(), active_turn.as_deref())
            {
                adopt_running_turn(ctx, running_turn);
            }
            ctx.background_agents.update(|running| {
                *running = state::background_agents_after(*running, background_agents);
            });
            ctx.working_on_results.update(|working| {
                *working = state::working_on_results_after(*working, working_on_results);
            });
            if state::background_banner(
                ctx.background_agents.get_untracked(),
                ctx.working_on_results.get_untracked(),
            )
            .is_none()
            {
                // Nothing is going on any more: a leftover hint would be stale.
                ctx.background_hint.set(None);
            }
        }
        ServerEvent::Message {
            text,
            reply_to,
            kind,
            tool_events,
            media,
            background,
            ..
        } => {
            if background {
                handle_background_message(ctx, text, kind, media);
            } else {
                handle_message_event(ctx, text, reply_to, kind, tool_events, media);
            }
        }
        ServerEvent::Delta { text, .. } => {
            if let Some(turn_id) = active_turn_rendering_stream_text(ctx) {
                maybe_begin_next_stream_segment(ctx, &turn_id);
                update_entries(ctx, |entries, index| {
                    state::apply_delta(entries, index, &turn_id, &text);
                });
            }
        }
        ServerEvent::StreamEnd {
            text,
            resuming,
            merge_next,
            ..
        } => {
            handle_stream_end(ctx, text, resuming, merge_next);
        }
        ServerEvent::ReasoningDelta { text, .. } => {
            if let Some(turn_id) = active_turn_rendering_stream_text(ctx) {
                maybe_begin_next_stream_segment(ctx, &turn_id);
                update_entries(ctx, |entries, index| {
                    state::apply_reasoning_delta(entries, index, &turn_id, &text);
                });
            }
        }
        ServerEvent::ReasoningEnd { .. } => {
            if let Some(turn_id) = ctx.active_turn_id.get_untracked() {
                update_entries(ctx, |entries, index| {
                    state::apply_reasoning_end(entries, index, &turn_id);
                });
            }
        }
        ServerEvent::Error {
            turn_id, detail, ..
        } => {
            // The gateway refuses the list pages to anonymous or expired sessions.
            if detail == "access_denied" && !ctx.main_view.get_untracked().is_chat() {
                close_main_view(ctx);
                return;
            }
            if turn_id.is_none() && ctx.workspace_popup.get_untracked().is_some() {
                ctx.workspace_popup.update(|current| {
                    if let Some(state) = current {
                        state.error = Some(detail.clone());
                    }
                });
                return;
            }
            // A Stop click that lost the race against turn completion. Not
            // worth a banner — the turn the user wanted stopped is already
            // over — and it must not fall through to the generic handling
            // below, which would close out and forget whichever turn the
            // gateway says *is* running.
            if detail == "turn_not_active" {
                log::info!("abort ignored: {detail}");
                // The abort was refused, so whatever is still streaming is
                // real and must show again.
                ctx.stopping_turn_id.set(None);
                return;
            }
            // The question timed out, was cancelled or was answered elsewhere. Drop
            // the card and explain, but leave the turn alone: the agent carried on
            // without the answer, and the generic handling below would close out
            // the turn that is still running.
            if let Some(message) = state::question_gone_message(&detail) {
                log::info!("question answer rejected: {detail}");
                ctx.pending_question.set(None);
                ctx.chat_error.set(Some(message.to_string()));
                return;
            }
            // The approval was already answered elsewhere or its turn ended;
            // the turn itself (if any) is unaffected, so just drop the card.
            if matches!(detail.as_str(), "approval_not_found" | "missing_request_id") {
                log::info!("tool approval rejected: {detail}");
                clear_turn_prompts(ctx);
                return;
            }
            if matches!(
                detail.as_str(),
                "session_not_found"
                    | "missing title"
                    | "rename_failed"
                    | "pin_failed"
                    | "delete_failed"
            ) {
                request_chat_list(ctx);
            }
            if detail == "summary_not_found" {
                ctx.summary_popup.set(None);
                request_chat_list(ctx);
                return;
            }
            ctx.chat_error.set(Some(detail));
            let turn_id = turn_id.or_else(|| ctx.active_turn_id.get_untracked());
            if let Some(turn_id) = turn_id {
                // No replacement text; just stop showing the entry as
                // still streaming.
                update_entries(ctx, |entries, index| {
                    state::apply_stream_end(entries, index, &turn_id, None);
                });
            }
            pause_message_queue(ctx);
            ctx.active_turn_id.set(None);
            clear_turn_prompts(ctx);
            ctx.split_stream_on_next_delta.set(false);
        }
        ServerEvent::Attached {
            chat_id,
            history,
            model_presets,
            model_preset,
            mode,
            token_usage,
        } => {
            log::info!(
                "attached to chat_id={chat_id} history_len={}",
                history.len()
            );
            adopt_chat_id(ctx, chat_id);
            ctx.chat_error.set(None);
            // The gateway re-sends a non-zero count right after `attached`.
            ctx.background_agents.set(0);
            ctx.working_on_results.set(false);
            ctx.tool_grants.set(state::ToolGrants::default());
            ctx.background_hint.set(None);
            ctx.turn_index.set(HashMap::new());
            pause_message_queue(ctx);
            ctx.active_turn_id.set(None);
            // A still-open request is re-sent right after `attached`.
            clear_turn_prompts(ctx);
            ctx.split_stream_on_next_delta.set(false);
            // Older gateway with no catalog yet: leave whatever was last
            // known rather than flashing the picker away. The selection
            // itself is still always set below — a chat switch must not
            // keep showing the *previous* session's preset.
            if !model_presets.is_empty() {
                ctx.model_presets.set(model_presets);
            }
            ctx.model_preset
                .set(model_preset.unwrap_or_else(|| "default".to_string()));
            ctx.agent_mode
                .set(mode.unwrap_or_else(|| "standard".to_string()));
            // Unlike the preset catalog, always replace — a chat switch or
            // "New chat" must not keep showing the *previous* session's
            // usage chip when this one has none yet.
            ctx.session_usage.set(token_usage);
            // An empty snapshot means the gateway has nothing *persisted*
            // for this chat (brand new, or a first turn still in flight) —
            // not that the transcript is empty. Adopting it verbatim would
            // erase a just-sent message when `ready` re-attaches after a
            // reconnect. A genuine session switch still lands on a blank
            // transcript because `on_select_session` clears entries itself.
            if !history.is_empty() {
                let history = state::authorize_media_attachments(
                    history,
                    &bot_base::page_prefix(),
                    ctx.token.get_untracked().as_deref(),
                );
                ctx.next_id.set(next_entry_id(&history));
                persist_entries(&history);
                ctx.entries.set(history);
            }
            request_chat_list(ctx);
        }
        ServerEvent::SessionUpdated(value) => {
            log::info!("session updated: {value}");
            if let Some(usage) = protocol::session_updated_token_usage(&value) {
                ctx.session_usage.set(Some(usage));
            }
        }
        ServerEvent::GoalState(value) => {
            log::info!("goal state (shape not finalized server-side): {value}")
        }
        ServerEvent::FileEdit { chat_id, edits } => {
            log::info!("file_edit for chat_id={chat_id}: {edits:?}");
        }
        ServerEvent::ChatsList { chats } => {
            let items: Vec<SessionListItem> = chats
                .into_iter()
                .map(|chat| SessionListItem {
                    id: chat.chat_id,
                    title: chat.title,
                    created_at: chat.created_at,
                    updated_at: chat.updated_at,
                    has_summary: chat.has_summary,
                    pinned: chat.pinned,
                })
                .collect();
            ctx.sessions.set(items);
        }
        ServerEvent::SkillsList { skills } => {
            ctx.skills.set(skills);
        }
        ServerEvent::ToolsList { tools, .. } => {
            ctx.tools.set(tools);
        }
        ServerEvent::McpPresets {
            presets,
            custom,
            can_modify,
        } => {
            // A reply that lands after the list was closed must not leave data behind.
            if ctx.main_view.get_untracked() == MainView::Mcps {
                ctx.mcp_presets.set(presets);
                ctx.mcp_custom.set(custom);
                ctx.mcp_can_modify.set(can_modify);
                ctx.mcp_loaded.set(true);
            }
        }
        ServerEvent::Subagents {
            acp_enabled,
            agents,
            tasks,
        } => {
            // A reply that lands after the page was closed must not leave data behind.
            if ctx.main_view.get_untracked() == MainView::Subagents {
                ctx.subagents_acp_enabled.set(acp_enabled);
                ctx.subagent_agents.set(agents);
                ctx.spawn_tasks.set(tasks);
                ctx.subagents_loaded.set(true);
            }
        }
        ServerEvent::McpPresetSet {
            preset,
            restart_required,
        } => {
            ctx.mcp_busy.set(None);
            ctx.mcp_row_error.set(None);
            if restart_required {
                ctx.mcp_changed
                    .update(|changed| state::note_mcp_restart_needed(changed, &preset.name));
            }
            ctx.mcp_presets
                .update(|presets| state::replace_mcp_preset(presets, preset));
        }
        ServerEvent::McpPresetError {
            name,
            detail,
            message,
            ..
        } => {
            ctx.mcp_busy.set(None);
            // The gateway no longer allows changes on this connection: go read-only.
            if matches!(detail.as_str(), "access_denied" | "child_agent_config") {
                ctx.mcp_can_modify.set(false);
            }
            ctx.mcp_row_error.set(Some((name, message)));
        }
        ServerEvent::ToolSettings { tools, can_modify } => {
            // A reply that lands after the dialog closed must not leave data behind.
            if ctx.settings_open.get_untracked() {
                // A fresh list: its forms start again from what is stored.
                ctx.settings_panel.forget_page_drafts(SettingsPage::Tools);
                ctx.settings_panel.tools.set(tools);
                ctx.settings_panel.can_modify.set(can_modify);
                ctx.settings_panel.tools_loaded.set(true);
            }
        }
        ServerEvent::ToolConfigSet {
            tool,
            summary,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            // Saved: the form shows the stored values again (drafts survive a refusal).
            ctx.settings_panel
                .forget_row_drafts(SettingsPage::Tools, &tool);
            if let Some(summary) = summary {
                ctx.settings_panel
                    .tools
                    .update(|tools| apply_tool_config(tools, &tool, summary));
            }
        }
        ServerEvent::ToolConfigError {
            tool,
            detail,
            message,
        } => {
            let panel = ctx.settings_panel;
            panel.busy.set(None);
            // The gateway no longer allows changes on this connection: go read-only.
            if matches!(detail.as_str(), "access_denied" | "child_agent_config") {
                panel.can_modify.set(false);
            }
            panel.error.set(Some((tool, message)));
        }
        ServerEvent::McpServers {
            servers,
            can_modify,
            new_server_form,
        } => {
            if ctx.settings_open.get_untracked() {
                // A fresh list: its forms start again from what is stored.
                ctx.settings_panel
                    .forget_page_drafts(SettingsPage::McpServers);
                ctx.settings_panel.mcp_servers.set(servers);
                ctx.settings_panel.new_server_form.set(new_server_form);
                ctx.settings_panel.can_modify.set(can_modify);
                ctx.settings_panel.mcp_servers_loaded.set(true);
            }
        }
        ServerEvent::ToolSettingSet {
            name,
            enabled,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            ctx.settings_panel
                .tools
                .update(|tools| apply_enabled(tools, &name, enabled));
        }
        ServerEvent::McpServerSet {
            name,
            enabled,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            ctx.settings_panel
                .mcp_servers
                .update(|servers| apply_enabled(servers, &name, enabled));
        }
        ServerEvent::McpServerExposureSet {
            name,
            deferred,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            ctx.settings_panel
                .mcp_servers
                .update(|servers| apply_on_demand(servers, &name, deferred));
        }
        ServerEvent::McpServerAdded {
            name,
            server,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            let panel = ctx.settings_panel;
            panel.close_add_panel();
            panel
                .added_notice
                .set(Some(add_server_success_message(&name)));
            if let Some(server) = server {
                panel
                    .mcp_servers
                    .update(|servers| insert_mcp_server(servers, server));
            }
        }
        ServerEvent::McpServerConfigSet {
            name,
            server,
            restart_required,
        } => {
            finish_setting_change(ctx, restart_required);
            // Saved: the form shows the stored values again (drafts survive a refusal).
            ctx.settings_panel
                .forget_row_drafts(SettingsPage::McpServers, &name);
            if let Some(server) = server {
                ctx.settings_panel
                    .mcp_servers
                    .update(|servers| apply_mcp_server(servers, server));
            }
        }
        ServerEvent::ModelPresets {
            presets,
            active: _,
            can_modify,
            new_preset_form,
            providers_without_key,
            changed,
        } => {
            // The chat input's preset picker follows the catalog, dialog open or not.
            ctx.model_presets.set(model_preset_picker_names(&presets));
            // A reply that lands after the dialog closed must not leave data behind.
            if !ctx.settings_open.get_untracked() {
                return;
            }
            let panel = ctx.settings_panel;
            panel.busy.set(None);
            match &changed {
                Some(change) => {
                    // Requests clear the error first: one present now came with this
                    // change (saved, but not applied live) and must not be contradicted.
                    if panel.error.get_untracked().is_none() {
                        panel
                            .model_notice
                            .set(Some(model_preset_notice(change, &presets)));
                    }
                    match change.action.as_str() {
                        "added" => panel.close_add_panel(),
                        "updated" => {
                            // Saved: the form shows the stored values again.
                            panel.forget_row_drafts(SettingsPage::Models, &change.name);
                            panel.editing_preset.set(None);
                        }
                        _ => {}
                    }
                }
                // A fresh list: its forms start again from what is stored.
                None => panel.forget_page_drafts(SettingsPage::Models),
            }
            panel.model_presets.set(presets);
            panel.new_preset_form.set(new_preset_form);
            panel.providers_without_key.set(providers_without_key);
            panel.can_modify.set(can_modify);
            panel.model_presets_loaded.set(true);
        }
        ServerEvent::Providers {
            providers,
            dedicated_choices,
            backend_choices,
            can_modify,
            new_provider_form,
            changed,
        } => {
            // A reply that lands after the dialog closed must not leave data behind.
            if !ctx.settings_open.get_untracked() {
                return;
            }
            let panel = ctx.settings_panel;
            panel.busy.set(None);
            match &changed {
                Some(change) => {
                    // Requests clear the error first: one present now came with this
                    // change (saved, but not applied live) and must not be contradicted.
                    if panel.error.get_untracked().is_none() {
                        panel
                            .provider_notice
                            .set(Some(provider_notice(change, &providers)));
                    }
                    match change.action.as_str() {
                        "added" => panel.close_add_panel(),
                        "updated" | "key_forgotten" => {
                            // Saved: the form shows the stored values again.
                            panel.forget_row_drafts(SettingsPage::Providers, &change.name);
                            if change.action == "updated" {
                                panel.editing_provider.set(None);
                            }
                        }
                        _ => {}
                    }
                    // The Models page's missing-key flags and provider choices follow
                    // the providers.
                    request_model_presets(ctx);
                }
                // A fresh list: its forms start again from what is stored.
                None => panel.forget_page_drafts(SettingsPage::Providers),
            }
            panel.providers.set(providers);
            panel.provider_overview_extras.set(ProviderExtras {
                dedicated_choices,
                backend_choices,
                new_form: new_provider_form,
            });
            panel.can_modify.set(can_modify);
            panel.providers_loaded.set(true);
        }
        ServerEvent::Channels {
            channels,
            can_modify,
            changed,
            restart_required,
        } => {
            // A reply that lands after the dialog closed must not leave data behind.
            if !ctx.settings_open.get_untracked() {
                return;
            }
            let panel = ctx.settings_panel;
            if changed.is_some() {
                // Saved: the forms close and show the stored values again.
                finish_setting_change(ctx, restart_required);
                panel.close_add_panel();
                panel.close_channel_panels();
            } else {
                panel.busy.set(None);
            }
            // A fresh list: its forms start again from what is stored.
            panel.forget_page_drafts(SettingsPage::Channels);
            panel.can_modify.set(can_modify);
            panel.channels.set(channels);
            panel.channels_loaded.set(true);
        }
        ServerEvent::MemorySettings {
            sections,
            can_modify,
            changed,
            restart_required,
        } => {
            // A reply that lands after the dialog closed must not leave data behind.
            if !ctx.settings_open.get_untracked() {
                return;
            }
            let panel = ctx.settings_panel;
            if changed.is_some() {
                finish_setting_change(ctx, restart_required);
            } else {
                panel.busy.set(None);
            }
            panel.can_modify.set(can_modify);
            panel.memory_settings.set(sections);
            panel.memory_settings_loaded.set(true);
        }
        ServerEvent::SettingError {
            kind,
            name,
            detail,
            message,
        } => {
            let panel = ctx.settings_panel;
            panel.busy.set(None);
            // The gateway no longer allows changes on this connection: go read-only.
            if matches!(detail.as_str(), "access_denied" | "child_agent_config") {
                panel.can_modify.set(false);
            }
            // Saved, but the running agent could not switch: a page-wide message, since
            // the fresh list that follows closes panels and forms.
            if detail == SAVED_RELOAD_FAILED_DETAIL {
                panel.error.set(Some((String::new(), message)));
                return;
            }
            // A refused add is reported in the panel, which stays open.
            if matches!(
                kind.as_str(),
                "mcp_server_add" | "model_preset_add" | "provider_add" | "channel_add"
            ) {
                panel.add_error.set(Some(message));
                return;
            }
            // A list that failed to load must not leave its page on "Loading...".
            if name.is_empty() {
                if kind == "tool" {
                    panel.tools_loaded.set(true);
                } else if kind.starts_with(MODEL_PRESET_SETTING_KIND_PREFIX) {
                    panel.model_presets_loaded.set(true);
                } else if kind.starts_with(PROVIDER_SETTING_KIND_PREFIX) {
                    panel.providers_loaded.set(true);
                } else if kind.starts_with(CHANNEL_SETTING_KIND_PREFIX) {
                    panel.channels_loaded.set(true);
                } else if kind == MEMORY_SETTINGS_KIND {
                    panel.memory_settings_loaded.set(true);
                } else {
                    panel.mcp_servers_loaded.set(true);
                }
            }
            panel.error.set(Some((name, message)));
        }
        ServerEvent::ConfigFile { path, content } => {
            ctx.config_file
                .update(|view| *view = view.after_file_arrived(path, content));
        }
        ServerEvent::ConfigFileSaved { .. } => {
            ctx.config_saving.set(false);
            close_settings(ctx);
            ctx.config_saved_notice.set(true);
        }
        ServerEvent::ConfigFileError { message, .. } => {
            ctx.config_saving.set(false);
            ctx.config_file.update(|view| *view = view.after_failure());
            ctx.config_error.set(Some(message));
        }
        ServerEvent::Restarting => {
            ctx.settings_panel.restarting.set(true);
        }
        ServerEvent::RestartError { message } => {
            ctx.settings_panel.restarting.set(false);
            ctx.config_error.set(Some(message.clone()));
            ctx.settings_panel.error.set(Some((String::new(), message)));
        }
        ServerEvent::ChatRenamed { chat_id, title } => {
            apply_session_title(ctx, &chat_id, &title);
        }
        ServerEvent::ChatPinned { chat_id, pinned } => {
            ctx.sessions
                .update(|sessions| _ = state::set_session_pinned(sessions, &chat_id, pinned));
        }
        ServerEvent::ChatDeleted { chat_id } => {
            handle_chat_deleted(ctx, chat_id);
        }
        ServerEvent::SessionCleared { chat_id } => {
            handle_session_cleared(ctx, chat_id);
        }
        ServerEvent::SessionSummary {
            chat_id,
            text,
            last_active,
        } => {
            handle_session_summary(ctx, chat_id, text, last_active);
        }
        ServerEvent::TurnAborted { chat_id, turn_id } => {
            log::info!("turn aborted: chat_id={chat_id} turn_id={turn_id:?}");
            handle_turn_aborted(ctx, turn_id);
        }
        ServerEvent::ModelPresetSet { model_preset, .. } => {
            ctx.model_preset.set(model_preset);
        }
        ServerEvent::ModeSet { mode, .. } => {
            ctx.agent_mode.set(mode);
        }
        ServerEvent::Directories {
            chat_id,
            path,
            parent,
            entries,
        } => {
            handle_directories(ctx, chat_id, path, parent, entries);
        }
        ServerEvent::WorkspaceScopeSet { .. } => {
            ctx.workspace_popup.set(None);
        }
        ServerEvent::ToolApprovalRequest {
            request_id,
            tool_calls,
            ..
        } => {
            ctx.pending_approval
                .set(Some(state::PendingApproval::new(request_id, tool_calls)));
        }
        ServerEvent::ToolApprovalResolved { request_id, .. } => {
            if ctx
                .pending_approval
                .get_untracked()
                .is_some_and(|pending| pending.request_id == request_id)
            {
                ctx.pending_approval.set(None);
            }
        }
        ServerEvent::ToolGrantsUpdated {
            session_all,
            tools,
            turn,
            ..
        } => {
            ctx.tool_grants.set(state::ToolGrants {
                session_all,
                tools,
                turn,
            });
        }
        ServerEvent::QuestionRequest {
            request_id,
            question,
            options,
            ..
        } => {
            ctx.pending_question.set(Some(state::PendingQuestion::new(
                request_id, question, options,
            )));
        }
        ServerEvent::QuestionResolved { request_id, .. } => {
            if ctx
                .pending_question
                .get_untracked()
                .is_some_and(|pending| pending.request_id == request_id)
            {
                ctx.pending_question.set(None);
            }
        }
        ServerEvent::ProviderModels {
            provider,
            models,
            detail,
            error,
        } => {
            // A reply that lands after the dialog closed must not leave data behind.
            if !ctx.settings_open.get_untracked() {
                return;
            }
            let state = ProviderModelsState::from_reply(models, detail, error);
            ctx.settings_panel.provider_models.update(|cache| {
                cache.insert(provider, state);
            });
        }
        ServerEvent::Unknown(value) => log::info!("unrecognized gateway event, ignoring: {value}"),
    }
}

/// Drop leftover frames from a previous chat after "New chat" clears
/// `chat_id` and before the `attached` ack lands — and, afterward, frames
/// still fanned out for the old subscription. `attached` / `ready` always
/// pass so the new id can be installed; unscoped errors (rejected `new_chat`)
/// pass so the user still sees the rejection.
fn should_drop_event(ctx: &WsContext, event: &ServerEvent) -> bool {
    match event {
        ServerEvent::Attached { .. } | ServerEvent::Ready { .. } | ServerEvent::Unknown(_) => false,
        _ => match event.chat_id() {
            None => false,
            Some(cid) => ctx.chat_id.get_untracked().as_deref() != Some(cid),
        },
    }
}

/// Open a new gateway WebSocket connection for `ctx.token`, wiring its
/// receive loop into [`dispatch_server_event`] and [`handle_connection_closed`].
/// No-ops if there is no token *and* this gateway doesn't allow guest
/// connections (`ctx.require_login` is `Some(true)` or still unknown) —
/// logged out, or the auth-config fetch hasn't resolved yet.
///
/// Any previous socket is closed first. Dropping only the send half is not
/// enough: the old receive loop keeps the connection subscribed, so both
/// sockets would fan in `delta`s onto the same `entries` signal.
fn open_connection(ctx: WsContext) {
    let token = ctx.token.get_untracked();
    let guest_allowed = ctx.require_login.get_untracked() == Some(false);
    if token.is_none() && !guest_allowed {
        return;
    }

    let attempt = ctx.reconnect_attempt.get_untracked();
    ctx.connection_status.set(if attempt == 0 {
        ConnectionStatus::Connecting
    } else {
        ConnectionStatus::Reconnecting
    });

    let generation = ctx.generation.get_untracked() + 1;
    ctx.generation.set(generation);
    close_current_sender(&ctx);

    let url = build_gateway_ws_url(
        &ctx.client_id.get_untracked(),
        token.as_deref(),
        ctx.ws_base_override.get_untracked().as_deref(),
    );

    match api::connect(&url) {
        Ok((sender, receiver)) => {
            ctx.ws_sender.set(Rc::new(RefCell::new(Some(sender))));
            ctx.reconnect_attempt.set(0);
            ctx.reconnect_exhausted.set(false);

            let event_ctx = ctx;
            let close_ctx = ctx;
            api::spawn_receive_loop(
                receiver,
                move |event| {
                    if event_ctx.generation.get_untracked() != generation {
                        return;
                    }
                    dispatch_server_event(&event_ctx, event);
                },
                move || handle_connection_closed(close_ctx, generation),
            );
        }
        Err(err) => {
            ctx.chat_error
                .set(Some(format!("Failed to connect to the gateway: {err}")));
            schedule_reconnect(ctx);
        }
    }
}

/// Fires once a receive loop's stream ends. See [`WsContext::generation`]'s
/// doc comment for why `generation_at_open` guards against a superseded
/// (intentionally replaced) connection's close triggering a redundant
/// reconnect.
fn handle_connection_closed(ctx: WsContext, generation_at_open: u64) {
    if ctx.generation.get_untracked() != generation_at_open {
        return;
    }
    ctx.ws_sender.get_untracked().borrow_mut().take();
    // Settings changes would be lost until the connection is back.
    ctx.settings_panel.offline.set(true);
    // Nothing reports changes while offline; the re-attach after a reconnect
    // brings back the real count.
    ctx.background_agents.set(0);
    ctx.working_on_results.set(false);
    ctx.background_hint.set(None);
    let should_reconnect =
        ctx.token.get_untracked().is_some() || ctx.require_login.get_untracked() == Some(false);
    if should_reconnect {
        schedule_reconnect(ctx);
    } else {
        ctx.connection_status.set(ConnectionStatus::Disconnected);
    }
}

/// Schedule a reconnect attempt after an exponential backoff delay (see
/// [`state::compute_backoff_delay_ms`]), or give up and surface a manual
/// "Retry" affordance once [`state::reconnect_attempts_exhausted`].
fn schedule_reconnect(ctx: WsContext) {
    let attempt = ctx.reconnect_attempt.get_untracked();
    if state::reconnect_attempts_exhausted(attempt) {
        ctx.connection_status.set(ConnectionStatus::Disconnected);
        ctx.reconnect_exhausted.set(true);
        return;
    }
    ctx.connection_status.set(ConnectionStatus::Reconnecting);
    let delay_ms = state::compute_backoff_delay_ms(attempt);
    ctx.reconnect_attempt.set(attempt + 1);
    spawn_local(async move {
        gloo_timers::future::sleep(Duration::from_millis(u64::from(delay_ms))).await;
        open_connection(ctx);
    });
}

/// Reset the reconnect counter and try again immediately — the "Retry"
/// button's handler once automatic reconnection has given up.
fn manual_retry(ctx: WsContext) {
    ctx.reconnect_attempt.set(0);
    ctx.reconnect_exhausted.set(false);
    open_connection(ctx);
}

/// How many event-loop turns to wait for another in-flight send to put the
/// sink back before concluding the socket is gone.
const SEND_CHECKOUT_ATTEMPTS: u32 = 32;

/// Take the send half out of the `RefCell` so [`send_client_envelope`] does
/// not hold a `RefMut` across `.await` (which panics if `ready` queues
/// `list_chats` and `attach` in the same turn, or if `attached` tries to
/// send while the attach frame is still flushing).
async fn checkout_sender(sender_rc: &Rc<RefCell<Option<WsSender>>>) -> Option<WsSender> {
    for _ in 0..SEND_CHECKOUT_ATTEMPTS {
        {
            let mut guard = sender_rc.borrow_mut();
            if let Some(sender) = guard.take() {
                return Some(sender);
            }
        }
        gloo_timers::future::sleep(Duration::from_millis(0)).await;
    }
    None
}

fn checkin_sender(sender_rc: &Rc<RefCell<Option<WsSender>>>, sender: WsSender) {
    let mut guard = sender_rc.borrow_mut();
    if guard.is_none() {
        *guard = Some(sender);
    }
}

/// Serialize `envelope` and send it on the open socket. Surfaces encode /
/// disconnected / send failures on `ctx.chat_error`.
fn send_client_envelope(
    ctx: WsContext,
    envelope: protocol::ClientEnvelope,
    encode_error: &'static str,
) {
    let Ok(payload) = serde_json::to_string(&envelope) else {
        ctx.chat_error.set(Some(encode_error.to_string()));
        return;
    };
    spawn_local(async move {
        let sender_rc = ctx.ws_sender.get_untracked();
        let Some(mut sender) = checkout_sender(&sender_rc).await else {
            ctx.chat_error
                .set(Some("Not connected to the gateway.".to_string()));
            return;
        };
        let result = sender.send_text(payload).await;
        checkin_sender(&sender_rc, sender);
        if let Err(err) = result {
            ctx.chat_error
                .set(Some(format!("Failed to send message: {err}")));
        }
    });
}

/// Ask the gateway to refresh this connection's chat list (sessions
/// sidebar). Fire-and-forget: failures just leave the sidebar's last known
/// state on screen rather than surfacing a user-facing error.
fn request_chat_list(ctx: &WsContext) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_chats(),
        "Failed to encode the chats list request.",
    );
}

/// Ask the gateway for skills installed on this process. Fire-and-forget:
/// failures leave the popup's last known (or empty) list rather than
/// surfacing a user-facing error.
fn request_skills_list(ctx: &WsContext) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_skills(),
        "Failed to encode the skills list request.",
    );
}

/// Ask the gateway for the MCP presets. Fire-and-forget; the reply fills
/// `mcp_presets` / `mcp_custom` (see the `McpPresets` arm of the event handler).
fn request_mcp_presets(ctx: &WsContext) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_mcp_presets(),
        "Failed to encode the MCP list request.",
    );
}

/// Show the MCP list in place of the chat and fetch it. Fetched here, on demand,
/// and never on connect or page load.
fn open_mcp_view(ctx: &WsContext) {
    clear_subagents_data(ctx);
    ctx.mcp_loaded.set(false);
    ctx.main_view.set(MainView::Mcps);
    request_mcp_presets(ctx);
}

/// Ask the gateway for the child agents and spawn tasks. Fire-and-forget; the reply
/// fills the sub-agents signals (see the `Subagents` arm of the event handler).
fn request_subagents(ctx: &WsContext) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_subagents(),
        "Failed to encode the sub-agents request.",
    );
}

/// Show the sub-agents list in place of the chat and fetch it. Fetched here, on demand,
/// and never on connect or page load.
fn open_subagents_view(ctx: &WsContext) {
    clear_mcp_data(ctx);
    ctx.subagents_loaded.set(false);
    ctx.main_view.set(MainView::Subagents);
    request_subagents(ctx);
}

/// Re-fetch the sub-agents list while it is showing.
fn refresh_subagents_view(ctx: &WsContext) {
    ctx.subagents_loaded.set(false);
    request_subagents(ctx);
}

/// Ask the gateway to turn the preset `name` on or off. `fields` holds the values from the
/// credentials form (API keys, tokens): they are sent once and not kept anywhere else.
fn request_set_mcp_preset(
    ctx: &WsContext,
    name: String,
    enabled: bool,
    fields: HashMap<String, String>,
) {
    ctx.mcp_row_error.set(None);
    ctx.mcp_busy.set(Some(name.clone()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_mcp_preset(name, enabled, fields),
        "Failed to encode the MCP change request.",
    );
}

/// Re-fetch the MCP list while it is showing.
fn refresh_mcp_view(ctx: &WsContext) {
    ctx.mcp_loaded.set(false);
    request_mcp_presets(ctx);
}

/// Drop everything the MCP page holds. The list of changed presets stays: a restart is
/// still pending after the page closes.
fn clear_mcp_data(ctx: &WsContext) {
    ctx.mcp_loaded.set(false);
    ctx.mcp_presets.set(Vec::new());
    ctx.mcp_custom.set(Vec::new());
    ctx.mcp_can_modify.set(false);
    ctx.mcp_busy.set(None);
    ctx.mcp_row_error.set(None);
}

/// Drop everything the sub-agents page holds.
fn clear_subagents_data(ctx: &WsContext) {
    ctx.subagents_loaded.set(false);
    ctx.subagent_agents.set(Vec::new());
    ctx.spawn_tasks.set(Vec::new());
    ctx.subagents_acp_enabled.set(false);
}

/// Open the Settings dialog on its first page (no configuration editor yet) and fetch
/// the page's list. Fetched on demand, never on connect.
fn open_settings(ctx: &WsContext) {
    ctx.config_error.set(None);
    ctx.config_file.set(ConfigFileView::Closed);
    ctx.settings_open.set(true);
    select_settings_page(ctx, SettingsPage::default());
}

/// Close the Settings dialog and drop the configuration text and lists it held.
fn close_settings(ctx: &WsContext) {
    ctx.settings_open.set(false);
    ctx.settings_panel.clear();
    close_config_file(ctx);
}

/// Ask the gateway for the list `page` shows. Fire-and-forget; the reply fills the
/// panel (see the `ToolSettings` and `McpServers` arms of the event handler).
fn request_settings_list(ctx: &WsContext, page: SettingsPage) {
    let envelope = match page {
        SettingsPage::Models => protocol::ClientEnvelope::list_model_presets(),
        SettingsPage::Providers => protocol::ClientEnvelope::list_providers(),
        SettingsPage::Channels => protocol::ClientEnvelope::list_channels(),
        SettingsPage::Tools | SettingsPage::ToolSafety => {
            protocol::ClientEnvelope::list_tool_settings()
        }
        SettingsPage::McpServers => protocol::ClientEnvelope::list_mcp_servers(),
        SettingsPage::Dream | SettingsPage::Skills | SettingsPage::Consolidator => {
            protocol::ClientEnvelope::list_memory_settings()
        }
    };
    send_client_envelope(
        *ctx,
        envelope,
        "Failed to encode the settings list request.",
    );
}

/// Show `page` in the Settings dialog and (re)fetch its list.
fn select_settings_page(ctx: &WsContext, page: SettingsPage) {
    let panel = ctx.settings_panel;
    panel.page.set(page);
    panel.error.set(None);
    panel.busy.set(None);
    panel.close_add_panel();
    panel.editing_preset.set(None);
    panel.confirm_delete_preset.set(None);
    panel.model_notice.set(None);
    panel.editing_provider.set(None);
    panel.confirm_delete_provider.set(None);
    panel.provider_notice.set(None);
    panel.close_channel_panels();
    match page {
        SettingsPage::Models => panel.model_presets_loaded.set(false),
        SettingsPage::Providers => panel.providers_loaded.set(false),
        SettingsPage::Channels => panel.channels_loaded.set(false),
        SettingsPage::Tools | SettingsPage::ToolSafety => panel.tools_loaded.set(false),
        SettingsPage::McpServers => panel.mcp_servers_loaded.set(false),
        SettingsPage::Dream | SettingsPage::Skills | SettingsPage::Consolidator => {
            panel.memory_settings_loaded.set(false)
        }
    }
    request_settings_list(ctx, page);
}

/// Re-fetch the list of the page that is open.
fn refresh_settings_page(ctx: &WsContext) {
    select_settings_page(ctx, ctx.settings_panel.page.get_untracked());
}

/// Ask the gateway to switch one tool or MCP server on or off in `config.json`. The reply
/// is a `tool_setting_set` / `mcp_server_set` or a `setting_error` event.
fn request_toggle_setting(ctx: &WsContext, (page, name, enabled): ToggleRequest) {
    ctx.settings_panel.error.set(None);
    ctx.settings_panel.busy.set(Some(name.clone()));
    let envelope = match page {
        // The Models, Providers and Channels pages have no switches; nothing sends one
        // for them.
        SettingsPage::Models
        | SettingsPage::Providers
        | SettingsPage::Channels
        | SettingsPage::Dream
        | SettingsPage::Skills
        | SettingsPage::Consolidator => return,
        SettingsPage::Tools | SettingsPage::ToolSafety => {
            protocol::ClientEnvelope::set_tool_enabled(name, enabled)
        }
        SettingsPage::McpServers => protocol::ClientEnvelope::set_mcp_server_enabled(name, enabled),
    };
    send_client_envelope(
        *ctx,
        envelope,
        "Failed to encode the settings change request.",
    );
}

/// Ask the gateway to load an MCP server's tools on demand or not in `config.json`. The
/// reply is an `mcp_server_exposure_set` or a `setting_error` event.
fn request_set_on_demand(ctx: &WsContext, (name, deferred): (String, bool)) {
    ctx.settings_panel.error.set(None);
    ctx.settings_panel.busy.set(Some(name.clone()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_mcp_server_deferred(name, deferred),
        "Failed to encode the MCP server change request.",
    );
}

/// Ask the gateway to save changed settings of one tool section. The reply is a
/// `tool_config_set` or a `tool_config_error` event.
fn request_set_tool_config(ctx: &WsContext, (tool, values): ToolConfigChange) {
    ctx.settings_panel.error.set(None);
    ctx.settings_panel.busy.set(Some(tool.clone()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_tool_config(tool, values),
        "Failed to encode the tool settings change request.",
    );
}

/// Ask the gateway to add a new MCP server `name` with the given settings. The reply is
/// an `mcp_server_added` or a `setting_error` event of kind `mcp_server_add`.
fn request_add_mcp_server(ctx: &WsContext, (name, values): ToolConfigChange) {
    ctx.settings_panel.add_error.set(None);
    ctx.settings_panel.busy.set(Some(ADD_BUSY_KEY.to_string()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::add_mcp_server(name, values),
        "Failed to encode the add MCP server request.",
    );
}

/// `detail` of a `setting_error` for a model preset change that was saved to
/// `config.json` but could not be applied to the running agent.
const SAVED_RELOAD_FAILED_DETAIL: &str = "saved_reload_failed";

/// Start of the `kind` of every `setting_error` about the Models page.
const MODEL_PRESET_SETTING_KIND_PREFIX: &str = "model_preset";

/// Mark a Models page request as in flight for `busy_key` and drop the previous error
/// and notice, so the reply's outcome is the only one shown.
fn start_model_preset_request(ctx: &WsContext, busy_key: String) {
    let panel = ctx.settings_panel;
    panel.error.set(None);
    panel.model_notice.set(None);
    panel.busy.set(Some(busy_key));
}

/// Ask the gateway to add the model preset `name` with the given settings. The reply is
/// a `model_presets` event naming the change, or a `setting_error` of kind
/// `model_preset_add` (shown in the add panel).
fn request_add_model_preset(ctx: &WsContext, (name, values): ToolConfigChange) {
    ctx.settings_panel.add_error.set(None);
    start_model_preset_request(ctx, MODEL_PRESET_ADD_BUSY_KEY.to_string());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::add_model_preset(name, values),
        "Failed to encode the add model preset request.",
    );
}

/// Ask the gateway to save changed settings of one model preset. The reply is a
/// `model_presets` event or a `setting_error` of kind `model_preset_config`.
fn request_save_model_preset(ctx: &WsContext, (name, values): ToolConfigChange) {
    start_model_preset_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_model_preset_config(name, values),
        "Failed to encode the model preset settings request.",
    );
}

/// Ask the gateway to delete one model preset. The reply is a `model_presets` event or a
/// `setting_error` of kind `model_preset_delete`.
fn request_delete_model_preset(ctx: &WsContext, name: String) {
    start_model_preset_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::delete_model_preset(name),
        "Failed to encode the delete model preset request.",
    );
}

/// Ask the gateway to make one model preset the default model, live. The reply is a
/// `model_presets` event or a `setting_error` of kind `model_preset_activate`.
fn request_activate_model_preset(ctx: &WsContext, name: String) {
    start_model_preset_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_default_model_preset(name),
        "Failed to encode the activate model preset request.",
    );
}

/// Start of the `kind` of every `setting_error` about the Providers page.
const PROVIDER_SETTING_KIND_PREFIX: &str = "provider_";

/// Mark a Providers page request as in flight for `busy_key` and drop the previous error
/// and notice, so the reply's outcome is the only one shown.
fn start_provider_request(ctx: &WsContext, busy_key: String) {
    let panel = ctx.settings_panel;
    panel.error.set(None);
    panel.provider_notice.set(None);
    panel.busy.set(Some(busy_key));
}

/// Ask the gateway to add a provider: `(kind, name, settings)`. The reply is a
/// `providers` event naming the change, or a `setting_error` of kind `provider_add`
/// (shown in the add panel). The settings may hold an API key: they are only sent.
fn request_add_provider(ctx: &WsContext, (kind, name, values): ProviderAddRequest) {
    ctx.settings_panel.add_error.set(None);
    start_provider_request(ctx, PROVIDER_ADD_BUSY_KEY.to_string());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::add_provider(kind, name, values),
        "Failed to encode the add provider request.",
    );
}

/// Ask the gateway to save changed settings of one provider. The reply is a `providers`
/// event or a `setting_error` of kind `provider_config`.
fn request_save_provider(ctx: &WsContext, (name, values): ToolConfigChange) {
    start_provider_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_provider_config(name, values),
        "Failed to encode the provider settings request.",
    );
}

/// Ask the gateway to clear the stored API key of one provider. The reply is a
/// `providers` event or a `setting_error` of kind `provider_config`.
fn request_forget_provider_key(ctx: &WsContext, name: String) {
    start_provider_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::forget_provider_key(name),
        "Failed to encode the forget provider key request.",
    );
}

/// Ask the gateway to delete one provider. The reply is a `providers` event or a
/// `setting_error` of kind `provider_delete`.
fn request_delete_provider(ctx: &WsContext, name: String) {
    start_provider_request(ctx, name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::delete_provider(name),
        "Failed to encode the delete provider request.",
    );
}

/// The `kind` of a `setting_error` about the Dream, Skills or Consolidator page.
const MEMORY_SETTINGS_KIND: &str = "memory_settings";

/// Ask the gateway to save changed settings of the Dream, Skills or Consolidator page:
/// `(section, settings)`. The reply is a `memory_settings` event naming the section, or
/// a `setting_error` of kind `memory_settings` (shown under the form).
fn request_save_memory_settings(ctx: &WsContext, (section, values): ToolConfigChange) {
    let panel = ctx.settings_panel;
    panel.error.set(None);
    panel.busy.set(Some(section.clone()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_memory_settings(section, values),
        "Failed to encode the settings request.",
    );
}

/// Start of the `kind` of every `setting_error` about the Channels page.
const CHANNEL_SETTING_KIND_PREFIX: &str = "channel_";

/// Mark a Channels page request for `channel_type` as in flight and drop the previous
/// error, so the reply's outcome is the only one shown.
fn start_channel_request(ctx: &WsContext, channel_type: &str) {
    let panel = ctx.settings_panel;
    panel.error.set(None);
    panel.add_error.set(None);
    panel.busy.set(Some(channel_type.to_string()));
}

/// Ask the gateway to set up a channel: `(channel type, settings)`. The reply is a
/// `channels` event naming the change, or a `setting_error` of kind `channel_add` (shown
/// in the create form). The settings may hold passwords: they are only sent.
fn request_add_channel(ctx: &WsContext, (channel_type, values): ToolConfigChange) {
    start_channel_request(ctx, &channel_type);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::add_channel(channel_type, values),
        "Failed to encode the create channel request.",
    );
}

/// Ask the gateway to save changed settings of one channel. The reply is a `channels`
/// event or a `setting_error` of kind `channel_config`.
fn request_save_channel(ctx: &WsContext, (channel_type, values): ToolConfigChange) {
    start_channel_request(ctx, &channel_type);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_channel_config(channel_type, values),
        "Failed to encode the channel settings request.",
    );
}

/// Ask the gateway to delete one channel. The reply is a `channels` event or a
/// `setting_error` of kind `channel_delete`.
fn request_delete_channel(ctx: &WsContext, channel_type: String) {
    start_channel_request(ctx, &channel_type);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::delete_channel(channel_type),
        "Failed to encode the delete channel request.",
    );
}

/// Ask the gateway which models `provider` offers, for the model drop-down of the preset
/// forms; its list shows as loading until the `provider_models` reply lands.
fn request_provider_models(ctx: &WsContext, provider: String) {
    ctx.settings_panel.provider_models.update(|cache| {
        cache.insert(provider.clone(), ProviderModelsState::Loading);
    });
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_provider_models(provider),
        "Failed to encode the provider models request.",
    );
}

/// Ask the gateway to save changed settings of one MCP server (command, URL,
/// environment, ...). The reply is an `mcp_server_config_set` or a `setting_error` event.
fn request_set_mcp_server_config(ctx: &WsContext, (name, values): ToolConfigChange) {
    ctx.settings_panel.error.set(None);
    ctx.settings_panel.busy.set(Some(name.clone()));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_mcp_server_config(name, values),
        "Failed to encode the MCP server settings request.",
    );
}

/// The connection to the gateway is back: the Settings pages accept changes again. A
/// change request still waiting for its reply is given up (replies go to the connection
/// that asked, which is gone). When a restart was under way it is now over, so its
/// banner and popup go; in both cases the open list is fetched again so it shows what
/// the gateway now has.
fn settings_after_reconnect(ctx: &WsContext) {
    let panel = ctx.settings_panel;
    let outcome = after_reconnect(
        panel.restarting.get_untracked(),
        panel.busy.get_untracked().is_some(),
    );
    panel.offline.set(false);
    panel.restarting.set(false);
    panel.busy.set(None);
    if outcome.clear_restart_notice {
        panel.restart_notice.set(false);
        panel.added_notice.set(None);
        ctx.config_saved_notice.set(false);
    }
    if outcome.refetch_list && ctx.settings_open.get_untracked() {
        refresh_settings_page(ctx);
    }
}

/// A tool or MCP server change was saved: the switch is no longer in flight, and a
/// restart is needed when the file actually changed.
fn finish_setting_change(ctx: &WsContext, restart_required: bool) {
    ctx.settings_panel.busy.set(None);
    ctx.settings_panel.error.set(None);
    if restart_required {
        ctx.settings_panel.restart_notice.set(true);
    }
}

/// Ask the gateway for `config.json` and show the editor once it arrives (see the
/// `ConfigFile` arm of the event handler). Fetched on demand, never on connect.
fn open_config_file(ctx: &WsContext) {
    ctx.config_error.set(None);
    ctx.config_file.set(ConfigFileView::Loading);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::get_config_file(),
        "Failed to encode the configuration request.",
    );
}

/// Leave the configuration editor and drop its text, discarding unsaved edits.
fn close_config_file(ctx: &WsContext) {
    ctx.config_file.set(ConfigFileView::Closed);
    ctx.config_saving.set(false);
    ctx.config_error.set(None);
}

/// Send the edited configuration text to the gateway, which validates it before
/// writing. The reply is `config_file_saved` or `config_file_error`.
fn request_save_config_file(ctx: &WsContext, content: String) {
    ctx.config_error.set(None);
    ctx.config_saving.set(true);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::save_config_file(content),
        "Failed to encode the configuration save request.",
    );
}

/// Ask the gateway to restart the bot process (administrators only; anyone else gets a
/// `restart_error`). The reply is `restarting`; the connection then drops and reconnects
/// once the bot is back.
fn request_restart(ctx: &WsContext) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        ctx.config_error
            .set(Some("Not connected to a chat yet.".to_string()));
        return;
    };
    ctx.config_error.set(None);
    ctx.settings_panel.error.set(None);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::restart_gateway(chat_id),
        "Failed to encode the restart request.",
    );
}

/// Go back to the chat and drop the data of whichever list page was open.
fn close_main_view(ctx: &WsContext) {
    ctx.main_view.set(MainView::Chat);
    clear_mcp_data(ctx);
    clear_subagents_data(ctx);
}

/// Ask the gateway which tools the active chat's agent mode exposes.
/// Fire-and-forget like [`request_skills_list`]; a no-op before the chat id
/// is known. Stale replies from a previous chat are dropped by
/// [`should_drop_event`].
fn request_tools_list(ctx: &WsContext) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_tools(chat_id),
        "Failed to encode the tools list request.",
    );
}

fn apply_session_title(ctx: &WsContext, chat_id: &str, title: &str) {
    ctx.sessions.update(|sessions| {
        if let Some(session) = sessions.iter_mut().find(|session| session.id == chat_id) {
            session.title = title.to_string();
        }
    });
}

fn request_rename(ctx: &WsContext, chat_id: String, title: String) {
    apply_session_title(ctx, &chat_id, &title);
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::rename_chat(chat_id, title),
        "Failed to encode the rename request.",
    );
}

/// Pin or unpin `chat_id`: the sidebar updates optimistically, and a failed
/// request (`session_not_found`, `pin_failed`) triggers a list refresh that
/// restores the stored state.
fn request_pin(ctx: &WsContext, chat_id: String, pinned: bool) {
    ctx.sessions
        .update(|sessions| _ = state::set_session_pinned(sessions, &chat_id, pinned));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::pin_chat(chat_id, pinned),
        "Failed to encode the pin request.",
    );
}

/// Ask the gateway to fork `chat_id` into a new chat. `before_user_index`
/// `None` copies the whole transcript (sidebar kebab); `Some(n)` copies up
/// to — not including — user turn `n`, keeping the assistant reply just
/// before it. The reply is an `attached` event for the new chat — handled
/// by the existing `ServerEvent::Attached` branch below, which already
/// adopts the new `chat_id`, loads its history, and refreshes the chat
/// list, so no fork-specific reply handling is needed here.
///
/// Refuses while a turn is in flight: the source transcript is still
/// moving, and a fork then would race the live stream.
fn request_fork(ctx: &WsContext, chat_id: String, before_user_index: Option<u64>) {
    if ctx.active_turn_id.get_untracked().is_some() {
        return;
    }
    reset_local_transcript(ctx);
    let envelope = match before_user_index {
        Some(index) => protocol::ClientEnvelope::fork_chat_before(chat_id, index),
        None => protocol::ClientEnvelope::fork_chat(chat_id),
    };
    send_client_envelope(*ctx, envelope, "Failed to encode the fork request.");
}

/// Ask the gateway to permanently delete `chat_id`'s session.
///
/// Refuses locally when this connection only has one chat left — the UI
/// also blocks that path, but the list can shrink between opening the
/// confirm dialog and confirming. No optimistic local removal from
/// `ctx.sessions` here (unlike [`request_rename`]'s optimistic title
/// update): the gateway always fans `chat_deleted` back to the requester
/// too (see the backend's `handle_envelope_delete_chat`), so
/// [`dispatch_server_event`] removing the row then is the single source of
/// truth — no risk of a row vanishing from the sidebar on a request that
/// then comes back `session_not_found` / `delete_failed`.
fn request_delete(ctx: &WsContext, chat_id: String) {
    if ctx.sessions.get_untracked().len() <= 1 {
        ctx.chat_error.set(Some(
            "It is not possible to delete the only session.".to_string(),
        ));
        return;
    }
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::delete_chat(chat_id),
        "Failed to encode the delete request.",
    );
}

/// Ask the gateway to wipe `chat_id`'s conversation, leaving the session (and
/// its sidebar row) in place.
///
/// Unlike [`request_delete`], clearing the only remaining chat is allowed —
/// there's no risk of leaving the sidebar empty. No local turn-in-flight
/// guard either: the gateway aborts any running turn as part of handling
/// `clear_session` server-side. No optimistic local wipe (same reasoning as
/// `request_delete`): the gateway always fans `session_cleared` back to the
/// requester too, so [`dispatch_server_event`] emptying the transcript then
/// is the single source of truth.
fn request_clear(ctx: &WsContext, chat_id: String) {
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::clear_session(chat_id),
        "Failed to encode the clear-session request.",
    );
}

/// Ask the gateway for `chat_id`'s persisted idle-compact summary.
///
/// Opens the dialog in a loading state immediately; [`handle_session_summary`]
/// fills it when the `session_summary` event arrives. No optimistic text —
/// the gateway is the source of truth.
fn request_summary(ctx: &WsContext, chat_id: String) {
    ctx.summary_popup.set(Some(SessionSummaryPopup {
        chat_id: chat_id.clone(),
        text: None,
        last_active: None,
    }));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::get_session_summary(chat_id),
        "Failed to encode the session-summary request.",
    );
}

fn request_workspace(ctx: &WsContext, chat_id: String) {
    ctx.workspace_popup.set(Some(WorkspaceDialogState {
        chat_id: chat_id.clone(),
        path: None,
        parent: None,
        entries: Vec::new(),
        error: None,
    }));
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_directories(chat_id, None),
        "Failed to encode the list-directories request.",
    );
}

fn request_workspace_browse(ctx: &WsContext, path: String) {
    let Some(chat_id) = ctx
        .workspace_popup
        .get_untracked()
        .map(|state| state.chat_id)
    else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::list_directories(chat_id, Some(path)),
        "Failed to encode the list-directories request.",
    );
}

fn request_set_workspace_scope(ctx: &WsContext, workspace_folder: String, access_mode: String) {
    let Some(chat_id) = ctx
        .workspace_popup
        .get_untracked()
        .map(|state| state.chat_id)
    else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_workspace_scope(chat_id, workspace_folder, Some(access_mode)),
        "Failed to encode the set-workspace-scope request.",
    );
}

fn request_default_workspace_scope(ctx: &WsContext) {
    let Some(chat_id) = ctx
        .workspace_popup
        .get_untracked()
        .map(|state| state.chat_id)
    else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_workspace_scope(chat_id, "default", None),
        "Failed to encode the set-workspace-scope request.",
    );
}

fn handle_directories(
    ctx: &WsContext,
    chat_id: String,
    path: String,
    parent: Option<String>,
    entries: Vec<protocol::DirectoryEntry>,
) {
    let matches_open = ctx
        .workspace_popup
        .get_untracked()
        .is_some_and(|popup| popup.chat_id == chat_id);
    if !matches_open {
        return;
    }
    ctx.workspace_popup.set(Some(WorkspaceDialogState {
        chat_id,
        path: Some(path),
        parent,
        entries: entries
            .into_iter()
            .map(|entry| WorkspaceDirectoryEntry {
                name: entry.name,
                path: entry.path,
            })
            .collect(),
        error: None,
    }));
}

fn page_is_localhost() -> bool {
    let hostname = web_sys::window()
        .and_then(|window| window.location().hostname().ok())
        .unwrap_or_default();
    hostname.eq_ignore_ascii_case("localhost")
        || hostname == "127.0.0.1"
        || hostname == "[::1]"
        || hostname == "::1"
}

/// Ask the gateway to cancel the in-flight turn on the active chat.
///
/// No optimistic local close (same reasoning as [`request_delete`]): the
/// gateway fans `turn_aborted` back to the requester too (see the backend's
/// `handle_envelope_abort_turn`), so [`dispatch_server_event`] closing the
/// bubble then is the single source of truth. Closing it here instead would
/// leave the transcript claiming the turn ended even when the abort came back
/// rejected and the stream is in fact still running.
///
/// What it does do locally is stop *rendering* the turn's streamed text (see
/// [`WsContext::stopping_turn_id`]): the bubble stays open until the gateway
/// answers, but the transcript no longer grows while a backlog drains.
fn request_abort_turn(ctx: &WsContext) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    let active_turn_id = ctx.active_turn_id.get_untracked();
    ctx.stopping_turn_id.set(active_turn_id.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::abort_turn(chat_id, active_turn_id),
        "Failed to encode the abort request.",
    );
}

/// The active turn's id when its streamed text should be rendered, or `None`
/// when there is no active turn or the user has pressed Stop for it.
fn active_turn_rendering_stream_text(ctx: &WsContext) -> Option<String> {
    let turn_id = ctx.active_turn_id.get_untracked()?;
    let stopping_turn_id = ctx.stopping_turn_id.get_untracked();
    state::should_render_stream_text(&turn_id, stopping_turn_id.as_deref()).then_some(turn_id)
}

/// Answer the open approval card. Not optimistic, like
/// [`request_abort_turn`]: the card closes when `tool_approval_resolved`
/// comes back, so a rejected answer leaves it in place.
///
/// With a `grant` the gateway also pre-approves later calls as far as it says;
/// the banner appears when its `tool_grants_updated` reply arrives.
fn request_tool_approval_response(
    ctx: &WsContext,
    approved_ids: Vec<String>,
    grant: Option<protocol::ToolApprovalGrant>,
) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    let Some(pending) = ctx.pending_approval.get_untracked() else {
        return;
    };
    let envelope = match grant {
        Some(grant) => protocol::ClientEnvelope::tool_approval_response_with_grant(
            chat_id,
            pending.request_id,
            approved_ids,
            grant,
        ),
        None => protocol::ClientEnvelope::tool_approval_response(
            chat_id,
            pending.request_id,
            approved_ids,
        ),
    };
    send_client_envelope(
        *ctx,
        envelope,
        "Failed to encode the tool approval response.",
    );
}

/// Ask the gateway to forget everything the active chat pre-approved. Not
/// optimistic: the banner goes away when `tool_grants_updated` comes back.
fn request_revoke_tool_grants(ctx: &WsContext) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::revoke_tool_grants(chat_id),
        "Failed to encode the revoke request.",
    );
}

/// Answer the active chat's pending `question_request` with either a picked
/// option id or free text.
fn request_question_response(
    ctx: &WsContext,
    option_id: Option<String>,
    free_text: Option<String>,
) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    let Some(pending) = ctx.pending_question.get_untracked() else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::question_response(
            chat_id,
            pending.request_id,
            option_id,
            free_text,
        ),
        "Failed to encode the question response.",
    );
}

/// Decline the active chat's pending `question_request` so the agent asks
/// what the user wants to clarify instead.
fn request_question_chat_about(ctx: &WsContext) {
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    let Some(pending) = ctx.pending_question.get_untracked() else {
        return;
    };
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::question_chat_about(chat_id, pending.request_id),
        "Failed to encode the question response.",
    );
}

/// Ask the gateway to change the active chat's model-preset override.
///
/// Applies `name` optimistically (before the ack) so the trigger label
/// updates instantly; a rejection still lands as a generic `error` banner
/// via [`dispatch_server_event`]'s `ServerEvent::Error` arm — same as every
/// other request in this file — rather than reverting the optimistic value,
/// since the next `attached` (chat switch) or a retried selection both
/// naturally reconcile it.
fn request_set_agent_mode(ctx: &WsContext, name: String) {
    if ctx.agent_mode.get_untracked() == name {
        return;
    }
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    ctx.agent_mode.set(name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_mode(chat_id, name),
        "Failed to encode the set-mode request.",
    );
}

fn request_set_model_preset(ctx: &WsContext, name: String) {
    if ctx.model_preset.get_untracked() == name {
        return;
    }
    let Some(chat_id) = ctx.chat_id.get_untracked() else {
        return;
    };
    ctx.model_preset.set(name.clone());
    send_client_envelope(
        *ctx,
        protocol::ClientEnvelope::set_model_preset(chat_id, name),
        "Failed to encode the set-model-preset request.",
    );
}

/// Drop local transcript/turn state so leftover frames from the previous
/// `chat_id` are ignored until a new `attached` (or `ready`) lands.
fn reset_local_transcript(ctx: &WsContext) {
    clear_stored_entries();
    clear_stored_chat_id();
    ctx.entries.set(Vec::new());
    ctx.next_id.set(0);
    ctx.turn_index.set(HashMap::new());
    clear_message_queue(ctx);
    ctx.active_turn_id.set(None);
    clear_turn_prompts(ctx);
    ctx.chat_id.set(None);
    ctx.chat_error.set(None);
    ctx.split_stream_on_next_delta.set(false);
}

/// Subscribe this connection to an existing `chat_id`, clearing the local
/// transcript first so `should_drop_event` ignores leftover frames from the
/// previous subscription until `attached` arrives with this chat's history.
fn attach_to_session(ctx: &WsContext, selected_id: String) {
    close_main_view(ctx);
    if ctx.chat_id.get_untracked().as_deref() == Some(selected_id.as_str()) {
        return;
    }
    reset_local_transcript(ctx);

    let connected = ctx.ws_sender.get_untracked().borrow().as_ref().is_some();
    if connected {
        send_client_envelope(
            *ctx,
            protocol::ClientEnvelope::attach(selected_id),
            "Failed to encode the attach request.",
        );
    } else {
        // Nothing to send on yet. Reopen and let `ready` attach, rather
        // than stranding the user on a cleared transcript with no chat
        // — the same fallback `start_new_chat` uses.
        ctx.pending_attach.set(Some(selected_id));
        ctx.reconnect_attempt.set(0);
        ctx.reconnect_exhausted.set(false);
        open_connection(*ctx);
    }
}

/// Apply a `chat_deleted` event: drop the row from the sidebar, and if it
/// was the chat this connection is looking at, attach to the next remaining
/// session instead of minting a replacement "New chat".
fn handle_chat_deleted(ctx: &WsContext, chat_id: String) {
    let was_active = ctx.chat_id.get_untracked().as_deref() == Some(chat_id.as_str());
    let next_id = if was_active {
        state::next_session_id_after(&ctx.sessions.get_untracked(), &chat_id)
    } else {
        None
    };
    ctx.sessions.update(|sessions| {
        sessions.retain(|session| session.id != chat_id);
    });
    // Every connection subscribed to the deleted chat gets this event (see
    // the backend's `handle_envelope_delete_chat`), not just the one that
    // asked for the delete — so only switch away when it was actually the
    // chat this connection is looking at.
    if !was_active {
        return;
    }
    match next_id {
        Some(next_id) => attach_to_session(ctx, next_id),
        None => {
            // Last remaining chat disappeared (e.g. another tab deleted it).
            // Leave a blank transcript rather than auto-creating a new one;
            // the user can click "New chat" themselves.
            reset_local_transcript(ctx);
            ctx.pending_attach.set(None);
        }
    }
}

/// Apply a `session_cleared` event: empty the transcript in place, without
/// touching the sidebar row or the connection's subscription.
///
/// Every connection subscribed to the cleared chat gets this event (see the
/// backend's `handle_envelope_clear_session`), not just the one that asked
/// for the clear — but a chat this connection isn't currently looking at has
/// no local transcript to empty, so this only acts when `chat_id` is the
/// active chat. Unlike [`handle_chat_deleted`], this never calls
/// [`reset_local_transcript`]: that also drops `ctx.chat_id` and the stored
/// chat id, which would strand this connection with no chat to send on.
fn handle_session_summary(ctx: &WsContext, chat_id: String, text: String, last_active: String) {
    let matches_open = ctx
        .summary_popup
        .get_untracked()
        .is_some_and(|popup| popup.chat_id == chat_id);
    if !matches_open {
        return;
    }
    ctx.summary_popup.set(Some(SessionSummaryPopup {
        chat_id,
        text: Some(text),
        last_active: Some(last_active),
    }));
}

fn handle_session_cleared(ctx: &WsContext, chat_id: String) {
    ctx.sessions.update(|sessions| {
        if let Some(item) = sessions.iter_mut().find(|item| item.id == chat_id) {
            item.has_summary = false;
        }
    });
    if ctx
        .summary_popup
        .get_untracked()
        .is_some_and(|popup| popup.chat_id == chat_id)
    {
        ctx.summary_popup.set(None);
    }
    if ctx.chat_id.get_untracked().as_deref() != Some(chat_id.as_str()) {
        return;
    }
    clear_stored_entries();
    ctx.entries.set(Vec::new());
    ctx.next_id.set(0);
    ctx.turn_index.set(HashMap::new());
    clear_message_queue(ctx);
    ctx.active_turn_id.set(None);
    clear_turn_prompts(ctx);
    ctx.split_stream_on_next_delta.set(false);
    ctx.chat_error.set(None);
    ctx.session_usage.set(None);
}

/// Reset every piece of local per-chat state and ask the gateway for a
/// brand-new chat. Used by the "New chat" header action — not by delete,
/// which switches to a remaining session instead of minting a replacement.
fn start_new_chat(ctx: &WsContext) {
    close_main_view(ctx);
    reset_local_transcript(ctx);
    ctx.pending_attach.set(None);

    let connected = ctx.ws_sender.get_untracked().borrow().as_ref().is_some();
    if connected {
        send_client_envelope(
            *ctx,
            protocol::ClientEnvelope::new_chat(),
            "Failed to encode the new-chat request.",
        );
    } else {
        // Nothing to send on yet. Reopen and let `ready` mint a fresh
        // chat_id once the socket comes back up.
        ctx.reconnect_attempt.set(0);
        ctx.reconnect_exhausted.set(false);
        open_connection(*ctx);
    }
}

/// How long after a turn finishes to re-request the chat list, to pick up a
/// title that was still generating when [`request_chat_list`]'s
/// immediately-on-completion call ran. See [`schedule_delayed_chat_list_refresh`].
const TITLE_REFRESH_DELAY_MS: u32 = 4_000;
/// Second follow-up after [`TITLE_REFRESH_DELAY_MS`], for slower reasoning
/// models whose title call is still in flight at the first refresh.
const TITLE_REFRESH_RETRY_DELAY_MS: u32 = 8_000;

/// Follow-up [`request_chat_list`] a few seconds after a turn completes.
///
/// Title generation (`maybe_schedule_title_generation` server-side) is a
/// fire-and-forget background LLM call kicked off only once the turn
/// finishes — it is not remotely done by the time this connection's own
/// `stream_end`/final `message` arrives, so the immediate refresh at
/// completion almost always still shows the "New chat" placeholder. There is
/// no push notification for "title ready", so this is a best-effort pair of
/// timers rather than a guarantee: if the LLM call is unusually slow, the
/// real title only shows up on the *next* refresh (another turn, a new chat,
/// or a reconnect).
fn schedule_delayed_chat_list_refresh(ctx: WsContext) {
    spawn_local(async move {
        gloo_timers::future::sleep(Duration::from_millis(u64::from(TITLE_REFRESH_DELAY_MS))).await;
        request_chat_list(&ctx);
        gloo_timers::future::sleep(Duration::from_millis(u64::from(
            TITLE_REFRESH_RETRY_DELAY_MS,
        )))
        .await;
        request_chat_list(&ctx);
    });
}

/// Close the current send half, if any, so the paired receive loop ends.
/// Used by [`open_connection`] (replace the live socket) and
/// [`close_connection`] (logout). Closing is async; [`WsContext::generation`]
/// is what actually drops events from a socket that has not finished
/// tearing down yet.
fn close_current_sender(ctx: &WsContext) {
    if let Some(mut sender) = ctx.ws_sender.get_untracked().borrow_mut().take() {
        spawn_local(async move {
            let _ = sender.close().await;
        });
    }
}

/// Tear down the current socket without letting [`handle_connection_closed`]
/// schedule an automatic reconnect (bumping `generation` makes its
/// eventual, stale `on_close` callback a no-op). Used by logout.
fn close_connection(ctx: &WsContext) {
    ctx.generation.set(ctx.generation.get_untracked() + 1);
    close_current_sender(ctx);
}

#[component]
fn ChatLauncher(on_open: impl Fn() + 'static + Copy) -> impl IntoView {
    view! {
        <button
            type="button"
            aria-label="Open chat"
            class="fixed bottom-6 right-6 z-50 flex h-16 w-16 items-center justify-center rounded-full bg-slate-900 text-3xl shadow-lg transition hover:scale-105 hover:bg-slate-800 focus:outline-none focus:ring-2 focus:ring-slate-400 focus:ring-offset-2"
            on:click=move |_| on_open()
        >
            "🦀"
        </button>
    }
}

/// Full-widget loading indicator shown while the gateway's login policy
/// (`GET /v1/auth/config`) is being fetched, so the user sees progress
/// rather than an empty panel.
#[component]
fn ChatLoading() -> impl IntoView {
    view! {
        <div
            role="status"
            aria-live="polite"
            class="flex min-h-screen flex-col items-center justify-center gap-3 text-slate-600"
        >
            <div class="h-8 w-8 animate-spin rounded-full border-4 border-slate-200 border-t-slate-900"></div>
            <div>"Connecting…"</div>
        </div>
    }
}

#[component]
pub fn App() -> impl IntoView {
    let hash_token = consume_hash_token();
    if let Some(ref jwt) = hash_token {
        let _ = SessionStorage::set(TOKEN_STORAGE_KEY, jwt);
        persist_embed_mode(true);
        if let Some(email) = crate::sso_handoff::email_from_jwt(jwt) {
            persist_email(&email);
        }
    }
    let embed_mode = hash_token.is_some() || read_embed_mode();
    // Behind a Bot supervisor the chat is the whole page: the user came here
    // from the roster or the switcher to chat with this Bot.
    let page_bot = bot_base::page_bot();
    if embed_mode || page_bot.is_some() {
        let _ = BrowserLocalStorage::set(CHAT_OPEN_STORAGE_KEY, &true);
        let _ = BrowserLocalStorage::set(EXPANDED_STORAGE_KEY, &true);
    }

    let token = RwSignal::new(hash_token.or_else(read_stored_token));
    let login_error = RwSignal::new(None::<String>);
    let login_pending = RwSignal::new(false);
    let chat_open = RwSignal::new(if embed_mode {
        true
    } else {
        BrowserLocalStorage::get::<bool>(CHAT_OPEN_STORAGE_KEY).unwrap_or(false)
    });
    let expanded = RwSignal::new(if embed_mode {
        true
    } else {
        BrowserLocalStorage::get::<bool>(EXPANDED_STORAGE_KEY).unwrap_or(false)
    });

    let require_login = RwSignal::new(None::<bool>);
    let auth_config_fetch_started = RwSignal::new(false);

    let client_id = RwSignal::new(read_or_create_client_id());
    let chat_id = RwSignal::new(read_stored_chat_id());
    let connection_status = RwSignal::new(ConnectionStatus::Disconnected);
    let reconnect_attempt = RwSignal::new(0u32);
    let reconnect_exhausted = RwSignal::new(false);
    let ws_base_override = RwSignal::new(read_ws_base_override());
    let ws_sender = RwSignal::new_local(Rc::new(RefCell::new(None::<WsSender>)));
    let generation = RwSignal::new(0u64);

    // `turn_index`/`active_turn_id` below always start empty on load (never
    // persisted), so any entry restored mid-turn has no way left to ever
    // resume or finish — close those out now rather than leave a cursor
    // blinking forever. Also re-persist so a stale mid-turn snapshot isn't
    // re-normalized on every subsequent load.
    let mut initial_entries = read_stored_entries();
    state::finish_orphaned_entries(&mut initial_entries);
    persist_entries(&initial_entries);
    let next_id = RwSignal::new(next_entry_id(&initial_entries));
    let entries = RwSignal::new(initial_entries);
    let turn_index = RwSignal::new(HashMap::<String, u64>::new());
    let active_turn_id = RwSignal::new(None::<String>);
    let chat_error = RwSignal::new(None::<String>);
    // Not fetched from anywhere: the gateway (unlike `rust-bot api`) has no
    // documented example-prompts endpoint this crate depends on, so the
    // empty-state suggestion list simply stays empty for now.
    let example_prompts = RwSignal::new(Vec::<String>::new());
    let composer_draft = RwSignal::new(String::new());
    let user_email = RwSignal::new(read_stored_email().or_else(|| {
        token
            .get_untracked()
            .as_deref()
            .and_then(crate::sso_handoff::email_from_jwt)
            .inspect(|email| persist_email(email))
    }));
    let bot_version = RwSignal::new(None::<String>);
    let token_streaming = RwSignal::new(false);
    let sessions = RwSignal::new(Vec::<SessionListItem>::new());
    let sidebar_open =
        RwSignal::new(BrowserLocalStorage::get::<bool>(SIDEBAR_OPEN_STORAGE_KEY).unwrap_or(false));
    let pending_attach = RwSignal::new(None::<String>);
    let split_stream_on_next_delta = RwSignal::new(false);
    let stopping_turn_id = RwSignal::new(None::<String>);
    let model_presets = RwSignal::new(Vec::<String>::new());
    let model_preset = RwSignal::new("default".to_string());
    let agent_mode = RwSignal::new("standard".to_string());
    let session_usage = RwSignal::new(None::<SessionTokenUsage>);
    let skills = RwSignal::new(Vec::<SkillSummary>::new());
    let tools = RwSignal::new(Vec::<ToolSummary>::new());
    let main_view = RwSignal::new(MainView::Chat);
    let subagent_agents = RwSignal::new(Vec::<AcpAgentSummary>::new());
    let spawn_tasks = RwSignal::new(Vec::<SpawnTaskSummary>::new());
    let subagents_acp_enabled = RwSignal::new(false);
    let subagents_loaded = RwSignal::new(false);
    let background_agents = RwSignal::new(0usize);
    let working_on_results = RwSignal::new(false);
    let background_hint = RwSignal::new(None::<String>);
    let mcp_presets = RwSignal::new(Vec::<McpPresetSummary>::new());
    let mcp_custom = RwSignal::new(Vec::<McpCustomServerSummary>::new());
    let mcp_loaded = RwSignal::new(false);
    let mcp_can_modify = RwSignal::new(false);
    let mcp_busy = RwSignal::new(None::<String>);
    let mcp_row_error = RwSignal::new(None::<(String, String)>);
    let mcp_changed = RwSignal::new(Vec::<String>::new());
    let user_role = RwSignal::new(None::<String>);
    let startup_warnings = RwSignal::new(Vec::<protocol::StartupWarning>::new());
    // Messages of start-up warnings the user dismissed. Kept for the page's lifetime,
    // so a reconnect does not bring them back.
    let dismissed_startup_warnings = RwSignal::new(Vec::<String>::new());
    let settings_open = RwSignal::new(false);
    let config_file = RwSignal::new(ConfigFileView::Closed);
    let config_saving = RwSignal::new(false);
    let config_error = RwSignal::new(None::<String>);
    let config_saved_notice = RwSignal::new(false);
    let settings_panel = SettingsPanel::new();
    let summary_popup = RwSignal::new(None::<SessionSummaryPopup>);
    let workspace_popup = RwSignal::new(None::<WorkspaceDialogState>);
    let pending_approval = RwSignal::new(None::<state::PendingApproval>);
    let tool_grants = RwSignal::new(state::ToolGrants::default());
    let pending_question = RwSignal::new(None::<state::PendingQuestion>);
    let queued_messages = RwSignal::new(Vec::<state::QueuedMessage>::new());
    let queue_paused = RwSignal::new(false);

    let ws_context = WsContext {
        token,
        require_login,
        client_id,
        chat_id,
        connection_status,
        entries,
        next_id,
        turn_index,
        active_turn_id,
        stopping_turn_id,
        chat_error,
        reconnect_attempt,
        reconnect_exhausted,
        ws_base_override,
        ws_sender,
        generation,
        token_streaming,
        sessions,
        pending_attach,
        split_stream_on_next_delta,
        model_presets,
        model_preset,
        agent_mode,
        session_usage,
        skills,
        tools,
        main_view,
        mcp_presets,
        mcp_custom,
        mcp_loaded,
        mcp_can_modify,
        mcp_busy,
        mcp_row_error,
        mcp_changed,
        user_role,
        startup_warnings,
        settings_open,
        config_file,
        config_saving,
        config_error,
        config_saved_notice,
        settings_panel,
        subagent_agents,
        spawn_tasks,
        subagents_acp_enabled,
        subagents_loaded,
        background_agents,
        working_on_results,
        background_hint,
        summary_popup,
        workspace_popup,
        pending_approval,
        tool_grants,
        pending_question,
        queued_messages,
        queue_paused,
    };

    // Session restored from a previous page load: reopen the WebSocket so a
    // refresh doesn't leave the user "logged in" but disconnected.
    if token.get_untracked().is_some() {
        open_connection(ws_context);
    }

    // Discover whether this gateway instance requires login at all — an
    // unauthenticated `GET /v1/auth/config` (see `chat_ui::api::fetch_auth_config`'s
    // doc comment). Fired at most once, either right away (if the chat
    // widget was already open on a previous visit) or the first time the
    // user opens it (see `open_chat` below) — no point spending a request
    // on a visitor who never opens the widget.
    let ensure_auth_config = move || {
        if auth_config_fetch_started.get_untracked() {
            return;
        }
        auth_config_fetch_started.set(true);
        spawn_local(async move {
            match chat_ui::api::fetch_auth_config(&bot_base::page_prefix()).await {
                Ok(config) => {
                    require_login.set(Some(config.require_login));
                    let version = config.version.trim();
                    bot_version.set((!version.is_empty()).then(|| version.to_string()));
                    // A guest-capable instance with no session restored yet:
                    // connect immediately rather than waiting for the user
                    // to do anything, since there is no `LoginForm` to wait
                    // on in this mode.
                    if !config.require_login && token.get_untracked().is_none() {
                        open_connection(ws_context);
                    }
                }
                Err(err) => {
                    log::warn!(
                        "Failed to fetch /v1/auth/config, defaulting to requiring login: {err}"
                    );
                    require_login.set(Some(true));
                }
            }
        });
    };
    if chat_open.get_untracked() {
        ensure_auth_config();
    }

    let do_login = move |email: String, password: String| {
        login_error.set(None);
        login_pending.set(true);
        spawn_local(async move {
            match login(&bot_base::page_prefix(), &email, &password).await {
                Ok(jwt) => {
                    let _ = SessionStorage::set(TOKEN_STORAGE_KEY, &jwt);
                    persist_email(&email);
                    user_email.set(Some(email));
                    clear_stored_entries();
                    entries.set(Vec::new());
                    next_id.set(0);
                    turn_index.set(HashMap::new());
                    active_turn_id.set(None);
                    clear_message_queue(&ws_context);
                    pending_approval.set(None);
                    pending_question.set(None);
                    tool_grants.set(state::ToolGrants::default());
                    split_stream_on_next_delta.set(false);
                    reconnect_attempt.set(0);
                    reconnect_exhausted.set(false);
                    token.set(Some(jwt));
                    open_connection(ws_context);
                }
                Err(err) => login_error.set(Some(err.to_string())),
            }
            login_pending.set(false);
        });
    };

    let do_logout = move || {
        if require_login.get_untracked() == Some(false) {
            // Guest-capable instance: there is no account to sign out of,
            // and tearing down the guest connection here would strand the
            // user on a screen `current_view`'s gate below will never show
            // for this instance. Treat "Sign out" as "close the chat"
            // instead — the connection stays up in the background.
            chat_open.set(false);
            let _ = BrowserLocalStorage::set(CHAT_OPEN_STORAGE_KEY, &chat_open.get());
            return;
        }
        close_connection(&ws_context);
        SessionStorage::delete(TOKEN_STORAGE_KEY);
        SessionStorage::delete(EMAIL_STORAGE_KEY);
        SessionStorage::delete(EMBED_STORAGE_KEY);
        clear_stored_entries();
        clear_stored_chat_id();
        token.set(None);
        user_email.set(None);
        chat_id.set(None);
        pending_attach.set(None);
        entries.set(Vec::new());
        next_id.set(0);
        turn_index.set(HashMap::new());
        active_turn_id.set(None);
        clear_message_queue(&ws_context);
        pending_approval.set(None);
        pending_question.set(None);
        tool_grants.set(state::ToolGrants::default());
        split_stream_on_next_delta.set(false);
        composer_draft.set(String::new());
        chat_error.set(None);
        reconnect_attempt.set(0);
        reconnect_exhausted.set(false);
        connection_status.set(ConnectionStatus::Disconnected);
        token_streaming.set(false);
        sessions.set(Vec::new());
        sidebar_open.set(false);
        model_presets.set(Vec::new());
        model_preset.set("default".to_string());
        session_usage.set(None);
        skills.set(Vec::new());
        tools.set(Vec::new());
        close_main_view(&ws_context);
        mcp_changed.set(Vec::new());
        close_settings(&ws_context);
        user_role.set(None);
        startup_warnings.set(Vec::new());
        config_saved_notice.set(false);
        summary_popup.set(None);
        workspace_popup.set(None);
    };

    let do_send = move |outgoing: OutgoingMessage| {
        let Some(current_chat_id) = chat_id.get_untracked() else {
            chat_error.set(Some(
                "Not connected to the gateway yet — please wait a moment and try again."
                    .to_string(),
            ));
            return;
        };
        let OutgoingMessage { text, attachments } = outgoing;
        let turn_id = Uuid::new_v4().to_string();

        start_local_turn(
            &ws_context,
            turn_id.clone(),
            text.clone(),
            attachments.clone(),
            user_email.get_untracked(),
        );

        let media = build_media_payload(&attachments);
        send_client_envelope(
            ws_context,
            protocol::ClientEnvelope::message(current_chat_id, Some(turn_id), text, media),
            "Failed to encode the outgoing message.",
        );
    };

    // Send the oldest queued message now. Only call while idle. Without a chat
    // to send on, pause and keep the message rather than lose it in `do_send`.
    let send_next_queued = move || {
        if queued_messages.with_untracked(|queue| queue.is_empty()) {
            return;
        }
        if chat_id.get_untracked().is_none() {
            queue_paused.set(true);
            return;
        }
        let mut next = None;
        queued_messages.update(|queue| next = state::pop_next(queue));
        if let Some(message) = next {
            do_send(OutgoingMessage {
                text: message.text,
                attachments: message.attachments,
            });
        }
    };

    // Drain on the active turn's busy -> idle edge. `do_send` marks the chat
    // busy again, so exactly one queued message is sent per turn end.
    Effect::new(move |was_pending: Option<bool>| {
        let is_pending = active_turn_id.with(|turn| turn.is_some());
        if was_pending == Some(true) && !is_pending && !queue_paused.get_untracked() {
            send_next_queued();
        }
        is_pending
    });

    let on_queue_message = Callback::new(move |outgoing: OutgoingMessage| {
        let queued = state::QueuedMessage {
            id: Uuid::new_v4().to_string(),
            text: outgoing.text,
            attachments: outgoing.attachments,
        };
        let mut result = Ok(());
        queued_messages.update(|queue| {
            if queue.is_empty() {
                // A pause belongs to the messages it held, not the next ones.
                queue_paused.set(false);
            }
            result = state::enqueue(queue, queued);
        });
        result.is_ok()
    });
    let on_remove_queued = Callback::new(move |id: String| {
        queued_messages.update(|queue| {
            state::remove_queued(queue, &id);
        });
        if queued_messages.with_untracked(|queue| queue.is_empty()) {
            queue_paused.set(false);
        }
    });
    let on_resume_queue = Callback::new(move |()| {
        queue_paused.set(false);
        if active_turn_id.with_untracked(|turn| turn.is_none()) {
            send_next_queued();
        }
    });
    let on_clear_queue = Callback::new(move |()| clear_message_queue(&ws_context));

    let do_new_chat = move || start_new_chat(&ws_context);

    let do_retry = move || manual_retry(ws_context);

    let open_chat = move || {
        chat_open.set(true);
        let _ = BrowserLocalStorage::set(CHAT_OPEN_STORAGE_KEY, &chat_open.get());
        ensure_auth_config();
    };
    let close_chat = move || {
        if embed_mode {
            return;
        }
        chat_open.set(false);
        let _ = BrowserLocalStorage::set(CHAT_OPEN_STORAGE_KEY, &chat_open.get());
    };
    let toggle_expand = move || {
        if embed_mode {
            return;
        }
        expanded.update(|value| *value = !*value);
        let _ = BrowserLocalStorage::set(EXPANDED_STORAGE_KEY, &expanded.get());
    };
    let toggle_sidebar = move || {
        sidebar_open.update(|open| *open = !*open);
        let _ = BrowserLocalStorage::set(SIDEBAR_OPEN_STORAGE_KEY, &sidebar_open.get());
    };
    // The header button only *opens* the sidebar; collapsing goes through here.
    let close_sidebar = move || {
        sidebar_open.set(false);
        let _ = BrowserLocalStorage::set(SIDEBAR_OPEN_STORAGE_KEY, &sidebar_open.get());
    };
    let on_pin_session = move |id: String, pinned: bool| {
        request_pin(&ws_context, id, pinned);
    };
    let on_rename_session = move |id: String, title: String| {
        request_rename(&ws_context, id, title);
    };
    let show_workspace = page_is_localhost();
    let on_workspace_session = move |id: String| {
        request_workspace(&ws_context, id);
    };
    let on_close_workspace = move || {
        ws_context.workspace_popup.set(None);
    };
    let on_browse_workspace = move |path: String| {
        request_workspace_browse(&ws_context, path);
    };
    let on_save_workspace = move |folder: String, access_mode: String| {
        request_set_workspace_scope(&ws_context, folder, access_mode);
    };
    let on_default_workspace = move || {
        request_default_workspace_scope(&ws_context);
    };
    let on_summary_session = move |id: String| {
        request_summary(&ws_context, id);
    };
    let on_close_summary = move || {
        ws_context.summary_popup.set(None);
    };
    let on_fork_session = move |id: String| {
        request_fork(&ws_context, id, None);
    };
    let on_fork_reply = move |entry_id: u64| {
        let Some(current_chat_id) = chat_id.get_untracked() else {
            return;
        };
        let Some(before_user_index) =
            state::before_user_index_after_entry(&entries.get_untracked(), entry_id)
        else {
            return;
        };
        request_fork(&ws_context, current_chat_id, Some(before_user_index));
    };
    let on_delete_session = move |id: String| {
        request_delete(&ws_context, id);
    };
    let on_clear_session = move |id: String| {
        request_clear(&ws_context, id);
    };
    let on_select_session = move |selected_id: String| {
        attach_to_session(&ws_context, selected_id);
    };
    let on_abort_turn = move || request_abort_turn(&ws_context);
    let on_toggle_approval_call = move |call_id: String| {
        pending_approval.update(|pending| {
            if let Some(pending) = pending {
                pending.toggle_call(&call_id);
            }
        });
    };
    let on_answer_approval = move |approved_ids: Vec<String>| {
        request_tool_approval_response(&ws_context, approved_ids, None);
    };
    let on_grant_approval = move |approved_ids: Vec<String>, grant: protocol::ToolApprovalGrant| {
        request_tool_approval_response(&ws_context, approved_ids, Some(grant));
    };
    let on_revoke_tool_grants = move || request_revoke_tool_grants(&ws_context);
    let on_select_question_option = move |option_id: String| {
        request_question_response(&ws_context, Some(option_id), None);
    };
    let on_answer_question_free_text = move |free_text: String| {
        request_question_response(&ws_context, None, Some(free_text));
    };
    let on_chat_about_question = move || request_question_chat_about(&ws_context);
    let on_select_model_preset = move |name: String| request_set_model_preset(&ws_context, name);
    let on_select_agent_mode = move |name: String| request_set_agent_mode(&ws_context, name);
    let on_open_tools = move || request_tools_list(&ws_context);
    let on_open_mcps = move || open_mcp_view(&ws_context);
    let on_refresh_mcps = move || refresh_mcp_view(&ws_context);
    let on_open_subagents = move || open_subagents_view(&ws_context);
    let on_refresh_subagents = move || refresh_subagents_view(&ws_context);
    let on_open_settings = move || open_settings(&ws_context);
    let on_close_settings = move || close_settings(&ws_context);
    let on_open_config_file = move || open_config_file(&ws_context);
    let on_close_config_file = move || close_config_file(&ws_context);
    let on_save_config_file = move |content: String| request_save_config_file(&ws_context, content);
    let on_close_config_saved_notice = move || config_saved_notice.set(false);
    let settings_actions = SettingsActions {
        on_select_page: Callback::new(move |page| select_settings_page(&ws_context, page)),
        on_toggle: Callback::new(move |request| request_toggle_setting(&ws_context, request)),
        on_set_on_demand: Callback::new(move |change| request_set_on_demand(&ws_context, change)),
        on_refresh: Callback::new(move |()| refresh_settings_page(&ws_context)),
        on_save_config: Callback::new(move |change| request_set_tool_config(&ws_context, change)),
        on_save_mcp_config: Callback::new(move |change| {
            request_set_mcp_server_config(&ws_context, change)
        }),
        on_add_mcp_server: Callback::new(move |change| request_add_mcp_server(&ws_context, change)),
        on_add_model_preset: Callback::new(move |change| {
            request_add_model_preset(&ws_context, change)
        }),
        on_save_model_preset: Callback::new(move |change| {
            request_save_model_preset(&ws_context, change)
        }),
        on_delete_model_preset: Callback::new(move |name| {
            request_delete_model_preset(&ws_context, name)
        }),
        on_activate_model_preset: Callback::new(move |name| {
            request_activate_model_preset(&ws_context, name)
        }),
        on_add_provider: Callback::new(move |request| request_add_provider(&ws_context, request)),
        on_save_provider: Callback::new(move |change| request_save_provider(&ws_context, change)),
        on_forget_provider_key: Callback::new(move |name| {
            request_forget_provider_key(&ws_context, name)
        }),
        on_delete_provider: Callback::new(move |name| request_delete_provider(&ws_context, name)),
        on_list_provider_models: Callback::new(move |provider| {
            request_provider_models(&ws_context, provider)
        }),
        on_add_channel: Callback::new(move |change| request_add_channel(&ws_context, change)),
        on_save_channel: Callback::new(move |change| request_save_channel(&ws_context, change)),
        on_delete_channel: Callback::new(move |channel_type| {
            request_delete_channel(&ws_context, channel_type)
        }),
        on_save_memory_settings: Callback::new(move |change| {
            request_save_memory_settings(&ws_context, change)
        }),
        on_restart: Callback::new(move |()| request_restart(&ws_context)),
    };
    let on_change_mcp = move |(name, enabled, fields): McpChangeRequest| {
        request_set_mcp_preset(&ws_context, name, enabled, fields);
    };

    // A turn stays in flight across tool waits, even though those pauses
    // clear `streaming` on the current bubble so the next LLM round can
    // open a new one. Key the composer off `active_turn_id` rather than
    // any-entry-streaming, or Stop would flip back to a disabled Send
    // between rounds.
    let pending = Signal::derive(move || active_turn_id.get().is_some());

    // Which screen to show: chat for a session or guest-capable gateway,
    // `LoginForm` when login is required, and a loading indicator while the
    // auth-config fetch is still in flight (`require_login` is `None`). A
    // failed fetch resolves to `Some(true)` — the same fail-closed default
    // `do_logout` uses — so the loading state never outlives the request.
    let current_view = move || startup_view(token.get().is_some(), require_login.get());

    // `None` on a plain gateway's page: the sidebar keeps its "rust-bot" title.
    let bot_switcher = StoredValue::new(page_bot.map(|bot| bot_switcher_for(bot, token)));

    view! {
        <Show
            when=move || chat_open.get()
            fallback=move || view! { <ChatLauncher on_open=open_chat /> }
        >
            <Show
                when=move || current_view() == StartupView::Chat
                fallback=move || {
                    view! {
                        <Show
                            when=move || current_view() == StartupView::Login
                            fallback=|| view! { <ChatLoading /> }
                        >
                            <LoginForm
                                error=Signal::derive(move || login_error.get())
                                pending=Signal::derive(move || login_pending.get())
                                on_submit=do_login
                                on_minimize=close_chat
                            />
                        </Show>
                    }
                }
            >
                <ChatShell
                    entries=Signal::derive(move || entries.get())
                    pending=pending
                    error=Signal::derive(move || chat_error.get())
                    example_prompts=Signal::derive(move || example_prompts.get())
                    connection_status=Signal::derive(move || connection_status.get())
                    reconnect_exhausted=Signal::derive(move || reconnect_exhausted.get())
                    token_streaming=Signal::derive(move || token_streaming.get())
                    sessions=Signal::derive(move || sessions.get())
                    active_session_id=Signal::derive(move || chat_id.get())
                    sidebar_open=Signal::derive(move || sidebar_open.get())
                    user_email=Signal::derive(move || user_email.get())
                    bot_version=Signal::derive(move || bot_version.get())
                    user_role=Signal::derive(move || user_role.get())
                    startup_warnings=Signal::derive(move || {
                        visible_startup_warnings(
                            &startup_warnings.get(),
                            &dismissed_startup_warnings.get(),
                        )
                    })
                    on_dismiss_startup_warnings=Callback::new(move |shown: Vec<protocol::StartupWarning>| {
                        dismissed_startup_warnings
                            .update(|dismissed| *dismissed = dismiss_startup_warnings(dismissed, &shown));
                    })
                    draft=composer_draft
                    on_send=do_send
                    queued_messages=queued_messages
                    queue_paused=queue_paused
                    on_queue=on_queue_message
                    on_remove_queued=on_remove_queued
                    on_resume_queue=on_resume_queue
                    on_clear_queue=on_clear_queue
                    on_new_chat=do_new_chat
                    on_logout=do_logout
                    on_minimize=close_chat
                    on_retry=do_retry
                    expanded=Signal::derive(move || expanded.get())
                    on_toggle_expand=toggle_expand
                    on_toggle_sidebar=toggle_sidebar
                    on_close_sidebar=close_sidebar
                    on_select_session=on_select_session
                    on_pin_session=on_pin_session
                    on_rename_session=on_rename_session
                    show_workspace=show_workspace
                    workspace_popup=Signal::derive(move || workspace_popup.get())
                    on_workspace_session=on_workspace_session
                    on_close_workspace=on_close_workspace
                    on_browse_workspace=on_browse_workspace
                    on_save_workspace=on_save_workspace
                    on_default_workspace=on_default_workspace
                    on_summary_session=on_summary_session
                    summary_popup=Signal::derive(move || summary_popup.get())
                    on_close_summary=on_close_summary
                    on_fork_session=on_fork_session
                    on_fork_reply=on_fork_reply
                    on_delete_session=on_delete_session
                    on_clear_session=on_clear_session
                    on_abort_turn=on_abort_turn
                    stopping=Signal::derive(move || {
                        active_turn_id.get().is_some_and(|turn_id| {
                            !state::should_render_stream_text(
                                &turn_id,
                                stopping_turn_id.get().as_deref(),
                            )
                        })
                    })
                    background_agents=Signal::derive(move || background_agents.get())
                    working_on_results=Signal::derive(move || working_on_results.get())
                    background_hint=Signal::derive(move || background_hint.get())
                    pending_approval=Signal::derive(move || pending_approval.get())
                    on_toggle_approval_call=on_toggle_approval_call
                    on_answer_approval=on_answer_approval
                    on_grant_approval=on_grant_approval
                    tool_grants=Signal::derive(move || tool_grants.get())
                    on_revoke_tool_grants=on_revoke_tool_grants
                    pending_question=Signal::derive(move || pending_question.get())
                    on_select_question_option=on_select_question_option
                    on_answer_question_free_text=on_answer_question_free_text
                    on_chat_about_question=on_chat_about_question
                    model_presets=Signal::derive(move || model_presets.get())
                    selected_model_preset=Signal::derive(move || model_preset.get())
                    on_select_model_preset=on_select_model_preset
                    selected_agent_mode=Signal::derive(move || agent_mode.get())
                    on_select_agent_mode=on_select_agent_mode
                    session_usage=Signal::derive(move || session_usage.get())
                    skills=Signal::derive(move || skills.get())
                    tools=Signal::derive(move || tools.get())
                    on_open_tools=on_open_tools
                    show_mcps=token.get_untracked().is_some()
                    main_view=Signal::derive(move || main_view.get())
                    show_subagents=token.get_untracked().is_some()
                    subagent_agents=Signal::derive(move || subagent_agents.get())
                    spawn_tasks=Signal::derive(move || spawn_tasks.get())
                    subagents_acp_enabled=Signal::derive(move || subagents_acp_enabled.get())
                    subagents_loaded=Signal::derive(move || subagents_loaded.get())
                    on_open_subagents=on_open_subagents
                    on_refresh_subagents=on_refresh_subagents
                    mcp_presets=Signal::derive(move || mcp_presets.get())
                    mcp_custom=Signal::derive(move || mcp_custom.get())
                    mcp_loaded=Signal::derive(move || mcp_loaded.get())
                    mcp_can_modify=Signal::derive(move || mcp_can_modify.get())
                    mcp_busy=Signal::derive(move || mcp_busy.get())
                    mcp_row_error=Signal::derive(move || mcp_row_error.get())
                    mcp_changed=Signal::derive(move || mcp_changed.get())
                    on_open_mcps=on_open_mcps
                    on_refresh_mcps=on_refresh_mcps
                    on_change_mcp=on_change_mcp
                    show_settings=token.get_untracked().is_some()
                    is_admin=Signal::derive(move || protocol::is_admin_role(user_role.get().as_deref()))
                    settings_open=Signal::derive(move || settings_open.get())
                    settings_panel=settings_panel
                    settings_actions=settings_actions
                    config_file=Signal::derive(move || config_file.get())
                    config_saving=Signal::derive(move || config_saving.get())
                    config_error=Signal::derive(move || config_error.get())
                    config_saved_notice=Signal::derive(move || config_saved_notice.get())
                    on_open_settings=on_open_settings
                    on_close_settings=on_close_settings
                    on_open_config_file=on_open_config_file
                    on_close_config_file=on_close_config_file
                    on_save_config_file=on_save_config_file
                    on_close_config_saved_notice=on_close_config_saved_notice
                    show_logout=!embed_mode
                    show_minimize=!embed_mode
                    bot_switcher=bot_switcher.get_value()
                />
            </Show>
        </Show>
    }
}
