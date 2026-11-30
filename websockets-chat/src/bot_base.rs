//! Which Bot this page talks to, when it is served by a Bot supervisor
//! (`rust-bot bots serve`).
//!
//! The supervisor serves this same app at `/` (the Bot roster) and at
//! `/bots/<name>/` (a chat with that Bot). Every gateway URL the app builds
//! (`/ws`, `/v1/login`, `/v1/auth/config`, `/v1/media/...`) then has to start
//! with `/bots/<name>`, and the browser-storage keys that belong to one Bot's
//! sessions get the Bot's name as a suffix (storage is shared by the whole
//! origin). Without a `/bots/<name>` path the prefix is empty, so a plain
//! gateway behaves exactly as before.
//!
//! The supervisor keeps no per-client state: the page's own path is the only
//! record of which Bot it talks to, and switching Bots is a page navigation.

use chat_ui::components::ALL_BOTS_VALUE;

/// Path segment every Bot's pages and gateway routes live under.
const BOTS_SEGMENT: &str = "bots";

/// The supervisor's own API prefix (`/supervisor/v1/login`, `/supervisor/v1/bots`).
pub const SUPERVISOR_PREFIX: &str = "/supervisor";

/// The Bot named in a page path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotBase {
    pub name: String,
}

impl BotBase {
    /// The path prefix of this Bot's routes: `/bots/<name>`.
    pub fn prefix(&self) -> String {
        format!("/{BOTS_SEGMENT}/{}", self.name)
    }
}

/// The Bot a page path names (`/bots/<name>` or `/bots/<name>/...`), or `None`
/// for any other path. Names follow the supervisor's rule (lowercase letters,
/// digits, `-` and `_`), so anything else is not a Bot page.
pub fn bot_base_from_pathname(pathname: &str) -> Option<BotBase> {
    let mut segments = pathname.trim_start_matches('/').split('/');
    if segments.next()? != BOTS_SEGMENT {
        return None;
    }
    let name = segments.next()?;
    is_valid_bot_name(name).then(|| BotBase {
        name: name.to_string(),
    })
}

fn is_valid_bot_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

/// `key` for one Bot's data: `key` itself without a Bot (a plain gateway keeps
/// the keys it always had), `key-bot-<name>` with one.
pub fn scoped_storage_key(key: &str, bot: Option<&BotBase>) -> String {
    match bot {
        Some(bot) => format!("{key}-bot-{}", bot.name),
        None => key.to_string(),
    }
}

/// The page a Bot's chat lives at: `/bots/<name>/`.
pub fn bot_page_path(name: &str) -> String {
    format!("/{BOTS_SEGMENT}/{name}/")
}

/// Where the Bot switcher's `choice` leads: the chosen Bot's page, or the
/// roster at `/` for [`ALL_BOTS_VALUE`].
pub fn switch_target_path(choice: &str) -> String {
    if choice == ALL_BOTS_VALUE {
        "/".to_string()
    } else {
        bot_page_path(choice)
    }
}

/// The Bot this page talks to, read from the browser's location.
pub fn page_bot() -> Option<BotBase> {
    let pathname = web_sys::window()?.location().pathname().ok()?;
    bot_base_from_pathname(&pathname)
}

/// [`BotBase::prefix`] of [`page_bot`], or `""` on a plain gateway's page.
pub fn page_prefix() -> String {
    page_bot().map(|bot| bot.prefix()).unwrap_or_default()
}

/// Load another page (switching Bots, or back to the roster).
pub fn navigate_to(path: &str) {
    if let Some(window) = web_sys::window() {
        let _ = window.location().assign(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(name: &str) -> BotBase {
        BotBase {
            name: name.to_string(),
        }
    }

    #[test]
    fn bot_pages_name_their_bot() {
        assert_eq!(bot_base_from_pathname("/bots/alpha/"), Some(bot("alpha")));
        assert_eq!(bot_base_from_pathname("/bots/alpha"), Some(bot("alpha")));
        assert_eq!(
            bot_base_from_pathname("/bots/research-2_x/index.html"),
            Some(bot("research-2_x"))
        );
    }

    #[test]
    fn other_paths_name_no_bot() {
        for path in [
            "",
            "/",
            "/bots",
            "/bots/",
            "/bots//x",
            "/v1/login",
            "/botsalpha/",
            "/x/bots/alpha/",
        ] {
            assert_eq!(bot_base_from_pathname(path), None, "{path}");
        }
    }

    #[test]
    fn invalid_bot_names_are_not_bot_pages() {
        for path in [
            "/bots/Alpha/",
            "/bots/al%20pha/",
            "/bots/al.pha/",
            "/bots/../",
        ] {
            assert_eq!(bot_base_from_pathname(path), None, "{path}");
        }
    }

    #[test]
    fn a_bots_routes_sit_under_its_prefix() {
        assert_eq!(bot("alpha").prefix(), "/bots/alpha");
    }

    #[test]
    fn storage_keys_are_scoped_only_on_bot_pages() {
        assert_eq!(scoped_storage_key("chat-id", None), "chat-id");
        assert_eq!(
            scoped_storage_key("chat-id", Some(&bot("alpha"))),
            "chat-id-bot-alpha"
        );
        assert_ne!(
            scoped_storage_key("chat-id", Some(&bot("alpha"))),
            scoped_storage_key("chat-id", Some(&bot("beta")))
        );
    }

    #[test]
    fn the_switcher_leads_to_a_bot_page_or_the_roster() {
        assert_eq!(switch_target_path("beta"), "/bots/beta/");
        assert_eq!(switch_target_path(ALL_BOTS_VALUE), "/");
    }

    #[test]
    fn bot_pages_end_with_a_slash() {
        assert_eq!(bot_page_path("alpha"), "/bots/alpha/");
        assert_eq!(
            bot_base_from_pathname(&bot_page_path("alpha")),
            Some(bot("alpha"))
        );
    }
}
