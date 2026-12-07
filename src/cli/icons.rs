//! Single source of truth for the CLI's decorative icons.
//!
//! Some terminals (notably PuTTY with limited fonts) cannot render the Unicode
//! icons, so an ASCII style is available. It is chosen by, in order:
//! the `channels.asciiIcons` config flag, the `RUST_BOT_ASCII_ICONS`
//! environment variable, then the locale (a non-UTF-8 locale selects ASCII).

use std::sync::OnceLock;

use crate::config::schema::ChannelsConfig;

/// Environment variable that forces ASCII icons when set to `1` or `true`.
pub const ASCII_ICONS_ENV_VAR: &str = "RUST_BOT_ASCII_ICONS";

/// Which glyph set the CLI draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconStyle {
    Unicode,
    Ascii,
}

/// The kinds of icon the CLI draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Progress,
    Tool,
    Image,
    Reasoning,
    Pointer,
}

static ICON_STYLE: OnceLock<IconStyle> = OnceLock::new();

/// Looks up `name` in the real process environment.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Whether `value` is a truthy flag (`1` or `true`, case-insensitive).
fn is_truthy(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
}

/// Whether the effective locale (`LC_ALL`, `LC_CTYPE`, `LANG`; first non-empty
/// wins) is set and is not UTF-8.
fn locale_is_non_utf8(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| env(name))
        .find(|value| !value.trim().is_empty());
    match locale {
        Some(value) => {
            let lowered = value.to_ascii_lowercase();
            !(lowered.contains("utf-8") || lowered.contains("utf8"))
        }
        None => false,
    }
}

/// Resolves the icon style from the config override, then the environment
/// flag, then the locale. `env` is injectable for testing.
pub fn icon_style_from(
    ascii_override: Option<bool>,
    env: &dyn Fn(&str) -> Option<String>,
) -> IconStyle {
    if let Some(force_ascii) = ascii_override {
        return if force_ascii {
            IconStyle::Ascii
        } else {
            IconStyle::Unicode
        };
    }
    if env(ASCII_ICONS_ENV_VAR).is_some_and(|value| is_truthy(&value)) {
        return IconStyle::Ascii;
    }
    if locale_is_non_utf8(env) {
        IconStyle::Ascii
    } else {
        IconStyle::Unicode
    }
}

/// Fixes the process-wide icon style from config. Only the first call takes
/// effect.
pub fn init_icon_style(channels: &ChannelsConfig) {
    let _ = ICON_STYLE.set(icon_style_from(channels.ascii_icons, &process_env));
}

/// The active icon style (auto-detected when `init_icon_style` was not called).
pub fn current_icon_style() -> IconStyle {
    *ICON_STYLE.get_or_init(|| icon_style_from(None, &process_env))
}

/// The glyph for `icon` in `style`.
pub fn icon_for(icon: Icon, style: IconStyle) -> &'static str {
    match (icon, style) {
        (Icon::Progress, IconStyle::Unicode) => "↳",
        (Icon::Progress, IconStyle::Ascii) => "->",
        (Icon::Tool, IconStyle::Unicode) => "⚙",
        (Icon::Tool, IconStyle::Ascii) => "*",
        (Icon::Image, IconStyle::Unicode) => "📷",
        (Icon::Image, IconStyle::Ascii) => "#",
        (Icon::Reasoning, IconStyle::Unicode) => "💭",
        (Icon::Reasoning, IconStyle::Ascii) => "~",
        (Icon::Pointer, IconStyle::Unicode) => "❯",
        (Icon::Pointer, IconStyle::Ascii) => ">",
    }
}

/// The selection pointer used by interactive pickers.
pub fn pointer() -> &'static str {
    icon_for(Icon::Pointer, current_icon_style())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn override_beats_env_and_locale() {
        let env = env_of(&[("RUST_BOT_ASCII_ICONS", "1"), ("LANG", "C")]);
        assert_eq!(icon_style_from(Some(false), &env), IconStyle::Unicode);
        let env = env_of(&[("LANG", "en_GB.UTF-8")]);
        assert_eq!(icon_style_from(Some(true), &env), IconStyle::Ascii);
    }

    #[test]
    fn env_flag_selects_ascii() {
        for value in ["1", "true", "TRUE"] {
            let env = env_of(&[("RUST_BOT_ASCII_ICONS", value), ("LANG", "en_GB.UTF-8")]);
            assert_eq!(icon_style_from(None, &env), IconStyle::Ascii);
        }
        let env = env_of(&[("RUST_BOT_ASCII_ICONS", "0")]);
        assert_eq!(icon_style_from(None, &env), IconStyle::Unicode);
    }

    #[test]
    fn non_utf8_locales_select_ascii() {
        for locale in ["C", "POSIX", "en_GB.ISO-8859-1"] {
            let env = env_of(&[("LANG", locale)]);
            assert_eq!(icon_style_from(None, &env), IconStyle::Ascii, "{locale}");
        }
    }

    #[test]
    fn utf8_locales_select_unicode() {
        for locale in ["en_GB.UTF-8", "en_GB.utf8"] {
            let env = env_of(&[("LANG", locale)]);
            assert_eq!(icon_style_from(None, &env), IconStyle::Unicode, "{locale}");
        }
    }

    #[test]
    fn lc_all_takes_precedence_over_lang() {
        let env = env_of(&[("LC_ALL", "C"), ("LANG", "en_GB.UTF-8")]);
        assert_eq!(icon_style_from(None, &env), IconStyle::Ascii);
        let env = env_of(&[("LC_ALL", "en_GB.UTF-8"), ("LANG", "C")]);
        assert_eq!(icon_style_from(None, &env), IconStyle::Unicode);
    }

    #[test]
    fn nothing_set_selects_unicode() {
        assert_eq!(icon_style_from(None, &env_of(&[])), IconStyle::Unicode);
    }

    #[test]
    fn ascii_table_is_pure_ascii_and_non_empty() {
        for icon in [
            Icon::Progress,
            Icon::Tool,
            Icon::Image,
            Icon::Reasoning,
            Icon::Pointer,
        ] {
            let glyph = icon_for(icon, IconStyle::Ascii);
            assert!(!glyph.is_empty(), "{icon:?}");
            assert!(glyph.is_ascii(), "{icon:?}");
        }
    }
}
