use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use tera::Context;

use crate::{
    agent::model_runtime::ModelRuntime,
    command::skill_command::{SKILL_INVOCATION_KEY, append_skill_invocation},
    config::paths::get_legacy_sessions_dir,
    providers::base::{LLMResponse, LLMUsage},
    runtime_context::{
        RUNTIME_CONTEXT_HISTORY_META, RUNTIME_CONTEXT_PREFIX_KEY, prepend_runtime_context,
        strip_leaked_runtime_context,
    },
    session::{
        GOAL_STATE_KEY, SESSION_PINNED_METADATA_KEY, SESSION_TITLE_METADATA_KEY,
        SESSION_TOKEN_USAGE_KEY, SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY,
        history_visibility::{is_hidden_history_message, is_visible_user_message},
        journal::JournalStore,
        journal_file::FileJournalStore,
        keys::{COMMAND_KEY, SESSION_LOADED_TOOLS_METADATA_KEY},
    },
    utils::fs::write_atomic,
    utils::helpers::{
        ensure_dir, find_legal_message_start, safe_filename, strip_think, truncate_text,
    },
    utils::prompt_templates::render_template,
};

/// Max stored title length in Unicode scalar values. Matches nanobot `TITLE_MAX_CHARS`.
const TITLE_MAX_CHARS: usize = 60;
/// Reasoning models count thinking tokens against this budget. 96 was enough
/// for a 3–8 word title from a non-reasoning model, but thinking-only replies
/// hit `finish_reason=length` with `content: None` and never persist a title.
/// 512 was still too small for models that reason by default even without a
/// `reasoning_effort` (e.g. Mistral's `mistral-large-latest` spent 511 of 512
/// tokens thinking). The cap only bounds the worst case: a title reply stops
/// early, so the extra headroom costs nothing for models that do not think.
const TITLE_GENERATION_MAX_TOKENS: usize = 4096;
const TITLE_INPUT_MAX_CHARS: usize = 1_000;

const FORK_VOLATILE_METADATA_KEYS: &[&str] = &[
    "goal_state",
    "pending_user_turn",
    "runtime_checkpoint",
    "thread_goal",
    "title",
    "title_user_edited",
];

/// In-memory conversation session record.
#[derive(Debug, Clone)]
pub struct Session {
    pub key: String,
    pub messages: Vec<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub metadata: HashMap<String, Value>,
    pub last_consolidated: usize,
}

/// Persistence backend for [`Session`] records.
///
/// [`SessionManager`] only talks to this trait, so the storage format (JSONL
/// files today, SQLite or anything else later) can be swapped by passing a
/// different implementation to [`SessionManager::with_store`]. Implementations
/// are stateless from the manager's point of view: caching and tombstoning of
/// deleted keys stay in the manager.
pub trait SessionStore: Send + Sync {
    /// Load the session stored under `key`, or `None` when it does not exist
    /// or cannot be read.
    fn load(&self, key: &str) -> Option<Session>;

    /// Durably persist `session`, replacing any previous version of that key.
    fn save(&self, session: &Session) -> std::io::Result<()>;

    /// Whether anything is persisted under `key`.
    fn exists(&self, key: &str) -> bool;

    /// Remove everything persisted under `key`. Idempotent: deleting a key
    /// that is not stored is `Ok(())`.
    fn delete_session(&self, key: &str) -> std::io::Result<()>;

    /// Summaries of all stored sessions (`key`, `created_at`, `updated_at`,
    /// `path`, `title`, `owner_client_id`, `has_summary`), most recently
    /// updated first.
    fn list_sessions(&self) -> Vec<Value>;

    /// Read-only snapshot of a stored session that preserves raw timestamp
    /// strings. Implementations should attempt best-effort recovery of
    /// corrupt data before returning `None`.
    fn read_session_payload(&self, key: &str) -> Option<SessionPayload>;

    /// Append `messages` to the long-term archive of `key`.
    ///
    /// The archive holds messages that were already consolidated and therefore
    /// dropped from the live [`Session::messages`]; it is append-only and
    /// ordered oldest first, so no raw conversation history is ever lost.
    fn append_archive(&self, key: &str, messages: &[Value]) -> std::io::Result<()>;

    /// Every archived message of `key`, oldest first (empty when none).
    fn load_archive(&self, key: &str) -> Vec<Value>;

    /// Remove the archive of `key`. Idempotent.
    fn delete_archive(&self, key: &str) -> std::io::Result<()>;

    /// Where this store keeps the durability run journals.
    ///
    /// The journal is part of what a store persists for a session: a store
    /// backed by a database keeps its journals there too, so one backend holds
    /// everything. [`Self::delete_session`] must remove the session's journal.
    fn journal_store(&self) -> Arc<dyn JournalStore>;
}

/// [`SessionStore`] that keeps one JSONL file per session: a metadata line
/// followed by one line per message.
pub struct JSONLSessionStore {
    sessions_dir: PathBuf,
    legacy_sessions_dir: PathBuf,
    journals: Arc<FileJournalStore>,
}

impl JSONLSessionStore {
    /// Create a store reading and writing `<sessions_dir>/<safe key>.jsonl`.
    /// `legacy_sessions_dir` is only consulted by [`SessionStore::exists`]
    /// and [`SessionStore::delete_session`] so old files are not left behind.
    pub fn new(sessions_dir: PathBuf, legacy_sessions_dir: PathBuf) -> Self {
        Self {
            journals: FileJournalStore::shared(sessions_dir.clone()),
            sessions_dir,
            legacy_sessions_dir,
        }
    }

    /// File path of the session identified by `key`.
    pub fn session_path(&self, key: &str) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.jsonl", safe_filename(key)))
    }

    /// File path of the consolidated-message archive of `key`.
    ///
    /// Deliberately not `*.jsonl`: [`SessionStore::list_sessions`] scans for
    /// that extension and must not report an archive as a session.
    pub fn archive_path(&self, key: &str) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.archive", safe_filename(key)))
    }

    /// File path the session identified by `key` used before the workspace layout.
    fn legacy_session_path(&self, key: &str) -> PathBuf {
        self.legacy_sessions_dir
            .join(format!("{}.jsonl", safe_filename(key)))
    }

    /// Strict read of `path` into a [`SessionPayload`]; any malformed line is an error.
    fn try_read_session_payload(&self, key: &str, path: &Path) -> Result<SessionPayload, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let reader = BufReader::new(file);

        let mut messages: Vec<HashMap<String, Value>> = Vec::new();
        let mut metadata: HashMap<String, Value> = HashMap::new();
        let mut created_at: Option<String> = None;
        let mut updated_at: Option<String> = None;
        let mut stored_key: Option<String> = None;

        for line_result in reader.lines() {
            let line = line_result.map_err(|e| e.to_string())?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let raw_data: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
            let data = value_as_object_map(raw_data)?;

            if data.get("_type").and_then(|v| v.as_str()) == Some("metadata") {
                metadata = match data.get("metadata") {
                    Some(Value::Object(map)) => {
                        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    }
                    _ => HashMap::new(),
                };
                created_at = data
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                updated_at = data
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                stored_key = data
                    .get("key")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            } else {
                messages.push(data);
            }
        }

        Ok(SessionPayload {
            key: stored_key.unwrap_or_else(|| key.to_string()),
            created_at,
            updated_at,
            metadata,
            messages,
        })
    }

    /// Best-effort recovery from a corrupt JSONL session file (nanobot's
    /// `SessionManager.repair`). Skips bad lines instead of failing the read.
    fn repair(&self, key: &str, path: &Path) -> Option<Session> {
        if !path.exists() {
            return None;
        }

        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("Repair failed for session {}: {}", key, e);
                return None;
            }
        };

        let mut messages: Vec<Value> = Vec::new();
        let mut metadata: HashMap<String, Value> = HashMap::new();
        let mut created_at: Option<DateTime<Utc>> = None;
        let mut updated_at: Option<DateTime<Utc>> = None;
        let mut last_consolidated: usize = 0;
        let mut skipped = 0usize;

        let reader = BufReader::new(file);
        for line_result in reader.lines() {
            let line = match line_result {
                Ok(l) => l,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let raw_data: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let Some(data) = raw_data.as_object() else {
                skipped += 1;
                continue;
            };

            if data.get("_type").and_then(|v| v.as_str()) == Some("metadata") {
                metadata = match data.get("metadata") {
                    Some(Value::Object(map)) => {
                        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    }
                    _ => HashMap::new(),
                };
                if let Some(s) = data
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    created_at = parse_session_timestamp(s);
                }
                if let Some(s) = data
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    updated_at = parse_session_timestamp(s);
                }
                if let Some(v) = data.get("last_consolidated") {
                    last_consolidated = json_value_as_last_consolidated(v);
                }
            } else {
                messages.push(Value::Object(data.clone()));
            }
        }

        if skipped > 0 {
            log::warn!("Skipped {} corrupt lines in session {}", skipped, key);
        }
        if messages.is_empty() && metadata.is_empty() {
            return None;
        }

        Some(Session {
            key: key.to_string(),
            messages,
            created_at: created_at.unwrap_or_else(Utc::now),
            updated_at: updated_at.unwrap_or_else(Utc::now),
            metadata,
            last_consolidated,
        })
    }
}

impl SessionStore for JSONLSessionStore {
    fn load(&self, key: &str) -> Option<Session> {
        let path = self.session_path(key);
        if !path.exists() {
            return None;
        }

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("Failed to open session file {}: {}", path.display(), e);
                return None;
            }
        };

        let mut messages: Vec<Value> = Vec::new();
        let mut metadata: HashMap<String, Value> = HashMap::new();
        let mut created_at = Utc::now();
        let mut updated_at = Utc::now();
        let mut last_consolidated: usize = 0;

        let reader = BufReader::new(file);
        for line_result in reader.lines() {
            let line = match line_result {
                Ok(l) => l,
                Err(e) => {
                    log::warn!("Failed reading session {} line: {}", key, e);
                    continue;
                }
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let data: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("Skipping invalid JSON in session {}: {}", key, e);
                    continue;
                }
            };
            if data.get("_type").and_then(Value::as_str) == Some("metadata") {
                let metadata_data = data.get("metadata").cloned().unwrap_or(Value::Null);
                if let Some(meta_obj) = metadata_data.as_object() {
                    for (meta_key, value) in meta_obj.iter() {
                        metadata.insert(meta_key.clone(), value.clone());
                    }
                } else if !metadata_data.is_null() {
                    log::warn!(
                        "Session {} metadata line has non-object metadata field; skipping merge",
                        key
                    );
                }
                if let Some(parsed) = data
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_session_timestamp)
                {
                    created_at = parsed;
                }
                if let Some(parsed) = data
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(parse_session_timestamp)
                {
                    updated_at = parsed;
                }
                if let Some(v) = data.get("last_consolidated") {
                    last_consolidated = json_value_as_last_consolidated(v);
                }
            } else {
                messages.push(data);
            }
        }

        Some(Session {
            key: key.to_string(),
            messages,
            created_at,
            updated_at,
            metadata,
            last_consolidated,
        })
    }

    /// Writes a single metadata line followed by one line per message.
    fn save(&self, session: &Session) -> std::io::Result<()> {
        let path = self.session_path(&session.key);
        log::info!("Saving session to {}", path.display());

        let metadata_line = json!({
            "_type": "metadata",
            "key": session.key,
            "created_at": session.created_at.to_rfc3339(),
            "updated_at": session.updated_at.to_rfc3339(),
            "metadata": session.metadata,
            "last_consolidated": session.last_consolidated,
        });
        let mut contents = Vec::new();
        writeln!(contents, "{}", serde_json::to_string(&metadata_line)?)?;
        for msg in &session.messages {
            writeln!(contents, "{}", serde_json::to_string(msg)?)?;
        }
        // Atomic: a crash or kill mid-save must not truncate the whole conversation.
        write_atomic(&path, &contents)?;
        Ok(())
    }

    fn exists(&self, key: &str) -> bool {
        self.session_path(key).exists() || self.legacy_session_path(key).exists()
    }

    /// Unlinks the current file and, if present, the legacy one.
    fn delete_session(&self, key: &str) -> std::io::Result<()> {
        for candidate in [self.session_path(key), self.legacy_session_path(key)] {
            remove_file_if_present(&candidate)?;
        }
        self.delete_archive(key)?;
        self.journals.delete(key)
    }

    /// Appends one JSON line per message to the archive file, creating it on first use.
    fn append_archive(&self, key: &str, messages: &[Value]) -> std::io::Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let mut contents = Vec::new();
        for msg in messages {
            writeln!(contents, "{}", serde_json::to_string(msg)?)?;
        }
        let path = self.archive_path(key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(&contents)
    }

    /// Reads the archive file; unparsable lines are skipped with a warning.
    fn load_archive(&self, key: &str) -> Vec<Value> {
        let Ok(file) = File::open(self.archive_path(key)) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| match serde_json::from_str::<Value>(&line) {
                Ok(value) => Some(value),
                Err(e) => {
                    log::warn!("Skipping corrupt archive line for session {key}: {e}");
                    None
                }
            })
            .collect()
    }

    fn delete_archive(&self, key: &str) -> std::io::Result<()> {
        remove_file_if_present(&self.archive_path(key))
    }

    fn journal_store(&self) -> Arc<dyn JournalStore> {
        self.journals.clone()
    }

    /// Reads only the first (metadata) line of every `*.jsonl` file.
    fn list_sessions(&self) -> Vec<Value> {
        let mut sessions = Vec::new();
        let entries = match fs::read_dir(&self.sessions_dir) {
            Ok(e) => e,
            Err(e) => {
                log::warn!("Failed to list sessions dir: {}", e);
                return sessions;
            }
        };
        for path in entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        {
            if let Ok(file) = File::open(&path) {
                let reader = BufReader::new(file);
                if let Some(line_result) = reader.lines().next()
                    && let Ok(line) = line_result
                    && let Ok(metadata) = serde_json::from_str::<Value>(&line)
                    && let Some(metadata_type) = metadata.get("_type")
                    && let Some(metadata_type_str) = metadata_type.as_str()
                    && metadata_type_str == "metadata"
                    && let Some(key) = metadata
                        .get("key")
                        .and_then(|v| v.as_str())
                        .filter(|k| !k.is_empty())
                {
                    sessions.push(json!({
                        "key": key,
                        "created_at": metadata.get("created_at").and_then(|v| v.as_str()).unwrap_or(""),
                        "updated_at": metadata.get("updated_at").and_then(|v| v.as_str()).unwrap_or(""),
                        "path": path.display().to_string(),
                        "title": listed_session_title(&metadata),
                        "owner_client_id": listed_session_owner_client_id(&metadata),
                        "has_summary": listed_session_has_summary(&metadata),
                        "pinned": listed_session_is_pinned(&metadata),
                    }));
                }
            }
        }
        sessions.sort_by(|a, b| {
            let a_ts = a.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
            let b_ts = b.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
            b_ts.cmp(a_ts)
        });
        sessions
    }

    /// Does not migrate legacy paths; on corrupt input falls back to [`Self::repair`].
    fn read_session_payload(&self, key: &str) -> Option<SessionPayload> {
        let path = self.session_path(key);
        if !path.exists() {
            return None;
        }

        match self.try_read_session_payload(key, &path) {
            Ok(payload) => Some(payload),
            Err(e) => {
                log::warn!("Failed to read session {}: {}", key, e);
                let repaired = self.repair(key, &path)?;
                log::info!("Recovered read-only session view {} from corrupt file", key);
                Some(session_payload(&repaired))
            }
        }
    }
}

/// Build a [`SessionPayload`] from an in-memory [`Session`].
fn session_payload(session: &Session) -> SessionPayload {
    let messages = session
        .messages
        .iter()
        .filter_map(|msg| match msg {
            Value::Object(map) => Some(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            _ => None,
        })
        .collect();
    SessionPayload {
        key: session.key.clone(),
        created_at: Some(session.created_at.to_rfc3339()),
        updated_at: Some(session.updated_at.to_rfc3339()),
        metadata: session.metadata.clone(),
        messages,
    }
}

impl Session {
    pub fn new(key: String) -> Self {
        Self {
            key,
            messages: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            metadata: HashMap::new(),
            last_consolidated: 0,
        }
    }

    /// Append a chat-style message (`role`, `content`, RFC3339 `timestamp`) and bump `updated_at`.
    ///
    /// `extras` is merged **after** the base fields—same semantics as Python `**kwargs`:
    /// duplicate keys in `extras` override `role`, `content`, and `timestamp`.
    pub fn add_message(
        &mut self,
        role: impl Into<String>,
        content: impl Into<String>,
        extras: Map<String, Value>,
    ) {
        let mut msg = Map::new();
        msg.insert("role".into(), Value::String(role.into()));
        msg.insert("content".into(), Value::String(content.into()));
        msg.insert("timestamp".into(), Value::String(Utc::now().to_rfc3339()));
        msg.extend(extras);

        self.messages.push(Value::Object(msg));
        self.updated_at = Utc::now();
    }

    /// Recent messages for prompting, from `last_consolidated` onward (trimmed and normalized).
    /// Messages tagged with [`COMMAND_KEY`] are omitted.
    ///
    /// * `max_messages` — keep at most this many messages from the **end** of that window before
    ///   user-turn alignment. `None` means 500. **`Some(0)` is treated like `None`** (also 500): a
    ///   literal `0` here used to keep zero rows and surprise callers that expected “default” or
    ///   “unlimited”.
    pub fn get_history(&self, max_messages: Option<usize>) -> Vec<Value> {
        const DEFAULT_CAP: usize = 500;
        let max_messages = match max_messages {
            None | Some(0) => DEFAULT_CAP,
            Some(n) => n,
        };
        let unconsolidated =
            self.messages[(self.last_consolidated).min(self.messages.len())..].to_vec();
        let mut sliced = if unconsolidated.len() > max_messages {
            unconsolidated[unconsolidated.len() - max_messages..].to_vec()
        } else {
            unconsolidated
        };

        // Avoid starting mid-turn when possible.
        for i in 0..sliced.len() {
            if let Some(role) = sliced[i].get("role").and_then(|v| v.as_str())
                && role == "user"
            {
                sliced = sliced[i..].to_vec();
                break;
            }
        }

        let mut out: Vec<Value> = Vec::new();
        for message in sliced {
            if message.get(COMMAND_KEY).is_some() {
                continue;
            }
            let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let mut content = message
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // A reply that copied injected runtime context must not teach the
            // model to keep doing so (or to invent results in that format).
            if role == "assistant" {
                content = strip_leaked_runtime_context(content);
            }
            let content = Self::replayed_content(&message, role, content);
            let mut entry = json!({
                "role": role,
                "content": content,
                "timestamp": message.get("timestamp").and_then(|v| v.as_str()).unwrap_or(""),
            });
            // `thinking_blocks` carries signed / encrypted reasoning (Anthropic thinking,
            // OpenAI Responses replay log) so it survives into later user turns.
            for key in [
                "tool_calls",
                "tool_call_id",
                "name",
                "reasoning_content",
                "thinking_blocks",
            ] {
                if message.get(key).is_some() {
                    entry[key] = message.get(key).unwrap().clone();
                }
            }
            out.push(entry);
        }
        out
    }

    /// The `content` a history message is replayed with: a user message whose
    /// runtime-context prefix `save_turn` stored under
    /// [`RUNTIME_CONTEXT_PREFIX_KEY`] gets it back in front, so the model sees
    /// exactly the text it was sent (signed thinking blocks after it stay valid
    /// and the prompt cache stays warm). Every other message is replayed as is.
    fn replayed_content(message: &Value, role: &str, content: &str) -> String {
        match message
            .get(RUNTIME_CONTEXT_PREFIX_KEY)
            .and_then(Value::as_str)
        {
            Some(runtime_context)
                if role == "user" && message.get("content").is_some_and(Value::is_string) =>
            {
                let with_prefix = prepend_runtime_context(runtime_context, content);
                match message.get(SKILL_INVOCATION_KEY).and_then(Value::as_str) {
                    Some(skill_block) => append_skill_invocation(&with_prefix, skill_block),
                    None => with_prefix,
                }
            }
            _ => content.to_string(),
        }
    }

    /// Number of leading messages that are already consolidated, clamped to the
    /// message count (a persisted cursor can outlive a shortened history).
    pub fn consolidated_len(&self) -> usize {
        self.last_consolidated.min(self.messages.len())
    }

    /// Remove the consolidated prefix from memory and return it, leaving only
    /// the live tail with `last_consolidated == 0`.
    ///
    /// Callers must persist the returned messages (see
    /// [`SessionStore::append_archive`]) before the session is saved, or they
    /// are lost. The prompt window ([`Self::get_history`]) is unaffected
    /// because it already starts at the cursor.
    pub fn take_consolidated_prefix(&mut self) -> Vec<Value> {
        let prefix_len = self.consolidated_len();
        self.last_consolidated = 0;
        self.messages.drain(..prefix_len).collect()
    }

    /// Clears conversation messages and resets consolidation cursor.
    ///
    /// Also drops conversation-scoped metadata that would be wrong on an
    /// empty transcript: [`GOAL_STATE_KEY`] (would keep injecting the old
    /// objective into later turns), [`SESSION_TOKEN_USAGE_KEY`] (lifetime
    /// totals for the conversation that was just wiped),
    /// [`SessionManager::LAST_SUMMARY_KEY`] (summarizes the wiped history) and
    /// [`SESSION_LOADED_TOOLS_METADATA_KEY`] (the history that used those tools is gone).
    /// Other metadata (workspace scope, owner, title, model preset, …) is
    /// left alone.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.last_consolidated = 0;
        self.metadata.remove(GOAL_STATE_KEY);
        self.metadata.remove(SESSION_TOKEN_USAGE_KEY);
        self.metadata.remove(SessionManager::LAST_SUMMARY_KEY);
        self.metadata.remove(SESSION_LOADED_TOOLS_METADATA_KEY);
        self.updated_at = Utc::now();
    }

    /// Keep a legal recent suffix, mirroring `get_history`'s boundary rules.
    ///
    /// Ports nanobot's `Session.retain_recent_legal_suffix`, `extend_to_user`
    /// included:
    /// - `true` — search backward, with no distance limit, for the nearest
    ///   earlier user turn so the cutoff never lands mid-turn. Used for
    ///   idle-session compaction probes, where losing the visible-suffix
    ///   anchor would corrupt the summary boundary.
    /// - `false` — enforce a hard cap of `max_messages`: no unbounded
    ///   backward search. If the capped tail turns out to contain no user
    ///   turn at all, fall back to anchoring on the *last* user turn
    ///   anywhere in the session and take a forward-capped window from
    ///   there, so the retained slice is never headless.
    pub fn retain_recent_legal_suffix(&mut self, max_messages: usize, extend_to_user: bool) {
        if max_messages == 0 {
            self.clear();
            return;
        }
        if self.messages.len() <= max_messages {
            return;
        }

        let before_lc = self.last_consolidated;
        let is_user = |m: &Value| m.get("role").and_then(|v| v.as_str()) == Some("user");

        let mut start_idx = self.messages.len() - max_messages;
        let mut end_idx = self.messages.len();

        if extend_to_user {
            // Search backward from start_idx to 0 inclusive; if no user turn
            // exists in that whole range, fall back to the original cut
            // point rather than walking all the way to the front.
            let original_start = start_idx;
            start_idx = (0..=original_start)
                .rev()
                .find(|&i| is_user(&self.messages[i]))
                .unwrap_or(original_start);
        }

        // Prefer starting at a user turn already inside the retained window.
        match self.messages[start_idx..end_idx].iter().position(is_user) {
            Some(offset) => start_idx += offset,
            None if !extend_to_user => {
                // No user turn anywhere in the capped tail: anchor on the
                // latest user turn in the whole session and take a
                // forward-capped window from there.
                if let Some(latest_user) = self.messages[..start_idx].iter().rposition(is_user) {
                    start_idx = latest_user;
                    end_idx = (latest_user + max_messages).min(self.messages.len());
                }
            }
            None => {}
        }

        start_idx += find_legal_message_start(&self.messages[start_idx..end_idx]);

        // Hard-cap guarantee unless the caller requested user-turn extension.
        if !extend_to_user && end_idx - start_idx > max_messages {
            start_idx = end_idx - max_messages;
            start_idx += find_legal_message_start(&self.messages[start_idx..end_idx]);
        }

        self.last_consolidated = before_lc.min(end_idx).saturating_sub(start_idx);
        self.messages = self.messages[start_idx..end_idx].to_vec();
        self.updated_at = Utc::now();
    }

    /// Deferred tools loaded by `tool_search` in this session, in load order. Entries
    /// that are not strings are skipped.
    pub fn loaded_tools(&self) -> Vec<String> {
        self.metadata
            .get(SESSION_LOADED_TOOLS_METADATA_KEY)
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Add `names` to [`Self::loaded_tools`], keeping the existing order and appending
    /// new names in the given order. Nothing is removed: a name the current turn could
    /// not see (hidden by the mode, server not connected) stays for later turns.
    /// Returns whether the list changed.
    pub fn record_loaded_tools(&mut self, names: &[String]) -> bool {
        let mut loaded = self.loaded_tools();
        let before = loaded.len();
        for name in names {
            if !loaded.contains(name) {
                loaded.push(name.clone());
            }
        }
        if loaded.len() == before {
            return false;
        }
        self.metadata.insert(
            SESSION_LOADED_TOOLS_METADATA_KEY.to_string(),
            Value::Array(loaded.into_iter().map(Value::String).collect()),
        );
        true
    }

    /// Accumulated LLM usage for this session, if any has been recorded.
    pub fn usage(&self) -> Option<LLMUsage> {
        let value = self.metadata.get(SESSION_TOKEN_USAGE_KEY)?;
        serde_json::from_value(value.clone()).ok()
    }

    /// Add one run's usage into the session lifetime totals and persist the blob
    /// on [`Self::metadata`]. No-ops when `usage` is empty so missing provider
    /// stats do not wipe a known total.
    pub fn update_usage(&mut self, usage: LLMUsage) {
        if usage == LLMUsage::new() {
            return;
        }
        let mut accumulated = self.usage().unwrap_or_default();
        accumulated.add(&usage);
        match serde_json::to_value(accumulated) {
            Ok(value) => {
                self.metadata
                    .insert(SESSION_TOKEN_USAGE_KEY.to_string(), value);
                self.updated_at = Utc::now();
            }
            Err(e) => log::error!("Failed to serialize session token usage: {e}"),
        }
    }
}

/// Read-only session snapshot (nanobot's `SessionPayload` TypedDict).
#[derive(Debug, Clone)]
pub struct SessionPayload {
    pub key: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub metadata: HashMap<String, Value>,
    pub messages: Vec<HashMap<String, Value>>,
}

fn value_as_object_map(value: Value) -> Result<HashMap<String, Value>, String> {
    match value {
        Value::Object(map) => Ok(map.into_iter().collect()),
        _ => Err("session records must be JSON objects".to_string()),
    }
}

/// Remove `path`; a file that is already gone counts as success.
fn remove_file_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn json_value_as_last_consolidated(v: &Value) -> usize {
    v.as_u64()
        .map(|u| u as usize)
        .or_else(|| v.as_i64().map(|i| i.max(0) as usize))
        .unwrap_or(0)
}

/// True for persisted image placeholders (`[image]` or `[image: path]`).
fn is_image_placeholder(text: &str) -> bool {
    let text = text.trim();
    text == "[image]" || (text.starts_with("[image:") && text.ends_with(']'))
}

/// Plain-string content, or text blocks with image placeholders stripped.
fn title_message_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                let text = text.trim();
                if text.is_empty() || is_image_placeholder(text) {
                    continue;
                }
                parts.push(text);
            }
            parts.join(" ")
        }
        _ => String::new(),
    }
}

fn title_inputs(session: &Session) -> (String, String) {
    let mut user_text = String::new();
    let mut assistant_text = String::new();
    for message in &session.messages {
        if message.get(COMMAND_KEY) == Some(&Value::Bool(true)) {
            continue;
        }
        if is_hidden_history_message(message) {
            continue;
        }
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(raw) = message.get("content") else {
            continue;
        };
        let content = title_message_text(raw);
        if content.trim().is_empty() {
            continue;
        }
        let content = strip_think(&content);
        if content.is_empty() {
            continue;
        }
        if role == "user" && user_text.is_empty() {
            user_text = content;
        } else if role == "assistant" && assistant_text.is_empty() {
            assistant_text = content;
        }
        if !user_text.is_empty() && !assistant_text.is_empty() {
            break;
        }
    }
    (user_text, assistant_text)
}

fn title_generation_prompt(
    user_text: &str,
    assistant_text: &str,
) -> Result<(String, String), String> {
    let user_text = truncate_text(user_text, TITLE_INPUT_MAX_CHARS);
    let assistant_text = if assistant_text.is_empty() {
        String::new()
    } else {
        truncate_text(assistant_text, TITLE_INPUT_MAX_CHARS)
    };
    let mut system_ctx = Context::new();
    system_ctx.insert("part", "system");
    let system = render_template("history/title_generation.md", &system_ctx, true)?;

    let mut user_ctx = Context::new();
    user_ctx.insert("part", "user");
    user_ctx.insert("user", &user_text);
    user_ctx.insert("assistant", &assistant_text);
    let user = render_template("history/title_generation.md", &user_ctx, true)?;
    Ok((system, user))
}

/// Failure from [`SessionManager::rename_session`].
#[derive(Debug)]
pub enum RenameSessionError {
    /// No session file (and nothing in cache) for this key.
    NotFound,
    /// The title was written in memory but could not be flushed to disk.
    Save(std::io::Error),
}

/// Failure from [`SessionManager::delete_session`].
#[derive(Debug)]
pub enum DeleteSessionError {
    /// No session file (and nothing in cache) for this key.
    NotFound,
    /// The session file exists but could not be removed from disk.
    Io(std::io::Error),
}

#[derive(Debug)]
pub enum ForkSessionError {
    /// No session file (and nothing in cache) for this key.
    NotFound,
    /// `before_user_index` is past the source session's user-message count.
    InvalidIndex,
    /// The session file exists but could not be read or written.
    Io(std::io::Error),
}

pub struct SessionManager {
    pub workspace: PathBuf,
    pub sessions_dir: PathBuf,
    pub legacy_sessions_dir: PathBuf,
    /// Persistence backend; the manager never touches the storage format directly.
    store: Box<dyn SessionStore>,
    cache: HashMap<String, Session>,
    /// Keys tombstoned by [`Self::delete_session`], for the lifetime of this
    /// process. Not persisted anywhere — if the process restarts, a deleted
    /// key simply has no file left to reload, which is enough on its own.
    /// While the process is alive, this is what stops a write that raced
    /// past the delete (title generation, consolidation, workspace-scope
    /// persistence — anything that cloned the session, dropped this mutex,
    /// then calls back into [`Self::save`] or [`Self::get_or_create_session`]
    /// after the delete already ran) from recreating the file or resurrecting
    /// the key in the cache.
    deleted: HashSet<String>,
    session_eviction_threshold_hours: u32,
    session_eviction_cron_interval_hours: u32,
}

impl SessionManager {
    pub const LAST_SUMMARY_KEY: &str = "_last_summary";
    pub const LAST_ACTIVE_KEY: &str = "last_active";

    /// Create a manager using the config default eviction settings.
    /// Prefer [`Self::from_agents_config`] when the values come from `AgentsConfig`.
    pub fn with_default_eviction_threshold(workspace: PathBuf) -> Self {
        Self::new(
            workspace,
            crate::config::schema::default_agent_session_eviction_threshold_hours(),
            crate::config::schema::default_agent_session_eviction_cron_interval_hours(),
        )
    }

    /// Create a manager whose eviction settings match `AgentsConfig`.
    pub fn from_agents_config(
        workspace: PathBuf,
        agents: &crate::config::schema::AgentsConfig,
    ) -> Self {
        Self::new(
            workspace,
            agents.session_eviction_threshold_hours,
            agents.session_eviction_cron_interval_hours,
        )
    }

    pub fn new(
        workspace: PathBuf,
        session_eviction_threshold_hours: u32,
        session_eviction_cron_interval_hours: u32,
    ) -> Self {
        let sessions_dir = ensure_dir(workspace.join("sessions"));
        let legacy_sessions_dir = get_legacy_sessions_dir();
        let store = JSONLSessionStore::new(sessions_dir, legacy_sessions_dir);
        Self::with_store(
            workspace,
            Box::new(store),
            session_eviction_threshold_hours,
            session_eviction_cron_interval_hours,
        )
    }

    /// Create a manager persisting through `store` instead of the default
    /// [`JSONLSessionStore`]. `sessions_dir` / `legacy_sessions_dir` still
    /// point at the workspace's JSONL layout, which other components read.
    pub fn with_store(
        workspace: PathBuf,
        store: Box<dyn SessionStore>,
        session_eviction_threshold_hours: u32,
        session_eviction_cron_interval_hours: u32,
    ) -> Self {
        Self {
            sessions_dir: ensure_dir(workspace.join("sessions")),
            legacy_sessions_dir: get_legacy_sessions_dir(),
            workspace,
            store,
            cache: HashMap::new(),
            deleted: HashSet::new(),
            session_eviction_threshold_hours,
            session_eviction_cron_interval_hours,
        }
    }

    /// Hours without use after which a session is dropped from the in-memory cache.
    pub fn session_eviction_threshold_hours(&self) -> u32 {
        self.session_eviction_threshold_hours
    }

    /// Hours between cache-cleanup cron ticks. `0` disables the job.
    pub fn session_eviction_cron_interval_hours(&self) -> u32 {
        self.session_eviction_cron_interval_hours
    }

    /// Existing session from cache or disk. Does not create a session and does
    /// not insert a disk load into the cache — that is [`Self::get_or_create_session`].
    pub(crate) fn get_session_internal(&self, session_key: &str) -> Option<Session> {
        if let Some(session) = self.cache.get(session_key) {
            return Some(session.clone());
        }
        self.load(session_key)
    }

    /// Like [`Self::get_session_internal`], but with the archived (already
    /// consolidated) messages prepended so the result is the whole
    /// conversation, and `last_consolidated` shifted to match. For display and
    /// export only: the in-memory session intentionally holds just the live tail.
    pub(crate) fn get_session_with_archive(&self, session_key: &str) -> Option<Session> {
        let mut session = self.get_session_internal(session_key)?;
        let mut messages = self.store.load_archive(session_key);
        session.last_consolidated += messages.len();
        messages.append(&mut session.messages);
        session.messages = messages;
        Some(session)
    }

    /// Get an existing session or create a new one.
    ///
    /// Cache first; on a miss, load from disk or insert a fresh session.
    ///
    /// A tombstoned key (see [`Self::deleted`]) never reloads from disk —
    /// there may be nothing left to reload anyway, but more importantly a
    /// caller that raced past the delete must not resurrect it. It gets a
    /// fresh in-memory placeholder instead, which [`Self::save`] silently
    /// refuses to flush.
    pub fn get_or_create_session(&mut self, key: &str) -> &mut Session {
        if self.deleted.contains(key) {
            self.cache
                .entry(key.to_string())
                .or_insert_with(|| Session::new(key.to_string()));
            return self.cache.get_mut(key).expect("session is in cache");
        }
        if !self.cache.contains_key(key) {
            let session = self
                .load(key)
                .unwrap_or_else(|| Session::new(key.to_string()));
            self.cache.insert(key.to_string(), session);
        }
        self.cache.get_mut(key).expect("session is in cache")
    }

    /// Load a session from the backing store, bypassing the cache.
    fn load(&self, key: &str) -> Option<Session> {
        self.store.load(key)
    }

    /// Persist a session through the store and update the cache.
    ///
    /// Returns an error if the store cannot write the session.
    ///
    /// A no-op (`Ok(())`, nothing written to the store, no cache write) if this key was
    /// tombstoned by [`Self::delete_session`] — see the [`Self::deleted`]
    /// field doc comment for why this check exists.
    ///
    /// Messages before `last_consolidated` are moved out of the session into
    /// the store's archive first, so neither the cache nor the session file
    /// grows with conversation length while the raw history is kept. The
    /// archive is written before the session file: a crash in between leaves
    /// a duplicated (never a missing) range in the archive.
    pub fn save(&mut self, mut session: Session) -> std::io::Result<()> {
        if self.deleted.contains(&session.key) {
            return Ok(());
        }
        let consolidated_len = session.consolidated_len();
        self.store
            .append_archive(&session.key, &session.messages[..consolidated_len])?;
        session.take_consolidated_prefix();
        self.store.save(&session)?;
        self.cache.insert(session.key.clone(), session);
        Ok(())
    }

    /// Wipe the conversation of `session` (including its archive) and persist
    /// the empty session. Use instead of `Session::clear` + [`Self::save`],
    /// which would leave the archived history behind.
    pub fn reset_session(&mut self, mut session: Session) -> std::io::Result<()> {
        self.store.delete_archive(&session.key)?;
        self.store.journal_store().delete(&session.key)?;
        session.clear();
        self.save(session)
    }

    /// Where the run journals of this manager's sessions are kept.
    pub fn journal_store(&self) -> Arc<dyn JournalStore> {
        self.store.journal_store()
    }

    pub fn invalidate(&mut self, key: &str) -> Option<Session> {
        self.cache.remove(key)
    }

    /// Drop sessions that have not been used for
    /// [`Self::session_eviction_threshold_hours`] from the in-memory cache.
    /// Files stay on disk; the next access reloads the session. `0` disables.
    pub fn remove_stale_sessions(&mut self) {
        let hours = self.session_eviction_threshold_hours;
        if hours == 0 {
            return;
        }
        let threshold = Utc::now() - Duration::hours(hours as i64);
        self.cache
            .retain(|_, session| session.updated_at >= threshold);
    }

    /// Permanently delete a session: tombstone the key, drop it from the
    /// cache, and remove it from the store (for JSONL: the current file and,
    /// if present, the legacy one). Missing keys return [`DeleteSessionError::NotFound`] —
    /// same "don't pretend to act on nothing" bar as [`Self::rename_session`].
    ///
    /// The tombstone (not just the unlink) is what makes this safe against a
    /// session that is shared or has in-flight work: see the [`Self::deleted`]
    /// field doc comment. This method only has to win the race against a
    /// write that is *already past* this call's mutex hold (this method runs
    /// under the same `Mutex<SessionManager>` every other session mutation
    /// does); callers are still responsible for aborting/cancelling any
    /// active turn for this key so a stale write does not keep happening
    /// indefinitely into an inert placeholder.
    pub fn delete_session(&mut self, key: &str) -> Result<(), DeleteSessionError> {
        if !self.cache.contains_key(key) && !self.store.exists(key) {
            return Err(DeleteSessionError::NotFound);
        }

        self.deleted.insert(key.to_string());
        self.invalidate(key);
        self.store
            .delete_session(key)
            .map_err(DeleteSessionError::Io)
    }

    /// Create `target_key` from `source_key` before a global user-message index.
    ///
    /// `before_user_index` is zero-based over the visible user messages in the
    /// full session (hidden rows such as saved sub-agent results don't count,
    /// as the WebUI doesn't show them):
    /// `0` means "before the first user message", `1` means "before the
    /// second user message", and so on. A value equal to the total user-message
    /// count copies the full session prefix. WebUI assistant-reply forks pass
    /// the next user index so the selected completed assistant turn is included.
    pub fn fork_session_before_user_index(
        &mut self,
        source_key: &str,
        target_key: &str,
        before_user_index: usize,
    ) -> Result<Session, ForkSessionError> {
        let source = self
            .get_session_internal(source_key)
            .ok_or(ForkSessionError::NotFound)?;

        // Indices are global over the whole conversation, so the archived
        // prefix counts: the live `last_consolidated` shifts by its length.
        let mut full_history = self.store.load_archive(source_key);
        let source_last_consolidated = full_history.len() + source.last_consolidated;
        full_history.extend(source.messages.iter().cloned());

        let mut copied: Vec<Value> = Vec::new();
        let mut user_index = 0;
        let mut found_target = false;
        for message in &full_history {
            if is_visible_user_message(message) {
                if user_index == before_user_index {
                    found_target = true;
                    break;
                }
                user_index += 1;
            }
            copied.push(Self::public_history_message(message.clone()));
        }
        if user_index == before_user_index {
            found_target = true;
        }
        if !found_target {
            return Err(ForkSessionError::InvalidIndex);
        }

        let mut metadata = source.metadata.clone();
        for &key in FORK_VOLATILE_METADATA_KEYS {
            metadata.remove(key);
        }

        let mut last_consolidated = source_last_consolidated.min(copied.len());
        if source_last_consolidated > copied.len() {
            metadata.remove(Self::LAST_SUMMARY_KEY);
            last_consolidated = 0;
        }

        let mut new_session = Session::new(target_key.to_string());
        new_session.messages = copied;
        new_session.metadata = metadata;
        new_session.last_consolidated = last_consolidated;

        // A fork starts with a clean run journal, never a stale one of the same key.
        self.store
            .journal_store()
            .delete(target_key)
            .map_err(ForkSessionError::Io)?;
        self.save(new_session.clone())
            .map_err(ForkSessionError::Io)?;
        Ok(new_session)
    }

    /// Return a user-visible copy with trusted runtime context removed exactly.
    fn public_history_message(mut message: Value) -> Value {
        let Some(obj) = message.as_object_mut() else {
            return message;
        };
        let Some(marker) = obj.remove(RUNTIME_CONTEXT_HISTORY_META) else {
            return message;
        };
        let Some(marker_data) = marker.as_object() else {
            return message;
        };
        if marker_data.get("version").and_then(Value::as_i64) != Some(1) {
            return message;
        }

        let suffix = marker_data
            .get("suffix")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let expected_blocks = match marker_data.get("blocks") {
            Some(Value::Array(blocks)) if !blocks.is_empty() => Some(blocks.clone()),
            _ => None,
        };

        if let Some(suffix) = suffix
            && let Some(content) = obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            if content == suffix {
                obj.insert("content".into(), Value::String(String::new()));
            } else if let Some(stripped) = content.strip_suffix(&format!("\n\n{suffix}")) {
                obj.insert("content".into(), Value::String(stripped.to_owned()));
            }
            return message;
        }

        if let Some(expected) = expected_blocks
            && let Some(Value::Array(content)) = obj.get_mut("content")
        {
            let count = expected.len();
            if content.len() >= count && content[content.len() - count..] == expected[..] {
                content.truncate(content.len() - count);
            }
        }
        message
    }

    /// Summaries of all stored sessions, most recently updated first.
    pub fn list_sessions(&self) -> Vec<Value> {
        self.store.list_sessions()
    }

    /// Read-only session view from the store (nanobot's `SessionManager.read`).
    ///
    /// Unlike [`Self::load`], this preserves raw timestamp strings, does not
    /// migrate legacy paths, and on corrupt input the store attempts recovery
    /// before giving up.
    pub fn read_session_file(&self, key: &str) -> Option<SessionPayload> {
        self.store.read_session_payload(key)
    }

    /// True when this session has user text and no stored title yet.
    pub fn session_needs_title(&self, session_key: &str) -> bool {
        let Some(session) = self.get_session_internal(session_key) else {
            return false;
        };
        let has_title = session
            .metadata
            .get(SESSION_TITLE_METADATA_KEY)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
        if has_title {
            return false;
        }
        let (user_text, _) = title_inputs(&session);
        !user_text.is_empty()
    }

    /// Generate and persist a session title. Locks `sessions` only around the
    /// read and the save — the LLM call runs with the lock released.
    pub async fn generate_title(
        sessions: &Mutex<SessionManager>,
        session_key: &str,
        model_runtime: &ModelRuntime,
    ) -> Option<String> {
        log::info!("Generating title for session: {session_key}");
        let (system, user) = {
            let manager = sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = manager.get_session_internal(session_key) else {
                log::error!("Session not found: {}", session_key);
                return None;
            };
            let title = session
                .metadata
                .get(SESSION_TITLE_METADATA_KEY)
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if !title.is_empty() {
                return Some(title.to_string());
            }
            let (user_text, assistant_text) = title_inputs(&session);
            if user_text.is_empty() {
                return None;
            }
            match title_generation_prompt(&user_text, &assistant_text) {
                Ok(prompt) => prompt,
                Err(e) => {
                    log::error!("Failed to render title generation template: {e}");
                    return None;
                }
            }
        };
        let response = model_runtime
            .provider
            .chat_with_retry(
                vec![
                    json!({ "role": "system", "content": system }),
                    json!({ "role": "user", "content": user }),
                ],
                None,
                Some(model_runtime.model.clone()),
                Some(TITLE_GENERATION_MAX_TOKENS),
                None,
                model_runtime.reasoning_effort.clone(),
                None,
            )
            .await;
        log::info!("Title generation response: {:?}", response);
        let title = Self::title_from_llm_response(&response);
        if title.is_empty() || title.to_lowercase().starts_with("error") {
            log::debug!(
                "Title generation returned no usable title for {session_key} (finish_reason={})",
                response.finish_reason
            );
            return None;
        }

        let mut manager = sessions.lock().unwrap_or_else(|e| e.into_inner());
        manager.persist_generated_title(session_key, title)
    }

    /// Stamp `client_id` as `session_key`'s [`SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY`]
    /// if it doesn't already have one. Used for a `fork_chat` destination,
    /// which `fork_session_before_user_index` already created and saved (a
    /// fork's metadata is cloned from the source and then has
    /// `FORK_VOLATILE_METADATA_KEYS` stripped — ownership is deliberately
    /// *not* one of those, so a fork of your own chat keeps you as owner
    /// without this call ever overwriting it). A no-op for a missing session
    /// or a blank `client_id` — mirrors [`crate::security::workspace_requests::WorkspaceRequestHandler::persist_scope`]'s
    /// same "first stamp wins, blank means don't" rule.
    pub fn stamp_websocket_owner_if_absent(&mut self, session_key: &str, client_id: &str) {
        if client_id.is_empty() {
            return;
        }
        let Some(mut session) = self.get_session_internal(session_key) else {
            return;
        };
        if session
            .metadata
            .contains_key(SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY)
        {
            return;
        }
        session.metadata.insert(
            SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY.to_string(),
            json!(client_id),
        );
        if let Err(e) = self.save(session) {
            log::error!("Failed to stamp websocket owner for session {session_key}: {e}");
        }
    }

    /// Persist a new display title on an existing session. Does not create a
    /// session — missing keys return [`RenameSessionError::NotFound`].
    pub fn rename_session(
        &mut self,
        session_key: &str,
        title: &str,
    ) -> Result<(), RenameSessionError> {
        log::info!("Renaming session {session_key} to {title}");
        let Some(mut session) = self.get_session_internal(session_key) else {
            return Err(RenameSessionError::NotFound);
        };
        session
            .metadata
            .insert(SESSION_TITLE_METADATA_KEY.to_string(), json!(title));
        session.updated_at = Utc::now();
        self.save(session).map_err(|e| {
            log::error!("Failed to save generated title for {session_key}: {e}");
            RenameSessionError::Save(e)
        })
    }

    /// Pin or unpin an existing session. Does not create a session — missing
    /// keys return [`RenameSessionError::NotFound`] (the shared "mutate an
    /// existing session's metadata" error). Unlike a rename this leaves
    /// `updated_at` alone, so pinning never reorders the date groups.
    pub fn set_session_pinned(
        &mut self,
        session_key: &str,
        pinned: bool,
    ) -> Result<(), RenameSessionError> {
        log::info!("Setting pinned={pinned} on session {session_key}");
        let Some(mut session) = self.get_session_internal(session_key) else {
            return Err(RenameSessionError::NotFound);
        };
        if pinned {
            session
                .metadata
                .insert(SESSION_PINNED_METADATA_KEY.to_string(), json!(true));
        } else {
            session.metadata.remove(SESSION_PINNED_METADATA_KEY);
        }
        self.save(session).map_err(|e| {
            log::error!("Failed to save pinned flag for {session_key}: {e}");
            RenameSessionError::Save(e)
        })
    }

    fn persist_generated_title(&mut self, session_key: &str, title: String) -> Option<String> {
        let session = self.get_or_create_session(session_key);
        if let Some(existing) = session
            .metadata
            .get(SESSION_TITLE_METADATA_KEY)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(existing.to_string());
        }
        session
            .metadata
            .insert(SESSION_TITLE_METADATA_KEY.to_string(), json!(title.clone()));
        let snapshot = session.clone();
        if let Err(e) = self.save(snapshot) {
            log::error!("Failed to save generated title for {session_key}: {e}");
        }
        Some(title)
    }

    /// Prefer the model's visible `content`. When a reasoning model burns the
    /// token budget on thinking (`content: None`, `finish_reason=length`),
    /// fall back to the last 3–8 word quoted phrase in `reasoning_content`.
    fn title_from_llm_response(response: &LLMResponse) -> String {
        let from_content = Self::clean_generated_title(response.content.clone());
        if !from_content.is_empty() {
            return from_content;
        }
        Self::title_from_reasoning(response.reasoning_content.as_deref())
    }

    fn title_from_reasoning(reasoning: Option<&str>) -> String {
        let Some(reasoning) = reasoning.filter(|s| !s.is_empty()) else {
            return String::new();
        };
        static QUOTE_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"["“]([^"”]+)["”]"#).expect("title quote regex"));
        let mut last = String::new();
        for caps in QUOTE_RE.captures_iter(reasoning) {
            let candidate = Self::clean_generated_title(Some(caps[1].to_string()));
            let words = candidate.split_whitespace().count();
            if (3..=8).contains(&words) {
                last = candidate;
            }
        }
        last
    }

    fn clean_generated_title(raw: Option<String>) -> String {
        static TITLE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^\s*(title|标题)\s*[:：]\s*").expect("title prefix regex")
        });

        let text = raw.unwrap_or_default();
        let text = text.trim();
        if text.is_empty() {
            return String::new();
        }

        let text = TITLE_PREFIX_RE.replace(text, "");
        let text = text
            .trim()
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'));
        let text = strip_think(text);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = text
            .trim_end_matches(|c: char| {
                matches!(
                    c,
                    '。' | '.' | '!' | '！' | '?' | '？' | ',' | '，' | ';' | '；' | ':'
                )
            })
            .to_string();

        if text.chars().count() > TITLE_MAX_CHARS {
            let mut truncated: String = text.chars().take(TITLE_MAX_CHARS - 1).collect();
            let end = truncated.trim_end().len();
            truncated.truncate(end);
            truncated.push('…');
            truncated
        } else {
            text
        }
    }
}

/// Whether the JSONL metadata line carries a usable idle-compact summary
/// (`metadata._last_summary.text` is a non-empty string). A stale non-object
/// value does not count.
fn listed_session_has_summary(metadata_line: &Value) -> bool {
    metadata_line
        .get("metadata")
        .and_then(|m| m.get(SessionManager::LAST_SUMMARY_KEY))
        .and_then(|v| v.as_object())
        .and_then(|obj| obj.get("text"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

/// Whether the JSONL metadata line marks the session as pinned
/// (`metadata.pinned` is the boolean `true`).
fn listed_session_is_pinned(metadata_line: &Value) -> bool {
    metadata_line
        .get("metadata")
        .and_then(|m| m.get(SESSION_PINNED_METADATA_KEY))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Title stored on the JSONL metadata line (`metadata.title`), if any.
fn listed_session_title(metadata_line: &Value) -> String {
    metadata_line
        .get("metadata")
        .and_then(|m| m.get(SESSION_TITLE_METADATA_KEY))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Stamped [`SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY`] on the JSONL metadata
/// line, if any — `""` for a session that predates guest scoping or was
/// never websocket-owned.
fn listed_session_owner_client_id(metadata_line: &Value) -> String {
    metadata_line
        .get("metadata")
        .and_then(|m| m.get(SESSION_WEBSOCKET_OWNER_CLIENT_ID_KEY))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn parse_session_timestamp(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    let parsed = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"));
    parsed.ok().map(|naive| Utc.from_utc_datetime(&naive))
}

/// Format persisted sessions for CLI or chat command output.
pub fn format_sessions_list(sessions: &[Value], current_key: Option<&str>) -> String {
    if sessions.is_empty() {
        return "No sessions available.".to_string();
    }

    let mut lines = vec!["Sessions (most recent first):".to_string()];
    for entry in sessions {
        let key = entry
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let updated = entry
            .get("updated_at")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let current = current_key == Some(key);
        let suffix = if current { " (current)" } else { "" };
        let title = entry
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let label = match title {
            Some(title) => format!("{title} [{key}]"),
            None => key.to_string(),
        };
        match updated {
            Some(ts) => lines.push(format!("- {label}{suffix} — updated {ts}")),
            None => lines.push(format!("- {label}{suffix}")),
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::HIDDEN_HISTORY_KEY;

    #[test]
    fn update_usage_accumulates_across_calls() {
        let mut session = Session::new("usage-session".into());
        session.update_usage(LLMUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            input_cost: Some(0.01),
            ..LLMUsage::new()
        });
        session.update_usage(LLMUsage {
            input_tokens: Some(3),
            output_tokens: Some(2),
            cache_read_input_tokens: Some(7),
            output_cost: Some(0.02),
            ..LLMUsage::new()
        });

        let usage = session.usage().expect("usage should be persisted");
        assert_eq!(usage.input_tokens, Some(13));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.cache_read_input_tokens, Some(7));
        assert_eq!(usage.prompt_tokens(), Some(20));
        assert_eq!(usage.input_cost, Some(0.01));
        assert_eq!(usage.output_cost, Some(0.02));
        assert_eq!(usage.total_cost(), Some(0.03));
        assert!(session.metadata.contains_key(SESSION_TOKEN_USAGE_KEY));
    }

    #[test]
    fn update_usage_ignores_empty_so_unknown_does_not_wipe_totals() {
        let mut session = Session::new("usage-session".into());
        session.update_usage(LLMUsage::new());
        assert!(session.usage().is_none());

        session.update_usage(LLMUsage {
            input_tokens: Some(4),
            output_tokens: Some(1),
            ..LLMUsage::new()
        });
        session.update_usage(LLMUsage::new());
        let usage = session.usage().unwrap();
        assert_eq!(usage.input_tokens, Some(4));
        assert_eq!(usage.output_tokens, Some(1));
    }

    /// JSONL file backing `key` in a manager built with the default store.
    fn jsonl_path(mgr: &SessionManager, key: &str) -> PathBuf {
        JSONLSessionStore::new(mgr.sessions_dir.clone(), mgr.legacy_sessions_dir.clone())
            .session_path(key)
    }

    fn fixture_message(role: &str, content: &str) -> Value {
        json!({
            "role": role,
            "content": content,
            "timestamp": "2026-01-01T00:00:00Z",
        })
    }

    #[test]
    fn public_history_message_leaves_unmarked_messages_unchanged() {
        let message = json!({"role": "user", "content": "hello"});
        assert_eq!(
            SessionManager::public_history_message(message.clone()),
            message
        );
    }

    #[test]
    fn public_history_message_always_strips_the_history_marker() {
        let mut message = json!({"role": "user", "content": "hello"});
        message[RUNTIME_CONTEXT_HISTORY_META] = json!("not a mapping");
        let cleaned = SessionManager::public_history_message(message);
        assert_eq!(cleaned, json!({"role": "user", "content": "hello"}));
    }

    #[test]
    fn public_history_message_strips_matching_string_suffix() {
        let suffix = "[Runtime Context]\nquoted";
        let mut message = json!({
            "role": "user",
            "content": format!("hello\n\n{suffix}"),
        });
        message[RUNTIME_CONTEXT_HISTORY_META] = json!({"version": 1, "suffix": suffix});
        let cleaned = SessionManager::public_history_message(message);
        assert_eq!(cleaned["content"], json!("hello"));
        assert!(cleaned.get(RUNTIME_CONTEXT_HISTORY_META).is_none());
    }

    #[test]
    fn public_history_message_clears_content_when_it_is_only_the_suffix() {
        let suffix = "[Runtime Context]\nquoted";
        let mut message = json!({"content": suffix});
        message[RUNTIME_CONTEXT_HISTORY_META] = json!({"version": 1, "suffix": suffix});
        let cleaned = SessionManager::public_history_message(message);
        assert_eq!(cleaned["content"], json!(""));
    }

    #[test]
    fn public_history_message_strips_matching_trailing_blocks() {
        let block = json!({"type": "text", "text": "quoted"});
        let mut message = json!({
            "content": [
                {"type": "text", "text": "hello"},
                block,
            ],
        });
        message[RUNTIME_CONTEXT_HISTORY_META] = json!({
            "version": 1,
            "blocks": [block],
        });
        let cleaned = SessionManager::public_history_message(message);
        assert_eq!(
            cleaned["content"],
            json!([{"type": "text", "text": "hello"}])
        );
    }

    #[test]
    fn get_history_empty_returns_empty_vec() {
        let session = Session::new("s1".into());
        assert!(session.get_history(None).is_empty());
        assert!(session.get_history(Some(10)).is_empty());
    }

    #[test]
    fn get_history_cuts_runtime_context_an_assistant_reply_copied() {
        use crate::runtime_context::RUNTIME_CONTEXT_TAG;
        let leaked = format!(
            "Two batches left.

{RUNTIME_CONTEXT_TAG}
Channel: websocket"
        );
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "status?"));
        session.messages.push(fixture_message("assistant", &leaked));

        let history = session.get_history(None);

        assert_eq!(history[1]["content"], json!("Two batches left."));
    }

    /// Signed / encrypted reasoning must reach the next user turn: Anthropic thinking
    /// signatures and the OpenAI Responses replay log both live in `thinking_blocks`.
    #[test]
    fn get_history_keeps_thinking_blocks() {
        let thinking_blocks = json!([
            { "type": "thinking", "thinking": "hmm", "signature": "sig" },
            {
                "type": "openai_responses_item",
                "model": "gpt-6-astra",
                "item": { "type": "reasoning", "id": "rs_1", "encrypted_content": "enc" }
            }
        ]);
        let mut assistant = fixture_message("assistant", "Done.");
        assistant["thinking_blocks"] = thinking_blocks.clone();
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "go"));
        session.messages.push(assistant);

        let history = session.get_history(None);

        assert_eq!(history[1]["thinking_blocks"], thinking_blocks);
        assert!(history[0].get("thinking_blocks").is_none());
    }

    /// A runtime-context prefix `save_turn` stored on a user message goes back in
    /// front of `content`, so the model is replayed exactly what it was sent.
    #[test]
    fn get_history_prepends_stored_runtime_context_to_user_content() {
        use crate::runtime_context::RUNTIME_CONTEXT_TAG;
        let runtime_context = format!("{RUNTIME_CONTEXT_TAG}\nCurrent Time: 2026-11-17 15:27");
        let mut user = fixture_message("user", "research this");
        user[RUNTIME_CONTEXT_PREFIX_KEY] = json!(runtime_context);
        let mut session = Session::new("s1".into());
        session.messages.push(user);

        let history = session.get_history(None);

        assert_eq!(
            history[0]["content"],
            json!(format!("{runtime_context}\n\nresearch this"))
        );
        assert!(history[0].get(RUNTIME_CONTEXT_PREFIX_KEY).is_none());
    }

    /// Messages saved before the field existed are replayed unchanged, and the
    /// field is only honoured on user messages.
    #[test]
    fn get_history_without_stored_runtime_context_is_unchanged() {
        let mut assistant = fixture_message("assistant", "answer");
        assistant[RUNTIME_CONTEXT_PREFIX_KEY] = json!("[ignored]");
        let mut session = Session::new("s1".into());
        session
            .messages
            .push(fixture_message("user", "old question"));
        session.messages.push(assistant);

        let history = session.get_history(None);

        assert_eq!(history[0]["content"], json!("old question"));
        assert_eq!(history[1]["content"], json!("answer"));
    }

    #[test]
    fn get_history_keeps_runtime_context_of_a_user_message() {
        use crate::runtime_context::RUNTIME_CONTEXT_TAG;
        let quoted = format!(
            "explain this

{RUNTIME_CONTEXT_TAG}
quoted excerpt"
        );
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", &quoted));

        assert_eq!(session.get_history(None)[0]["content"], json!(quoted));
    }

    #[test]
    fn get_history_skips_suffix_before_last_consolidated() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "before"));
        session
            .messages
            .push(fixture_message("assistant", "middle"));
        session.messages.push(fixture_message("user", "after"));
        session.last_consolidated = 1;
        // Window is [assistant, user]; alignment keeps from first user only.
        let h = session.get_history(None);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0]["content"], json!("after"));
    }

    #[test]
    fn get_history_max_messages_keeps_tail_of_window() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("assistant", "m0"));
        session.messages.push(fixture_message("user", "m1"));
        session.messages.push(fixture_message("assistant", "m2"));
        session.messages.push(fixture_message("user", "m3"));
        session.messages.push(fixture_message("assistant", "m4"));
        let h = session.get_history(Some(2));
        // Tail last two: user m3, assistant m4 — first message is already user → both kept.
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["role"], json!("user"));
        assert_eq!(h[0]["content"], json!("m3"));
        assert_eq!(h[1]["role"], json!("assistant"));
        assert_eq!(h[1]["content"], json!("m4"));
    }

    #[test]
    fn get_history_some_zero_matches_none_default_cap() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "m1"));
        let with_none = session.get_history(None);
        let with_zero = session.get_history(Some(0));
        assert_eq!(with_none, with_zero);
        assert!(
            !with_none.is_empty(),
            "Some(0) is normalized to the same default cap as None"
        );
    }

    #[test]
    fn get_history_alignment_drops_prefix_until_first_user() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("assistant", "lead"));
        session.messages.push(fixture_message("user", "prompt"));
        session.messages.push(fixture_message("assistant", "reply"));
        let h = session.get_history(Some(50));
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["role"], json!("user"));
        assert_eq!(h[0]["content"], json!("prompt"));
        assert_eq!(h[1]["content"], json!("reply"));
    }

    #[test]
    fn get_history_forward_whitelisted_optional_fields() {
        let mut session = Session::new("s1".into());
        let mut m = Map::new();
        m.insert("role".into(), json!("assistant"));
        m.insert("content".into(), json!("x"));
        m.insert("timestamp".into(), json!("t"));
        m.insert("tool_call_id".into(), json!("id-9"));
        m.insert(
            "tool_calls".into(),
            json!([{"type": "function", "id": "c1"}]),
        );
        session.messages.push(Value::Object(m));

        let h = session.get_history(None);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0]["tool_call_id"], json!("id-9"));
        assert_eq!(
            h[0]["tool_calls"],
            json!([{"type": "function", "id": "c1"}])
        );
        assert!(h[0].get("name").is_none());
    }

    #[test]
    fn get_history_omits_command_messages() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "hello"));
        let mut command = Map::new();
        command.insert("role".into(), json!("user"));
        command.insert("content".into(), json!("/status"));
        command.insert("timestamp".into(), json!("2026-01-01T00:00:00Z"));
        command.insert(COMMAND_KEY.to_string(), json!(true));
        session.messages.push(Value::Object(command));
        session.messages.push(fixture_message("assistant", "hi"));

        let h = session.get_history(None);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["content"], json!("hello"));
        assert_eq!(h[1]["content"], json!("hi"));
        assert!(h.iter().all(|m| m.get(COMMAND_KEY).is_none()));
    }

    #[test]
    fn test_add_message() {
        let session_key = "test".to_string();
        let mut session = Session::new(session_key.clone());
        session.add_message("user", "Hello, world!", Map::new());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].get("role").unwrap().as_str().unwrap(),
            "user"
        );
        assert_eq!(
            session.messages[0]
                .get("content")
                .unwrap()
                .as_str()
                .unwrap(),
            "Hello, world!"
        );
        assert_eq!(session.key, session_key);
    }

    #[test]
    fn clear_removes_messages_and_resets_last_consolidated() {
        let mut session = Session::new("k1".into());
        session.add_message("user", "a", Map::new());
        session.add_message("assistant", "b", Map::new());
        session.last_consolidated = 1;
        session.clear();
        assert!(session.messages.is_empty());
        assert_eq!(session.last_consolidated, 0);
        assert!(session.get_history(None).is_empty());
    }

    #[test]
    fn clear_preserves_key_and_unrelated_metadata() {
        let mut session = Session::new("persist-key".into());
        session.metadata.insert("trace".into(), json!("v1"));
        session.add_message("user", "x", Map::new());
        session.clear();
        assert_eq!(session.key, "persist-key");
        assert_eq!(session.metadata.get("trace"), Some(&json!("v1")));
    }

    #[test]
    fn clear_removes_goal_state() {
        let mut session = Session::new("k1".into());
        session.metadata.insert(
            GOAL_STATE_KEY.to_string(),
            json!({"objective": "ship it", "status": "active"}),
        );
        session.add_message("user", "x", Map::new());
        session.clear();
        assert!(!session.metadata.contains_key(GOAL_STATE_KEY));
    }

    #[test]
    fn clear_removes_token_usage() {
        let mut session = Session::new("k1".into());
        session.update_usage(LLMUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            ..LLMUsage::new()
        });
        session.add_message("user", "x", Map::new());
        session.clear();
        assert!(session.usage().is_none());
        assert!(!session.metadata.contains_key(SESSION_TOKEN_USAGE_KEY));
    }

    #[test]
    fn clear_removes_last_summary() {
        let mut session = Session::new("k1".into());
        session.metadata.insert(
            SessionManager::LAST_SUMMARY_KEY.to_string(),
            json!({"text": "old summary", "last_active": "2026-01-01T00:00:00Z"}),
        );
        session.add_message("user", "x", Map::new());
        session.clear();
        assert!(
            !session
                .metadata
                .contains_key(SessionManager::LAST_SUMMARY_KEY)
        );
    }

    #[test]
    fn clear_removes_loaded_tools() {
        let mut session = Session::new("k-loaded".into());
        session.record_loaded_tools(&["mcp_srv_a".to_string()]);
        session.clear();
        assert!(session.loaded_tools().is_empty());
        assert!(
            !session
                .metadata
                .contains_key(SESSION_LOADED_TOOLS_METADATA_KEY)
        );
    }

    fn tool_names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn record_loaded_tools_appends_new_names_in_order_without_duplicates() {
        let mut session = Session::new("k-record".into());

        assert!(session.record_loaded_tools(&tool_names(&["b", "a"])));
        assert!(session.record_loaded_tools(&tool_names(&["a", "c"])));

        assert_eq!(session.loaded_tools(), tool_names(&["b", "a", "c"]));
    }

    #[test]
    fn record_loaded_tools_never_removes_a_name() {
        let mut session = Session::new("k-keep".into());
        session.record_loaded_tools(&tool_names(&["hidden_by_mode", "a"]));

        assert!(!session.record_loaded_tools(&tool_names(&["a"])));

        assert_eq!(session.loaded_tools(), tool_names(&["hidden_by_mode", "a"]));
    }

    #[test]
    fn record_loaded_tools_with_nothing_new_leaves_metadata_untouched() {
        let mut session = Session::new("k-empty".into());
        assert!(!session.record_loaded_tools(&[]));
        assert!(
            !session
                .metadata
                .contains_key(SESSION_LOADED_TOOLS_METADATA_KEY)
        );
    }

    #[test]
    fn loaded_tools_skips_entries_that_are_not_strings() {
        let mut session = Session::new("k-bad".into());
        session.metadata.insert(
            SESSION_LOADED_TOOLS_METADATA_KEY.to_string(),
            json!(["a", 7, null, "b"]),
        );
        assert_eq!(session.loaded_tools(), tool_names(&["a", "b"]));
    }

    #[test]
    fn clear_bumps_updated_at() {
        let mut session = Session::new("k2".into());
        let before = session.updated_at;
        std::thread::sleep(std::time::Duration::from_millis(20));
        session.clear();
        assert!(
            session.updated_at > before,
            "expected updated_at to advance after clear"
        );
    }

    #[test]
    fn retain_recent_remaps_last_consolidated_after_prefix_drop() {
        let mut session = Session::new("k".into());
        session.messages.push(fixture_message("user", "u0"));
        session.messages.push(fixture_message("assistant", "a1"));
        session.messages.push(fixture_message("user", "u2"));
        session.messages.push(fixture_message("assistant", "a3"));
        session.messages.push(fixture_message("user", "u4"));
        session.last_consolidated = 3;
        let history_before = session.get_history(None);

        session.retain_recent_legal_suffix(2, true);
        assert_eq!(session.messages.len(), 3);
        assert_eq!(
            session.messages[0].get("content"),
            Some(&json!("u2")),
            "user-alignment should include the user before a mid-turn cut"
        );

        assert_eq!(session.last_consolidated, 1);
        let history_after = session.get_history(None);
        assert_eq!(history_before, history_after);
    }

    #[test]
    fn retain_recent_max_zero_behaves_like_clear() {
        let mut session = Session::new("k".into());
        session.messages.push(fixture_message("user", "x"));
        session.last_consolidated = 1;
        // extend_to_user is irrelevant here: max_messages == 0 always clears.
        session.retain_recent_legal_suffix(0, false);
        assert!(session.messages.is_empty());
        assert_eq!(session.last_consolidated, 0);
    }

    /// Orphan tool after assistant-only prefix: `find_legal_message_start` can advance past the
    /// illegal prefix once that prefix is retained (here the count cap still keeps the whole vec,
    /// but legal trim drops everything before the first safe index).
    #[test]
    fn retain_recent_applies_legal_trim_for_assistant_led_suffix() {
        let mut orphan = Map::new();
        orphan.insert("role".into(), json!("tool"));
        orphan.insert("content".into(), json!("orphan"));
        orphan.insert("timestamp".into(), json!("t"));
        orphan.insert("tool_call_id".into(), json!("unknown-id"));

        let mut session = Session::new("k".into());
        session
            .messages
            .push(fixture_message("assistant", "lead-a"));
        session
            .messages
            .push(fixture_message("assistant", "lead-b"));
        session.messages.push(Value::Object(orphan));
        session.messages.push(fixture_message("user", "hi"));
        session.last_consolidated = 0;

        session.retain_recent_legal_suffix(3, true);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].get("content"), Some(&json!("hi")));
        assert_eq!(session.last_consolidated, 0);
    }

    /// One assistant with 2 tool_calls + their 2 matching tool results — mirrors
    /// nanobot's `_tool_turn` test fixture (`tests/agent/test_session_manager_history.py`).
    fn tool_turn(prefix: &str, idx: usize) -> Vec<Value> {
        let call_a = format!("{prefix}_{idx}_a");
        let call_b = format!("{prefix}_{idx}_b");
        vec![
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    {"id": call_a, "type": "function", "function": {"name": "x", "arguments": "{}"}},
                    {"id": call_b, "type": "function", "function": {"name": "y", "arguments": "{}"}},
                ],
            }),
            json!({"role": "tool", "tool_call_id": call_a, "name": "x", "content": "ok"}),
            json!({"role": "tool", "tool_call_id": call_b, "name": "y", "content": "ok"}),
        ]
    }

    /// `extend_to_user: false` enforces the hard cap even when the tail is a
    /// long run of non-user messages with no legal cut point nearby.
    #[test]
    fn retain_recent_legal_suffix_hard_cap_with_long_non_user_chain() {
        let mut session = Session::new("k".into());
        session.messages.push(fixture_message("user", "u0"));
        let mut declares_c1 = Map::new();
        declares_c1.insert("role".into(), json!("assistant"));
        declares_c1.insert("content".into(), Value::Null);
        declares_c1.insert(
            "tool_calls".into(),
            json!([{"id": "c1", "type": "function", "function": {"name": "x", "arguments": "{}"}}]),
        );
        session.messages.push(Value::Object(declares_c1));
        for i in 0..12 {
            session
                .messages
                .push(fixture_message("assistant", &format!("a{i}")));
        }

        session.retain_recent_legal_suffix(6, false);

        assert!(session.messages.len() <= 6);
    }

    /// `extend_to_user: true` grows past `max_messages` rather than cutting a
    /// long recent turn in half, and the retained suffix stays legal.
    #[test]
    fn retain_recent_legal_suffix_can_extend_to_user_for_long_recent_turn() {
        let mut session = Session::new("k".into());
        session.messages.push(fixture_message("user", "old"));
        session
            .messages
            .push(fixture_message("assistant", "old answer"));
        session
            .messages
            .push(fixture_message("user", "record this"));
        for i in 0..4 {
            session.messages.extend(tool_turn("recent", i));
        }
        session.messages.push(fixture_message("assistant", "done"));

        session.retain_recent_legal_suffix(8, true);

        assert!(session.messages.len() > 8);
        assert_eq!(
            session.messages[0].get("content"),
            Some(&json!("record this"))
        );
        assert_eq!(
            session.messages.last().unwrap().get("content"),
            Some(&json!("done"))
        );
        assert_eq!(find_legal_message_start(&session.messages), 0);
    }

    #[test]
    fn new_stores_configured_eviction_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(dir.path().join("ws"), 3, 1);
        assert_eq!(mgr.session_eviction_threshold_hours(), 3);
        assert_eq!(mgr.session_eviction_cron_interval_hours(), 1);
    }

    #[test]
    fn from_agents_config_copies_eviction_settings() {
        let dir = tempfile::tempdir().unwrap();
        let agents = crate::config::schema::AgentsConfig {
            session_eviction_threshold_hours: 12,
            session_eviction_cron_interval_hours: 3,
            ..Default::default()
        };
        let mgr = SessionManager::from_agents_config(dir.path().join("ws"), &agents);
        assert_eq!(mgr.session_eviction_threshold_hours(), 12);
        assert_eq!(mgr.session_eviction_cron_interval_hours(), 3);
    }

    #[test]
    fn remove_stale_sessions_drops_idle_entries_from_cache_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::new(dir.path().join("ws"), 1, 1);

        let mut stale = Session::new("stale".to_string());
        stale.updated_at = Utc::now() - Duration::hours(2);
        mgr.save(stale).unwrap();
        let stale_path = jsonl_path(&mgr, "stale");

        let mut fresh = Session::new("fresh".to_string());
        fresh.updated_at = Utc::now();
        mgr.save(fresh).unwrap();

        mgr.remove_stale_sessions();

        assert!(!mgr.cache.contains_key("stale"));
        assert!(mgr.cache.contains_key("fresh"));
        assert!(stale_path.exists());
        assert!(mgr.load("stale").is_some());
    }

    #[test]
    fn remove_stale_sessions_is_a_no_op_when_threshold_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::new(dir.path().join("ws"), 0, 1);
        let mut stale = Session::new("stale".to_string());
        stale.updated_at = Utc::now() - Duration::hours(2);
        mgr.save(stale).unwrap();

        mgr.remove_stale_sessions();

        assert!(mgr.cache.contains_key("stale"));
    }

    #[test]
    fn load_reads_jsonl_metadata_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("s1")));
        let body = concat!(
            r#"{"_type":"metadata","metadata":{"t":"v"},"created_at":"2026-01-10T08:00:00","last_consolidated":2}"#,
            "\n",
            r#"{"role":"user","content":"hi"}"#,
            "\n",
        );
        fs::write(&path, body).unwrap();
        let s = mgr.load("s1").expect("load");
        assert_eq!(s.metadata.get("t"), Some(&json!("v")));
        assert_eq!(s.last_consolidated, 2);
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0]["content"], json!("hi"));
    }

    #[test]
    fn load_non_object_metadata_does_not_panic_and_keeps_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("s2")));
        fs::write(
            &path,
            "{\"_type\":\"metadata\",\"metadata\":[]}\n{\"role\":\"user\",\"content\":\"ok\"}\n",
        )
        .unwrap();
        let s = mgr.load("s2").expect("load");
        assert!(s.metadata.is_empty());
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0]["content"], json!("ok"));
    }

    #[test]
    fn load_skips_invalid_json_line_and_keeps_following_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("s3")));
        fs::write(&path, "not json\n{\"role\":\"user\",\"content\":\"x\"}\n").unwrap();
        let s = mgr.load("s3").expect("load");
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.messages[0]["content"], json!("x"));
    }

    #[test]
    fn save_writes_metadata_line_and_messages_as_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("k1".into());
        session.add_message("user", "hello", Map::new());
        session.add_message("assistant", "world", Map::new());
        session.metadata.insert("x".into(), json!(42));

        mgr.save(session).expect("save");

        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("k1")));
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();

        // First line is the metadata record.
        assert_eq!(lines.len(), 3);
        let meta: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(meta["_type"], json!("metadata"));
        assert_eq!(meta["key"], json!("k1"));
        assert_eq!(meta["metadata"]["x"], json!(42));
        assert_eq!(meta["last_consolidated"], json!(0));
        assert!(meta["created_at"].as_str().is_some());
        assert!(meta["updated_at"].as_str().is_some());

        // Subsequent lines are the messages.
        let msg0: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(msg0["role"], json!("user"));
        assert_eq!(msg0["content"], json!("hello"));

        let msg1: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(msg1["role"], json!("assistant"));
        assert_eq!(msg1["content"], json!("world"));
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("atomic".into());
        session.add_message("user", "hello", Map::new());
        mgr.save(session.clone()).expect("first save");
        // A reader that opened the file before the next save must still see
        // the complete old session (truncate-and-rewrite would change it).
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("atomic")));
        let mut early_reader = File::open(&path).unwrap();
        session.add_message("assistant", "again", Map::new());
        mgr.save(session).expect("second save");
        let mut old_content = String::new();
        std::io::Read::read_to_string(&mut early_reader, &mut old_content).unwrap();
        assert_eq!(
            old_content.lines().count(),
            2,
            "old metadata plus the first message"
        );

        let names: Vec<String> = fs::read_dir(&mgr.sessions_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );
        assert_eq!(names.len(), 1, "only the session file: {names:?}");
        let content = fs::read_to_string(mgr.sessions_dir.join(&names[0])).unwrap();
        assert_eq!(content.lines().count(), 3, "metadata plus both messages");
    }

    #[test]
    fn save_updates_cache_so_next_load_is_not_needed() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("k2".into());
        session.add_message("user", "ping", Map::new());

        mgr.save(session).expect("save");

        assert!(
            mgr.cache.contains_key("k2"),
            "cache should hold the session after save"
        );
    }

    #[test]
    fn save_then_load_round_trips_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("k3".into());
        session.add_message("user", "a", Map::new());
        session.add_message("assistant", "b", Map::new());
        session.metadata.insert("env".into(), json!("test"));
        let saved_created_at = session.created_at;

        mgr.save(session).expect("save");

        // Remove from cache to force a real disk read.
        mgr.cache.remove("k3");
        let loaded = mgr.load("k3").expect("load");

        assert_eq!(loaded.key, "k3");
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0]["role"], json!("user"));
        assert_eq!(loaded.messages[1]["role"], json!("assistant"));
        assert_eq!(loaded.metadata.get("env"), Some(&json!("test")));
        assert_eq!(loaded.last_consolidated, 0);
        // created_at survives the round-trip (compare at second granularity).
        let diff = (loaded.created_at - saved_created_at).num_seconds().abs();
        assert!(diff < 2, "created_at should survive the round-trip");
    }

    #[test]
    fn save_overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("k4")));

        // Write some stale content first.
        fs::write(&path, "stale content\n").unwrap();

        let session = Session::new("k4".into());
        mgr.save(session).expect("save");

        let content = fs::read_to_string(&path).unwrap();
        // Stale content must be gone; first line must be valid metadata JSON.
        let first_line = content.lines().next().unwrap();
        let meta: Value = serde_json::from_str(first_line).unwrap();
        assert_eq!(meta["_type"], json!("metadata"));
    }

    // ── list_sessions ─────────────────────────────────────────────────────────

    #[test]
    fn list_sessions_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn list_sessions_sorted_by_updated_at_descending() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));

        let mut older = Session::new("older".into());
        older.updated_at = Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap();
        mgr.save(older).unwrap();

        let mut newer = Session::new("newer".into());
        newer.updated_at = Utc.with_ymd_and_hms(2026, 5, 11, 18, 0, 0).unwrap();
        mgr.save(newer).unwrap();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["key"], json!("newer"));
        assert_eq!(listed[1]["key"], json!("older"));
    }

    #[test]
    fn list_sessions_ignores_non_jsonl_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        fs::write(mgr.sessions_dir.join("readme.txt"), "x").unwrap();
        let s = Session::new("only".into());
        mgr.save(s).unwrap();
        mgr.cache.clear();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["key"], json!("only"));
    }

    #[test]
    fn list_sessions_skips_invalid_json_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("bad")));
        fs::write(&path, "not-json\n").unwrap();

        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn list_sessions_skips_first_line_not_metadata_type() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr.sessions_dir.join("other.jsonl");
        fs::write(
            &path,
            r#"{"_type":"other","key":"x","updated_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn list_sessions_skips_metadata_without_key() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr.sessions_dir.join("nokey.jsonl");
        fs::write(
            &path,
            r#"{"_type":"metadata","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-02T00:00:00Z"}"#,
        )
        .unwrap();

        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn list_sessions_skips_empty_string_key() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr.sessions_dir.join("emptykey.jsonl");
        fs::write(
            &path,
            r#"{"_type":"metadata","key":"","updated_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn list_sessions_returns_created_at_path_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("meta-t")));
        fs::write(
            &path,
            r#"{"_type":"metadata","key":"meta-t","created_at":"2026-04-01T12:00:00+00:00","updated_at":"2026-04-02T15:30:00+00:00"}"#,
        )
        .unwrap();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 1);
        let e = &listed[0];
        assert_eq!(e["key"], json!("meta-t"));
        assert_eq!(e["created_at"], json!("2026-04-01T12:00:00+00:00"));
        assert_eq!(e["updated_at"], json!("2026-04-02T15:30:00+00:00"));
        assert_eq!(e["path"], json!(path.display().to_string()));
        assert_eq!(e["title"], json!(""));
        assert_eq!(e["has_summary"], json!(false));
    }

    #[test]
    fn list_sessions_missing_datetime_fields_use_empty_strings() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr.sessions_dir.join("partial.jsonl");
        fs::write(&path, r#"{"_type":"metadata","key":"partial"}"#).unwrap();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["created_at"], json!(""));
        assert_eq!(listed[0]["updated_at"], json!(""));
        assert_eq!(listed[0]["title"], json!(""));
    }

    #[test]
    fn list_sessions_empty_updated_at_sorts_after_rfc3339() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));

        let path_a = mgr.sessions_dir.join("a.jsonl");
        fs::write(
            &path_a,
            r#"{"_type":"metadata","key":"has_ts","updated_at":"2026-06-01T00:00:00Z"}"#,
        )
        .unwrap();
        let path_b = mgr.sessions_dir.join("b.jsonl");
        fs::write(&path_b, r#"{"_type":"metadata","key":"no_ts"}"#).unwrap();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["key"], json!("has_ts"));
        assert_eq!(listed[1]["key"], json!("no_ts"));
    }

    #[test]
    fn format_sessions_list_marks_current_and_shows_updated_at() {
        let sessions = vec![
            json!({
                "key": "cli:direct",
                "updated_at": "2026-06-01T00:00:00Z",
            }),
            json!({
                "key": "other:session",
                "updated_at": "2026-06-02T00:00:00Z",
            }),
        ];
        let text = format_sessions_list(&sessions, Some("cli:direct"));
        assert!(text.contains("cli:direct (current) — updated 2026-06-01T00:00:00Z"));
        assert!(text.contains("- other:session — updated 2026-06-02T00:00:00Z"));
    }

    #[test]
    fn format_sessions_list_includes_title_when_present() {
        let sessions = vec![json!({
            "key": "websocket:chat-1",
            "updated_at": "2026-06-01T00:00:00Z",
            "title": "Fix the login bug",
        })];
        let text = format_sessions_list(&sessions, None);
        assert!(
            text.contains("- Fix the login bug [websocket:chat-1] — updated 2026-06-01T00:00:00Z")
        );
    }

    #[test]
    fn list_sessions_has_summary_is_true_only_for_object_with_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        {
            let session = mgr.get_or_create_session("with-summary");
            session.metadata.insert(
                SessionManager::LAST_SUMMARY_KEY.to_string(),
                json!({"text": "compacted", "last_active": "2026-01-01T00:00:00Z"}),
            );
            let snapshot = session.clone();
            mgr.save(snapshot).unwrap();
        }
        {
            let session = mgr.get_or_create_session("stale-string");
            session
                .metadata
                .insert(SessionManager::LAST_SUMMARY_KEY.to_string(), json!("stale"));
            let snapshot = session.clone();
            mgr.save(snapshot).unwrap();
        }
        {
            let session = mgr.get_or_create_session("empty-text");
            session.metadata.insert(
                SessionManager::LAST_SUMMARY_KEY.to_string(),
                json!({"text": "", "last_active": "2026-01-01T00:00:00Z"}),
            );
            let snapshot = session.clone();
            mgr.save(snapshot).unwrap();
        }
        mgr.save(Session::new("no-summary".to_string())).unwrap();
        mgr.cache.clear();

        let listed = mgr.list_sessions();
        let has_summary = |key: &str| {
            listed
                .iter()
                .find(|e| e["key"] == json!(key))
                .map(|e| e["has_summary"] == json!(true))
                .expect(key)
        };
        assert!(has_summary("with-summary"));
        assert!(!has_summary("stale-string"));
        assert!(!has_summary("empty-text"));
        assert!(!has_summary("no-summary"));
    }

    #[test]
    fn list_sessions_includes_generated_title() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        {
            let session = mgr.get_or_create_session("chat");
            session.metadata.insert(
                SESSION_TITLE_METADATA_KEY.to_string(),
                json!("Fix the login bug"),
            );
            let snapshot = session.clone();
            mgr.save(snapshot).unwrap();
        }
        mgr.cache.clear();

        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["title"], json!("Fix the login bug"));
    }

    #[test]
    fn rename_session_persists_title_and_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        mgr.save(Session::new("chat".to_string())).unwrap();

        mgr.rename_session("chat", "First title").unwrap();
        {
            let session = mgr.get_session_internal("chat").expect("session");
            assert_eq!(
                session.metadata.get(SESSION_TITLE_METADATA_KEY),
                Some(&json!("First title"))
            );
        }

        mgr.rename_session("chat", "Renamed").unwrap();
        mgr.cache.clear();
        let listed = mgr.list_sessions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["title"], json!("Renamed"));
    }

    #[test]
    fn rename_session_errors_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        assert!(matches!(
            mgr.rename_session("missing", "Nope"),
            Err(RenameSessionError::NotFound)
        ));
        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn set_session_pinned_persists_flag_without_touching_updated_at() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        mgr.save(Session::new("chat".to_string())).unwrap();
        mgr.cache.clear();
        let updated_before = mgr.list_sessions()[0]["updated_at"].clone();
        assert_eq!(mgr.list_sessions()[0]["pinned"], json!(false));

        mgr.set_session_pinned("chat", true).unwrap();
        mgr.cache.clear();
        let listed = mgr.list_sessions();
        assert_eq!(listed[0]["pinned"], json!(true));
        assert_eq!(listed[0]["updated_at"], updated_before);

        mgr.set_session_pinned("chat", false).unwrap();
        mgr.cache.clear();
        assert_eq!(mgr.list_sessions()[0]["pinned"], json!(false));
    }

    #[test]
    fn set_session_pinned_errors_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        assert!(matches!(
            mgr.set_session_pinned("missing", true),
            Err(RenameSessionError::NotFound)
        ));
        assert!(mgr.list_sessions().is_empty());
    }

    // ── delete_session ────────────────────────────────────────────────────

    #[test]
    fn delete_session_removes_file_and_cache_and_listing() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        mgr.save(Session::new("chat".to_string())).unwrap();
        let path = jsonl_path(&mgr, "chat");
        assert!(path.exists());

        mgr.delete_session("chat").expect("delete");

        assert!(!path.exists(), "session file must be unlinked");
        assert!(
            mgr.get_session_internal("chat").is_none(),
            "cache entry must be dropped"
        );
        assert!(mgr.list_sessions().is_empty());
    }

    #[test]
    fn delete_session_errors_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        assert!(matches!(
            mgr.delete_session("missing"),
            Err(DeleteSessionError::NotFound)
        ));
    }

    #[test]
    fn delete_session_finds_cache_only_session_with_no_file_yet() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        mgr.get_or_create_session("never-saved");
        assert!(mgr.delete_session("never-saved").is_ok());
    }

    #[test]
    fn save_after_delete_is_a_silent_no_op_and_does_not_recreate_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("chat".to_string());
        session.add_message("user", "hello", Map::new());
        mgr.save(session.clone()).unwrap();
        let path = jsonl_path(&mgr, "chat");

        mgr.delete_session("chat").expect("delete");
        assert!(!path.exists());

        // A write that raced past the delete (e.g. title generation that had
        // already cloned the session before the delete ran) must not bring
        // the file — or the cache entry — back.
        mgr.save(session).expect("save after delete must not error");
        assert!(
            !path.exists(),
            "save on a tombstoned key must not recreate the file"
        );
        assert!(mgr.get_session_internal("chat").is_none());
    }

    #[test]
    fn get_or_create_after_delete_returns_inert_placeholder_not_resurrected_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("chat".to_string());
        session.add_message("user", "hello", Map::new());
        mgr.save(session).unwrap();

        mgr.delete_session("chat").expect("delete");

        let placeholder = mgr.get_or_create_session("chat");
        assert!(
            placeholder.messages.is_empty(),
            "placeholder must not reload the deleted session's messages"
        );
        placeholder.add_message("user", "post-delete write", Map::new());

        let path = jsonl_path(&mgr, "chat");
        assert!(
            !path.exists(),
            "mutating the placeholder must not touch disk without a save"
        );
    }

    #[test]
    fn format_sessions_list_empty() {
        assert_eq!(format_sessions_list(&[], None), "No sessions available.");
    }

    // ── read_session_file ──────────────────────────────────────────────────

    #[test]
    fn read_session_payload_returns_none_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        assert!(mgr.read_session_file("missing").is_none());
    }

    #[test]
    fn read_session_payload_preserves_raw_timestamps_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("r1")));
        let body = concat!(
            r#"{"_type":"metadata","key":"r1","metadata":{"t":"v"},"created_at":"2026-01-10T08:00:00","updated_at":"2026-01-11T09:00:00"}"#,
            "\n",
            r#"{"role":"user","content":"hi"}"#,
            "\n",
        );
        fs::write(&path, body).unwrap();

        let payload = mgr.read_session_file("r1").expect("payload");
        assert_eq!(payload.key, "r1");
        assert_eq!(payload.created_at.as_deref(), Some("2026-01-10T08:00:00"));
        assert_eq!(payload.updated_at.as_deref(), Some("2026-01-11T09:00:00"));
        assert_eq!(payload.metadata.get("t"), Some(&json!("v")));
        assert_eq!(payload.messages.len(), 1);
        assert_eq!(payload.messages[0].get("content"), Some(&json!("hi")));
    }

    #[test]
    fn read_session_payload_falls_back_to_key_when_metadata_omits_it() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("fallback-key")));
        fs::write(
            &path,
            r#"{"_type":"metadata","metadata":{}}
{"role":"user","content":"x"}
"#,
        )
        .unwrap();

        let payload = mgr.read_session_file("fallback-key").expect("payload");
        assert_eq!(payload.key, "fallback-key");
    }

    #[test]
    fn read_session_payload_repairs_corrupt_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let path = mgr
            .sessions_dir
            .join(format!("{}.jsonl", safe_filename("corrupt")));
        fs::write(
            &path,
            concat!(
                r#"{"_type":"metadata","key":"corrupt","metadata":{"ok":true}}"#,
                "\n",
                "not json\n",
                r#"{"role":"user","content":"recovered"}"#,
                "\n",
            ),
        )
        .unwrap();

        let payload = mgr.read_session_file("corrupt").expect("repaired");
        assert_eq!(payload.key, "corrupt");
        assert_eq!(payload.messages.len(), 1);
        assert_eq!(
            payload.messages[0].get("content"),
            Some(&json!("recovered"))
        );
        assert_eq!(payload.metadata.get("ok"), Some(&json!(true)));
    }

    #[test]
    fn clean_generated_title_empty_and_none() {
        assert_eq!(SessionManager::clean_generated_title(None), "");
        assert_eq!(
            SessionManager::clean_generated_title(Some("   ".into())),
            ""
        );
    }

    #[test]
    fn clean_generated_title_strips_prefix_quotes_think_and_punct() {
        assert_eq!(
            SessionManager::clean_generated_title(Some("Title: \"Hello world!\"".into())),
            "Hello world"
        );
        assert_eq!(
            SessionManager::clean_generated_title(Some("标题：  调试会话。".into())),
            "调试会话"
        );
        assert_eq!(
            SessionManager::clean_generated_title(Some(
                "<think>secret</think> Fix login bug".into()
            )),
            "Fix login bug"
        );
    }

    #[test]
    fn clean_generated_title_collapses_whitespace_and_truncates() {
        assert_eq!(
            SessionManager::clean_generated_title(Some("foo   \n\t  bar".into())),
            "foo bar"
        );
        let long = "a".repeat(TITLE_MAX_CHARS + 10);
        let cleaned = SessionManager::clean_generated_title(Some(long));
        assert_eq!(cleaned.chars().count(), TITLE_MAX_CHARS);
        assert!(cleaned.ends_with('…'));
        assert_eq!(
            cleaned
                .chars()
                .take(TITLE_MAX_CHARS - 1)
                .collect::<String>(),
            "a".repeat(TITLE_MAX_CHARS - 1)
        );
    }

    #[test]
    fn title_from_llm_response_prefers_content_over_reasoning() {
        let response = LLMResponse {
            content: Some("Athens Weather Right Now".into()),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: LLMUsage::new(),
            reasoning_content: Some(
                "Possible: \"Current Weather in Athens Greece\". Use \"Weather in Athens Greece Now\"."
                    .into(),
            ),
            thinking_blocks: None,
        };
        assert_eq!(
            SessionManager::title_from_llm_response(&response),
            "Athens Weather Right Now"
        );
    }

    #[test]
    fn title_from_llm_response_extracts_last_quoted_title_from_reasoning() {
        let response = LLMResponse {
            content: None,
            tool_calls: Vec::new(),
            finish_reason: "length".into(),
            usage: LLMUsage::new(),
            reasoning_content: Some(
                "We need a concise title. Possible: \"Current Weather in Athens Greece\" \
                 but that's 4 words. Or \"Athens Weather Right Now\" that's 4. \
                 Use \"Weather in Athens Greece Now\" 4."
                    .into(),
            ),
            thinking_blocks: None,
        };
        assert_eq!(
            SessionManager::title_from_llm_response(&response),
            "Weather in Athens Greece Now"
        );
    }

    #[test]
    fn title_from_llm_response_ignores_short_or_long_quoted_reasoning() {
        let response = LLMResponse {
            content: Some("   ".into()),
            tool_calls: Vec::new(),
            finish_reason: "length".into(),
            usage: LLMUsage::new(),
            reasoning_content: Some(
                "Too short: \"Hi\". Too long: \"This is a nine word candidate that should not win\"."
                    .into(),
            ),
            thinking_blocks: None,
        };
        assert_eq!(SessionManager::title_from_llm_response(&response), "");
    }

    #[test]
    fn title_inputs_empty_session() {
        let session = Session::new("s1".into());
        assert_eq!(title_inputs(&session), (String::new(), String::new()));
    }

    #[test]
    fn title_inputs_takes_first_user_and_assistant() {
        let mut session = Session::new("s1".into());
        session.messages.push(fixture_message("user", "  hello  "));
        session
            .messages
            .push(fixture_message("assistant", "hi there"));
        session.messages.push(fixture_message("user", "later user"));
        session
            .messages
            .push(fixture_message("assistant", "later assistant"));
        assert_eq!(
            title_inputs(&session),
            ("hello".to_string(), "hi there".to_string())
        );
    }

    #[test]
    fn title_inputs_skips_commands_hidden_empty_and_think_only() {
        let mut session = Session::new("s1".into());
        session.messages.push(json!({
            "role": "user",
            "content": "/help",
            "_command": true,
        }));
        session.messages.push(json!({
            "role": "assistant",
            "content": "Available commands",
            "_command": true,
        }));
        session.messages.push(json!({
            "role": "user",
            "content": "hidden prompt",
            "_hidden_history": true,
        }));
        session.messages.push(fixture_message("user", "   "));
        session
            .messages
            .push(fixture_message("user", "<think>secret</think>"));
        session.messages.push(json!({
            "role": "user",
            "content": ["not", "a", "string"],
        }));
        session.messages.push(fixture_message(
            "user",
            "<think>scratch</think> real question",
        ));
        session
            .messages
            .push(fixture_message("assistant", "real answer"));
        assert_eq!(session.messages[0][COMMAND_KEY], json!(true));
        assert_eq!(session.messages[2][HIDDEN_HISTORY_KEY], json!(true));
        assert_eq!(
            title_inputs(&session),
            ("real question".to_string(), "real answer".to_string())
        );
    }

    #[test]
    fn title_inputs_user_only_leaves_assistant_empty() {
        let mut session = Session::new("s1".into());
        session
            .messages
            .push(fixture_message("user", "just a question"));
        assert_eq!(
            title_inputs(&session),
            ("just a question".to_string(), String::new())
        );
    }

    #[test]
    fn title_inputs_extracts_text_from_multimodal_blocks() {
        let mut session = Session::new("s1".into());
        session.messages.push(json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "[image: C:\\\\temp\\\\shot.png]"},
                {"type": "text", "text": "[image]"},
                {"type": "text", "text": "  Explain this ranking chart  "},
                {"type": "text", "text": "from OpenRouter."},
            ],
        }));
        session
            .messages
            .push(fixture_message("assistant", "It shows model share."));
        assert_eq!(
            title_inputs(&session),
            (
                "Explain this ranking chart from OpenRouter.".to_string(),
                "It shows model share.".to_string()
            )
        );
    }

    #[test]
    fn title_inputs_skips_image_only_blocks() {
        let mut session = Session::new("s1".into());
        session.messages.push(json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "[image: C:\\\\temp\\\\shot.png]"},
                {"type": "text", "text": "[image]"},
            ],
        }));
        session
            .messages
            .push(fixture_message("user", "follow-up without an image"));
        assert_eq!(
            title_inputs(&session),
            ("follow-up without an image".to_string(), String::new())
        );
    }

    #[test]
    fn title_generation_prompt_includes_user_and_assistant() {
        let (system, user) =
            title_generation_prompt("Fix the login bug", "Reset the token").unwrap();
        assert!(system.contains("Return only the title text"));
        assert!(!system.contains("User:"));
        assert!(user.contains("User: Fix the login bug"));
        assert!(user.contains("Assistant: Reset the token"));
        assert!(user.contains("3 to 8 words"));
    }

    #[test]
    fn title_generation_prompt_omits_empty_assistant() {
        let (_, user) = title_generation_prompt("Fix the login bug", "").unwrap();
        assert!(user.contains("User: Fix the login bug"));
        assert!(!user.contains("Assistant:"));
    }

    #[test]
    fn session_needs_title_false_when_missing_titled_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().to_path_buf());
        assert!(!mgr.session_needs_title("missing"));

        mgr.get_or_create_session("empty");
        assert!(!mgr.session_needs_title("empty"));

        {
            let session = mgr.get_or_create_session("empty");
            session.messages.push(fixture_message("user", "hello"));
            session
                .metadata
                .insert(SESSION_TITLE_METADATA_KEY.to_string(), json!("Existing"));
        }
        assert!(!mgr.session_needs_title("empty"));
    }

    #[test]
    fn session_needs_title_true_when_user_text_and_no_title() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().to_path_buf());
        {
            let session = mgr.get_or_create_session("chat");
            session.messages.push(fixture_message("user", "hello"));
        }
        assert!(mgr.session_needs_title("chat"));
    }

    #[test]
    fn session_needs_title_true_for_multimodal_user_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().to_path_buf());
        {
            let session = mgr.get_or_create_session("chat");
            session.messages.push(json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "[image: C:\\\\temp\\\\shot.png]"},
                    {"type": "text", "text": "Explain this chart"},
                ],
            }));
        }
        assert!(mgr.session_needs_title("chat"));
    }

    fn save_two_turn_session(mgr: &mut SessionManager, key: &str, last_consolidated: usize) {
        let mut session = Session::new(key.into());
        session.add_message("user", "u0", Map::new());
        session.add_message("assistant", "a0", Map::new());
        session.add_message("user", "u1", Map::new());
        session.add_message("assistant", "a1", Map::new());
        session.last_consolidated = last_consolidated;
        session.metadata.insert("keep".into(), json!("yes"));
        session.metadata.insert("title".into(), json!("old title"));
        session
            .metadata
            .insert(SessionManager::LAST_SUMMARY_KEY.into(), json!("stale"));
        mgr.save(session).unwrap();
    }

    fn archive_contents(mgr: &SessionManager, key: &str) -> Vec<String> {
        JSONLSessionStore::new(mgr.sessions_dir.clone(), mgr.legacy_sessions_dir.clone())
            .load_archive(key)
            .iter()
            .map(|m| m["content"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn take_consolidated_prefix_drains_prefix_and_resets_cursor() {
        let mut session = Session::new("k".into());
        for content in ["u0", "a0", "u1"] {
            session.add_message("user", content, Map::new());
        }
        session.last_consolidated = 2;

        let prefix = session.take_consolidated_prefix();

        assert_eq!(prefix.len(), 2);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0]["content"], json!("u1"));
        assert_eq!(session.last_consolidated, 0);
    }

    #[test]
    fn take_consolidated_prefix_clamps_cursor_beyond_length() {
        let mut session = Session::new("k".into());
        session.add_message("user", "only", Map::new());
        session.last_consolidated = 99;

        assert_eq!(session.take_consolidated_prefix().len(), 1);
        assert!(session.messages.is_empty());
        assert_eq!(session.last_consolidated, 0);
    }

    #[test]
    fn save_moves_consolidated_prefix_to_archive_and_trims_memory_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        let cached = mgr.get_or_create_session("src");
        assert_eq!(cached.messages.len(), 2);
        assert_eq!(cached.last_consolidated, 0);
        assert_eq!(archive_contents(&mgr, "src"), ["u0", "a0"]);

        mgr.invalidate("src");
        let reloaded = mgr.get_or_create_session("src");
        assert_eq!(reloaded.messages.len(), 2);
        assert_eq!(reloaded.messages[0]["content"], json!("u1"));
    }

    #[test]
    fn repeated_saves_do_not_duplicate_archive_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        let session = mgr.get_session_internal("src").unwrap();
        mgr.save(session).unwrap();

        assert_eq!(archive_contents(&mgr, "src"), ["u0", "a0"]);
    }

    #[test]
    fn archive_is_not_listed_as_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        assert_eq!(mgr.list_sessions().len(), 1);
    }

    fn write_journal_for(mgr: &SessionManager, key: &str) {
        use crate::session::journal::{JournalRecord, RunJournal, TurnOutcome};
        RunJournal::new(mgr.journal_store(), key)
            .append(JournalRecord::TurnEnd {
                turn_id: "t".to_string(),
                outcome: TurnOutcome::Completed,
            })
            .unwrap();
    }

    fn journal_exists(mgr: &SessionManager, key: &str) -> bool {
        !mgr.journal_store().scan(key).entries.is_empty()
    }

    #[test]
    fn journal_is_not_listed_as_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);
        write_journal_for(&mgr, "src");

        assert_eq!(mgr.list_sessions().len(), 1);
    }

    #[test]
    fn delete_and_reset_session_remove_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);
        write_journal_for(&mgr, "src");
        let session = mgr.get_session_internal("src").unwrap();
        mgr.reset_session(session).unwrap();
        assert!(!journal_exists(&mgr, "src"));

        write_journal_for(&mgr, "src");
        mgr.delete_session("src").unwrap();
        assert!(!journal_exists(&mgr, "src"));
    }

    #[test]
    fn fork_starts_without_a_journal_and_drops_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);
        write_journal_for(&mgr, "src");
        write_journal_for(&mgr, "dst");

        mgr.fork_session_before_user_index("src", "dst", 1).unwrap();

        assert!(journal_exists(&mgr, "src"), "the source keeps its journal");
        assert!(!journal_exists(&mgr, "dst"));
    }

    #[test]
    fn reset_session_wipes_messages_and_archive() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        let session = mgr.get_session_internal("src").unwrap();
        mgr.reset_session(session).unwrap();

        assert!(mgr.get_session_internal("src").unwrap().messages.is_empty());
        assert!(archive_contents(&mgr, "src").is_empty());
    }

    #[test]
    fn delete_session_removes_archive() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        mgr.delete_session("src").unwrap();

        assert!(archive_contents(&mgr, "src").is_empty());
    }

    #[test]
    fn fork_includes_archived_history_and_counts_user_indices_globally() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        // u0/a0 are archived; the live tail is u1/a1.
        save_two_turn_session(&mut mgr, "src", 2);

        mgr.fork_session_before_user_index("src", "dst", 1).unwrap();

        let forked = mgr.get_session_internal("dst").unwrap();
        // Both copied messages were consolidated in the source, so the fork's
        // own save archives them and keeps no live tail.
        assert!(forked.messages.is_empty());
        assert_eq!(archive_contents(&mgr, "dst"), ["u0", "a0"]);
    }

    #[test]
    fn fork_of_archived_session_keeps_full_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        // before_user_index == total user count copies the whole conversation.
        mgr.fork_session_before_user_index("src", "dst", 2).unwrap();

        let forked = mgr.get_session_internal("dst").unwrap();
        let mut all = archive_contents(&mgr, "dst");
        all.extend(
            forked
                .messages
                .iter()
                .map(|m| m["content"].as_str().unwrap().to_string()),
        );
        assert_eq!(all, ["u0", "a0", "u1", "a1"]);
    }

    #[test]
    fn fork_session_before_user_index_zero_stops_before_first_user() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);

        mgr.fork_session_before_user_index("src", "dst", 0).unwrap();
        let forked = mgr.get_session_internal("dst").unwrap();
        assert!(forked.messages.is_empty());
    }

    #[test]
    fn fork_session_before_user_index_copies_prefix_before_second_user() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);

        mgr.fork_session_before_user_index("src", "dst", 1).unwrap();
        let forked = mgr.get_session_internal("dst").unwrap();
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.messages[0]["content"], json!("u0"));
        assert_eq!(forked.messages[1]["content"], json!("a0"));
        assert_eq!(forked.metadata.get("keep"), Some(&json!("yes")));
        assert!(!forked.metadata.contains_key("title"));
    }

    #[test]
    fn fork_session_before_user_index_does_not_count_hidden_user_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let mut session = Session::new("src".into());
        session.messages.push(fixture_message("user", "u0"));
        session.messages.push(fixture_message("assistant", "a0"));
        session.messages.push(json!({
            "role": "user",
            "content": "[Subagent 'job' completed successfully]",
            HIDDEN_HISTORY_KEY: true,
        }));
        session
            .messages
            .push(fixture_message("assistant", "job done"));
        session.messages.push(fixture_message("user", "u1"));
        session.messages.push(fixture_message("assistant", "a1"));
        mgr.save(session).unwrap();

        mgr.fork_session_before_user_index("src", "dst", 1).unwrap();
        let forked = mgr.get_session_internal("dst").unwrap();
        let contents: Vec<&Value> = forked.messages.iter().map(|m| &m["content"]).collect();
        assert_eq!(
            contents,
            [
                &json!("u0"),
                &json!("a0"),
                &json!("[Subagent 'job' completed successfully]"),
                &json!("job done"),
            ]
        );
    }

    #[test]
    fn fork_session_before_user_index_at_user_count_copies_full_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 1);

        mgr.fork_session_before_user_index("src", "dst", 2).unwrap();
        // The fork's save moved the consolidated message to its archive.
        let forked = mgr.get_session_with_archive("dst").unwrap();
        assert_eq!(forked.messages.len(), 4);
        assert_eq!(forked.last_consolidated, 1);
        assert_eq!(archive_contents(&mgr, "dst"), ["u0"]);
    }

    #[test]
    fn get_session_with_archive_prepends_archive_and_shifts_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 2);

        let full = mgr.get_session_with_archive("src").unwrap();

        let contents: Vec<&str> = full
            .messages
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(contents, ["u0", "a0", "u1", "a1"]);
        assert_eq!(full.last_consolidated, 2);
        // The cached live session stays trimmed.
        assert_eq!(mgr.get_or_create_session("src").messages.len(), 2);
    }

    #[test]
    fn fork_session_before_user_index_past_user_count_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 0);

        let err = mgr
            .fork_session_before_user_index("src", "dst", 3)
            .unwrap_err();
        assert!(matches!(err, ForkSessionError::InvalidIndex));
        assert!(mgr.get_session_internal("dst").is_none());
    }

    #[test]
    fn fork_session_before_user_index_missing_source_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        let err = mgr
            .fork_session_before_user_index("missing", "dst", 0)
            .unwrap_err();
        assert!(matches!(err, ForkSessionError::NotFound));
    }

    #[test]
    fn fork_session_before_user_index_resets_last_consolidated_when_prefix_is_shorter() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_default_eviction_threshold(dir.path().join("ws"));
        save_two_turn_session(&mut mgr, "src", 4);

        mgr.fork_session_before_user_index("src", "dst", 1).unwrap();
        let forked = mgr.get_session_internal("dst").unwrap();
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.last_consolidated, 0);
        assert!(
            !forked
                .metadata
                .contains_key(SessionManager::LAST_SUMMARY_KEY)
        );
    }

    /// In-memory [`SessionStore`] proving the manager works against the trait only.
    #[derive(Default)]
    struct InMemorySessionStore {
        sessions: Mutex<HashMap<String, Session>>,
        archives: Mutex<HashMap<String, Vec<Value>>>,
        journals: Arc<crate::session::journal::InMemoryJournalStore>,
    }

    impl SessionStore for InMemorySessionStore {
        fn load(&self, key: &str) -> Option<Session> {
            self.sessions.lock().unwrap().get(key).cloned()
        }
        fn save(&self, session: &Session) -> std::io::Result<()> {
            self.sessions
                .lock()
                .unwrap()
                .insert(session.key.clone(), session.clone());
            Ok(())
        }
        fn exists(&self, key: &str) -> bool {
            self.sessions.lock().unwrap().contains_key(key)
        }
        fn delete_session(&self, key: &str) -> std::io::Result<()> {
            self.sessions.lock().unwrap().remove(key);
            self.journals.delete(key)?;
            self.delete_archive(key)
        }
        fn journal_store(&self) -> Arc<dyn JournalStore> {
            self.journals.clone()
        }
        fn append_archive(&self, key: &str, messages: &[Value]) -> std::io::Result<()> {
            self.archives
                .lock()
                .unwrap()
                .entry(key.to_string())
                .or_default()
                .extend_from_slice(messages);
            Ok(())
        }
        fn load_archive(&self, key: &str) -> Vec<Value> {
            self.archives
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or_default()
        }
        fn delete_archive(&self, key: &str) -> std::io::Result<()> {
            self.archives.lock().unwrap().remove(key);
            Ok(())
        }
        fn list_sessions(&self) -> Vec<Value> {
            self.sessions
                .lock()
                .unwrap()
                .keys()
                .map(|key| json!({ "key": key }))
                .collect()
        }
        fn read_session_payload(&self, key: &str) -> Option<SessionPayload> {
            self.load(key).map(|session| session_payload(&session))
        }
    }

    #[test]
    fn manager_persists_through_a_custom_store_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = SessionManager::with_store(
            dir.path().join("ws"),
            Box::new(InMemorySessionStore::default()),
            3,
            1,
        );
        let mut session = Session::new("mem".to_string());
        session.add_message("user", "hello", Map::new());
        mgr.save(session).unwrap();

        mgr.invalidate("mem");
        assert_eq!(mgr.get_or_create_session("mem").messages.len(), 1);
        assert_eq!(mgr.list_sessions().len(), 1);
        assert!(mgr.read_session_file("mem").is_some());
        assert!(!jsonl_path(&mgr, "mem").exists());

        mgr.delete_session("mem").unwrap();
        assert!(mgr.list_sessions().is_empty());
        assert!(matches!(
            mgr.delete_session("mem"),
            Err(DeleteSessionError::NotFound)
        ));
    }

    #[test]
    fn jsonl_store_round_trips_and_delete_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = JSONLSessionStore::new(dir.path().join("s"), dir.path().join("legacy"));
        fs::create_dir_all(dir.path().join("s")).unwrap();
        assert!(!store.exists("k"));
        assert!(store.load("k").is_none());

        let mut session = Session::new("k".to_string());
        session.add_message("user", "hi", Map::new());
        session.last_consolidated = 1;
        store.save(&session).unwrap();

        assert!(store.exists("k"));
        let loaded = store.load("k").expect("load");
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.last_consolidated, 1);
        assert_eq!(store.list_sessions().len(), 1);

        store.delete_session("k").unwrap();
        store.delete_session("k").unwrap();
        assert!(!store.exists("k"));
    }

    #[test]
    fn jsonl_store_delete_removes_legacy_copy() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("old.jsonl"), "").unwrap();
        let store = JSONLSessionStore::new(dir.path().join("s"), legacy.clone());

        assert!(store.exists("old"));
        store.delete_session("old").unwrap();
        assert!(!legacy.join("old.jsonl").exists());
    }
}
