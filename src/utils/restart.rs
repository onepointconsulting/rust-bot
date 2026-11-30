use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::utils::exit_codes;

/// Set once when this process is a gateway started by a Bot supervisor
/// (`gateway --supervised`). Process-wide because the restart requests come
/// from deep inside the WebSocket runtime and the `/restart` command.
static SUPERVISED: AtomicBool = AtomicBool::new(false);

/// Record that this process runs under a Bot supervisor.
pub fn mark_supervised() {
    SUPERVISED.store(true, Ordering::Relaxed);
}

/// Whether this process runs under a Bot supervisor.
pub fn is_supervised() -> bool {
    SUPERVISED.load(Ordering::Relaxed)
}

/// The exit code a restart request uses instead of re-executing the process,
/// or `None` when the process restarts itself.
///
/// A supervised gateway must not re-execute itself: on Windows that spawns a
/// copy the supervisor does not know about, which keeps the Bot's port, while
/// the supervisor sees its child exit. It exits and the supervisor restarts it.
pub fn supervised_restart_exit_code(supervised: bool) -> Option<i32> {
    supervised.then_some(exit_codes::RESTART_REQUESTED)
}

pub const RESTART_NOTIFY_CHANNEL_ENV: &str = "RUST_BOT_RESTART_NOTIFY_CHANNEL";
pub const RESTART_NOTIFY_CHAT_ID_ENV: &str = "RUST_BOT_RESTART_NOTIFY_CHAT_ID";
pub const RESTART_STARTED_AT_ENV: &str = "RUST_BOT_RESTART_STARTED_AT";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartNotice {
    pub channel: String,
    pub chat_id: String,
    pub started_at_raw: String,
}

fn pop_env_var(key: &str) -> String {
    let value = std::env::var(key).unwrap_or_default();
    // SAFETY: restart notice env vars are consumed once at process startup.
    unsafe { std::env::remove_var(key) };
    value.trim().to_string()
}

/// Read and clear restart notice env values once for this process.
pub fn consume_restart_notice_from_env() -> Option<RestartNotice> {
    let channel = pop_env_var(RESTART_NOTIFY_CHANNEL_ENV);
    let chat_id = pop_env_var(RESTART_NOTIFY_CHAT_ID_ENV);
    let started_at_raw = pop_env_var(RESTART_STARTED_AT_ENV);
    if channel.is_empty() || chat_id.is_empty() {
        return None;
    }
    Some(RestartNotice {
        channel,
        chat_id,
        started_at_raw,
    })
}

/// Restart the process, passing notice env vars to the new instance.
///
/// Under a Bot supervisor the process exits with
/// [`exit_codes::RESTART_REQUESTED`] instead, and the supervisor starts it
/// again. The "Restart completed" notice is not shown in that case, because
/// the supervisor does not carry the notice variables over.
pub fn restart_with_notice(channel: &str, chat_id: &str) -> std::io::Result<()> {
    if let Some(code) = supervised_restart_exit_code(is_supervised()) {
        log::info!("Restart requested under a supervisor; exiting with code {code}");
        exit_codes::exit(code);
    }
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string();
    let exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env(RESTART_NOTIFY_CHANNEL_ENV, channel)
        .env(RESTART_NOTIFY_CHAT_ID_ENV, chat_id)
        .env(RESTART_STARTED_AT_ENV, started_at);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = cmd.exec();
        return Err(std::io::Error::last_os_error());
    }

    #[cfg(not(unix))]
    {
        cmd.spawn()?;
        crate::utils::exit_codes::exit(crate::utils::exit_codes::SUCCESS);
    }
}

/// Return True when a restart notice should be shown in this CLI session.
pub fn should_show_cli_restart_notice(notice: RestartNotice, session_id: &str) -> bool {
    if notice.channel != "cli" {
        return false;
    }
    let cli_chat_id = session_id
        .split_once(':')
        .map(|(_, chat_id)| chat_id)
        .unwrap_or(session_id);
    notice.chat_id.is_empty() || notice.chat_id == cli_chat_id
}

/// Build restart completion text and include elapsed time when available.
pub fn format_restart_completed_message(started_at_raw: &str) -> String {
    let mut elapsed_suffix = String::new();
    if !started_at_raw.is_empty()
        && let Ok(started_at) = started_at_raw.parse::<f64>()
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let elapsed_s = (now - started_at).max(0.0);
        elapsed_suffix = format!(" in {elapsed_s:.1}s");
    }
    format!("Restart completed{elapsed_suffix}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_restart_completed_message_includes_elapsed_seconds() {
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() - 2.0)
            .unwrap();
        let message = format_restart_completed_message(&started_at.to_string());
        assert!(message.starts_with("Restart completed in "));
        assert!(message.ends_with("s."));
    }

    #[test]
    fn format_restart_completed_message_without_timestamp() {
        assert_eq!(format_restart_completed_message(""), "Restart completed.");
    }

    #[test]
    fn supervised_restart_exits_with_restart_requested() {
        assert_eq!(
            supervised_restart_exit_code(true),
            Some(exit_codes::RESTART_REQUESTED)
        );
    }

    #[test]
    fn unsupervised_restart_re_executes_the_process() {
        assert_eq!(supervised_restart_exit_code(false), None);
    }
}
