pub const EXPANDED_STORAGE_KEY: &str = "rust-bot-websockets-chat-expanded";
pub const SIDEBAR_OPEN_STORAGE_KEY: &str = "rust-bot-websockets-chat-sidebar-open";
pub const CHAT_OPEN_STORAGE_KEY: &str = "rust-bot-websockets-chat-chat-open";
/// Survives tab close and browser restart so reconnects reuse the same
/// gateway session (`websocket:{chat_id}.jsonl`) instead of minting a new one.
/// Scoped per Bot behind a supervisor (`bot_base::scoped_storage_key`): each
/// Bot has its own sessions.
pub const CHAT_ID_STORAGE_KEY: &str = "rust-bot-websockets-chat-chat-id";
/// The signed-in user's JWT (SessionStorage). Not scoped per Bot: every Bot
/// behind a supervisor shares its users and keys, so one sign-in serves all.
pub const TOKEN_STORAGE_KEY: &str = "rust-bot-websockets-chat-token";
/// The signed-in user's email (SessionStorage), shared like the token.
pub const EMAIL_STORAGE_KEY: &str = "rust-bot-websockets-chat-email";
