//! Process exit codes for the rust-bot CLI and runtime.
//!
//! Keep this module and the **Exit codes** table in `README.md` in sync.

/// Success. Also used after spawning a restarted process on non-Unix platforms.
pub const SUCCESS: i32 = 0;

/// Config or general CLI error (missing config, load failure, API server start failure, etc.).
pub const GENERAL_ERROR: i32 = 1;

/// Invalid / unknown value in `agents.provider`.
pub const INVALID_PROVIDER: i32 = 3;

/// A channel has an empty `allowFrom` list (must be `["*"]` or specific user IDs).
pub const CHANNEL_ALLOW_FROM_EMPTY: i32 = 5;

/// A supervised gateway (`gateway --supervised`) asks its supervisor to start it again.
/// Used instead of re-executing itself, which would leave an unsupervised copy running.
/// 75 is `EX_TEMPFAIL` from `sysexits.h`: "try again".
pub const RESTART_REQUESTED: i32 = 75;

/// Terminate the current process with `code`.
pub fn exit(code: i32) -> ! {
    std::process::exit(code);
}
