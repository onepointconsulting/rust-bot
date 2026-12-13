use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::{
    agent::agent_loop::AgentLoop, agent::memory::MemoryStore,
    agent::question_broker::QuestionBroker, agent::tool_approval::ToolApprovalBroker,
    bus::events::InboundMessage, channels::websocket::webui::transcript::WebUiTranscriptRecorder,
    config::paths::get_webui_dir, security::WebUIIngressPolicy,
    session::websocket_turns::WebsocketTurnRegistry,
};

/// Cancellable handle to a live [`AgentLoop`]'s in-flight work, wired into
/// [`GatewayServices`] by the process that actually owns an `AgentLoop`
/// (`cli::commands::run_gateway`) — `GatewayServices::default()`/`::new`
/// leave it unset, which is exactly what unit tests around the WebSocket
/// channel want: `delete_chat` still tombstones and unlinks the session
/// (see `SessionManager::delete_session`), it just has nothing to abort.
#[derive(Clone)]
pub struct SessionWorkCanceller {
    agent_loop: Arc<AgentLoop>,
}

impl SessionWorkCanceller {
    pub fn new(agent_loop: Arc<AgentLoop>) -> Self {
        Self { agent_loop }
    }

    /// Abort in-flight agent tasks and subagents for `channel:chat_id`,
    /// mirroring `/stop`'s cancellation body (see
    /// [`AgentLoop::abort_session`]). `msg` is a minimal, synthetic
    /// [`InboundMessage`] — there is no real inbound turn behind a
    /// `delete_chat` envelope, just a `channel`/`chat_id` to cancel.
    pub async fn abort(&self, channel: &str, chat_id: &str) {
        let msg = InboundMessage {
            channel: channel.to_string(),
            sender_id: String::new(),
            chat_id: chat_id.to_string(),
            content: String::new(),
            timestamp: chrono::Utc::now(),
            media: Vec::new(),
            metadata: std::collections::HashMap::new(),
            session_key_override: None,
            request_id: None,
        };
        self.agent_loop.abort_session(&msg).await;
    }
}

#[derive(Clone)]
pub struct GatewayServices {
    pub ingress: WebUIIngressPolicy,
    /// `Arc<Mutex<_>>`, not a bare value: `GatewayServices` itself is
    /// `Arc`-wrapped and shared (via `Arc::clone`) across every connection's
    /// `WsShared` snapshot, so only `&GatewayServices` is ever reachable
    /// through it. Without its own interior mutability, `turn_registry`'s
    /// `&mut self` methods (`start_turn`, `clear_turn_if_current`, ...) could
    /// never be called through that shared reference at all.
    pub turn_registry: Arc<Mutex<WebsocketTurnRegistry>>,
    /// Same `Arc<Mutex<_>>` reasoning as `turn_registry`: `WebUiTranscriptRecorder`'s
    /// `_turn_sequences` bookkeeping needs `&mut self` and must be reachable
    /// through every connection's shared clone.
    pub transcripts: Arc<Mutex<WebUiTranscriptRecorder>>,
    /// `None` until `run_gateway` injects it via [`Self::set_work_canceller`]
    /// — see [`SessionWorkCanceller`]'s doc comment.
    work_canceller: Arc<Mutex<Option<SessionWorkCanceller>>>,
    /// `None` unless `tools.confirmBeforeExecute` is on and `run_gateway`
    /// injected the broker via [`Self::set_tool_approvals`].
    tool_approvals: Arc<Mutex<Option<Arc<ToolApprovalBroker>>>>,
    /// `None` unless the `question` tool is enabled and `run_gateway`
    /// injected its broker via [`Self::set_question_broker`].
    question_broker: Arc<Mutex<Option<Arc<QuestionBroker>>>>,
    /// `None` until `run_gateway` injects the workspace memory store via
    /// [`Self::set_history_store`]; `delete_chat` purges the deleted chat's
    /// `history.jsonl` records through it.
    history_store: Arc<Mutex<Option<Arc<MemoryStore>>>>,
}

impl GatewayServices {
    /// Construct with an explicit transcripts directory. Tests should use
    /// this (with a tempdir) rather than `Default`, which resolves the real
    /// `get_webui_dir()`.
    pub fn new(webui_dir: PathBuf) -> Self {
        Self {
            ingress: WebUIIngressPolicy::default(),
            turn_registry: Arc::new(Mutex::new(WebsocketTurnRegistry::default())),
            transcripts: Arc::new(Mutex::new(WebUiTranscriptRecorder::new(webui_dir))),
            work_canceller: Arc::new(Mutex::new(None)),
            tool_approvals: Arc::new(Mutex::new(None)),
            question_broker: Arc::new(Mutex::new(None)),
            history_store: Arc::new(Mutex::new(None)),
        }
    }

    /// Inject the memory store whose `history.jsonl` `delete_chat` purges.
    /// Same "before `router()`" requirement as [`Self::set_work_canceller`].
    pub fn set_history_store(&self, store: Arc<MemoryStore>) {
        *self.history_store.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
    }

    /// The injected memory store, if any. `None` in test fixtures that build
    /// `GatewayServices` directly.
    pub fn history_store(&self) -> Option<Arc<MemoryStore>> {
        self.history_store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Inject the live [`AgentLoop`] this gateway's `delete_chat` handler
    /// should abort in-flight work through. Must run before
    /// `WebSocketChannel::router()` is called for the first time, since
    /// every connection's `WsShared` is a snapshot of this `Arc`-shared
    /// struct's *current* contents at upgrade time — see
    /// [`WebSocketChannel::shared`](crate::channels::websocket::runtime::WebSocketChannel).
    pub fn set_work_canceller(&self, canceller: SessionWorkCanceller) {
        *self
            .work_canceller
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(canceller);
    }

    /// The injected canceller, if any. `None` in every test fixture that
    /// builds `GatewayServices` directly (no real `AgentLoop` around).
    pub fn work_canceller(&self) -> Option<SessionWorkCanceller> {
        self.work_canceller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Remove the deleted session's records from `history.jsonl` through the injected store.
    ///
    /// Best-effort: an I/O failure is logged, never propagated (the session is already gone).
    /// Returns the number of records removed; `0` when no store was injected. Blocking file I/O —
    /// call from `spawn_blocking` in async contexts.
    pub fn purge_session_history(&self, session_key: &str) -> usize {
        let Some(store) = self.history_store() else {
            return 0;
        };
        match store.purge_session_history(session_key) {
            Ok(removed) => removed,
            Err(e) => {
                log::error!("Failed to purge history.jsonl for session {session_key}: {e}");
                0
            }
        }
    }

    /// Inject the broker that `tool_approval_response` envelopes resolve
    /// against. Same "before `router()`" requirement as
    /// [`Self::set_work_canceller`].
    pub fn set_tool_approvals(&self, broker: Arc<ToolApprovalBroker>) {
        *self
            .tool_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(broker);
    }

    pub fn tool_approvals(&self) -> Option<Arc<ToolApprovalBroker>> {
        self.tool_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Inject the broker that `question_response` envelopes resolve against.
    /// Same "before `router()`" requirement as [`Self::set_work_canceller`].
    pub fn set_question_broker(&self, broker: Arc<QuestionBroker>) {
        *self
            .question_broker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(broker);
    }

    pub fn question_broker(&self) -> Option<Arc<QuestionBroker>> {
        self.question_broker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Default for GatewayServices {
    fn default() -> Self {
        Self::new(get_webui_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services_with_store(tmp: &tempfile::TempDir) -> (GatewayServices, Arc<MemoryStore>) {
        let services = GatewayServices::new(tmp.path().join("webui"));
        let store = Arc::new(MemoryStore::new(tmp.path().join("workspace"), None));
        services.set_history_store(Arc::clone(&store));
        (services, store)
    }

    #[test]
    fn purge_session_history_without_injected_store_is_a_noop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let services = GatewayServices::new(tmp.path().join("webui"));

        assert_eq!(services.purge_session_history("websocket:chat-a"), 0);
    }

    #[test]
    fn purge_session_history_removes_only_the_deleted_sessions_records() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (services, store) = services_with_store(&tmp);
        store.append_history("summary a", Some("websocket:chat-a"));
        store.append_history("summary b", Some("websocket:chat-b"));

        assert_eq!(services.purge_session_history("websocket:chat-a"), 1);

        let remaining = store.read_unprocessed_history(0);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["content"], "summary b");
    }
}
