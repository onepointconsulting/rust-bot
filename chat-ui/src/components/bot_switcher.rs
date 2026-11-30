//! The sessions sidebar's Bot switcher, shown when the page is a Bot behind a
//! Bot supervisor (`rust-bot bots serve`): a drop-down with the current Bot,
//! the other Bots, and a way back to the roster of all Bots.
//!
//! Switching is the host's job ([`BotSwitcher::on_switch`]); websockets-chat
//! navigates to the chosen Bot's page, which resets every piece of client state.

use leptos::prelude::*;

use crate::models::BotChoice;

/// The [`BotOption::value`] that stands for the roster of all Bots.
pub const ALL_BOTS_VALUE: &str = "";

/// What the sessions sidebar needs to show the Bot switcher.
#[derive(Clone)]
pub struct BotSwitcher {
    /// The name of the Bot this page talks to.
    pub current: String,
    /// The roster; may be empty until it has loaded.
    pub bots: Signal<Vec<BotChoice>>,
    /// Called with the chosen Bot's name, or [`ALL_BOTS_VALUE`] for the roster.
    pub on_switch: Callback<String>,
}

/// One `<option>` of the switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// The switcher's options: every Bot in the roster (the current one selected),
/// then "All Bots". The current Bot is listed even before the roster has
/// loaded, under its name. A Bot that is not running says so in its label.
pub fn bot_switcher_options(current: &str, bots: &[BotChoice]) -> Vec<BotOption> {
    let mut options: Vec<BotOption> = bots
        .iter()
        .map(|bot| BotOption {
            value: bot.name.clone(),
            label: if bot.is_running() {
                bot.display_title().to_string()
            } else {
                format!("{} ({})", bot.display_title(), bot.state)
            },
            selected: bot.name == current,
        })
        .collect();
    if !options.iter().any(|option| option.selected) {
        options.insert(
            0,
            BotOption {
                value: current.to_string(),
                label: current.to_string(),
                selected: true,
            },
        );
    }
    options.push(BotOption {
        value: ALL_BOTS_VALUE.to_string(),
        label: "All Bots…".to_string(),
        selected: false,
    });
    options
}

/// The drop-down itself, in place of the sidebar's "rust-bot" title.
#[component]
pub fn BotSwitcherSelect(switcher: BotSwitcher) -> impl IntoView {
    let BotSwitcher {
        current,
        bots,
        on_switch,
    } = switcher;
    let current = StoredValue::new(current);
    view! {
        <select
            aria-label="Switch Bot"
            title="Switch Bot"
            class="min-w-0 max-w-full truncate rounded-md border-0 bg-transparent py-0.5 pl-0 pr-6 text-base font-semibold text-slate-900 hover:bg-slate-100 focus:outline-none focus:ring-2 focus:ring-slate-300"
            prop:value=move || current.get_value()
            on:change=move |event| {
                let chosen = event_target_value(&event);
                if chosen != current.get_value() {
                    on_switch.run(chosen);
                }
            }
        >
            {move || {
                bot_switcher_options(&current.get_value(), &bots.get())
                    .into_iter()
                    .map(|option| {
                        view! {
                            <option value=option.value selected=option.selected>
                                {option.label}
                            </option>
                        }
                    })
                    .collect_view()
            }}
        </select>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(name: &str, title: &str, state: &str) -> BotChoice {
        BotChoice {
            name: name.to_string(),
            title: title.to_string(),
            description: String::new(),
            state: state.to_string(),
        }
    }

    #[test]
    fn every_bot_is_listed_with_the_current_one_selected() {
        let options = bot_switcher_options(
            "beta",
            &[
                bot("alpha", "Alpha", "running"),
                bot("beta", "Beta", "running"),
            ],
        );
        let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, ["Alpha", "Beta", "All Bots…"]);
        assert!(options[1].selected && !options[0].selected);
        assert_eq!(options[2].value, ALL_BOTS_VALUE);
    }

    #[test]
    fn bots_that_are_not_running_say_so() {
        let options = bot_switcher_options(
            "alpha",
            &[bot("alpha", "", "running"), bot("beta", "Beta", "stopped")],
        );
        assert_eq!(options[0].label, "alpha");
        assert_eq!(options[1].label, "Beta (stopped)");
    }

    #[test]
    fn the_current_bot_is_listed_before_the_roster_loads() {
        let options = bot_switcher_options("alpha", &[]);
        assert_eq!(
            options[0],
            BotOption {
                value: "alpha".into(),
                label: "alpha".into(),
                selected: true
            }
        );
        assert_eq!(options.len(), 2);
    }
}
