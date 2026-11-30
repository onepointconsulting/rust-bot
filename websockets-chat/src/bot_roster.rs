//! The page at `/` when this app is served by a Bot supervisor
//! (`rust-bot bots serve`): sign in once, then pick a Bot.
//!
//! [`Root`] decides what the page is:
//! - `/bots/<name>/...`: the chat ([`App`]) with that Bot.
//! - anything else: ask the supervisor for its roster. A supervisor answers
//!   with the roster (signed in) or a JSON 401 (not signed in yet); a plain
//!   gateway answers neither, and the page is the chat exactly as before.
//!
//! Signing in goes to `/supervisor/v1/login`, which the supervisor forwards
//! to any running Bot. The token is stored where every Bot's chat page finds
//! it, because all Bots share their users and keys.

use std::time::Duration;

use gloo_net::http::Request;
use gloo_storage::{SessionStorage, Storage as _};
use leptos::prelude::*;
use leptos::task::spawn_local;

use chat_ui::api::{api_url, login};
use chat_ui::components::LoginForm;
use chat_ui::models::BotChoice;

use crate::app::App;
use crate::bot_base::{self, SUPERVISOR_PREFIX};
use crate::storage_keys::{EMAIL_STORAGE_KEY, TOKEN_STORAGE_KEY};

/// How often the roster page refreshes the Bots' states.
const ROSTER_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// What `GET /supervisor/v1/bots` says about the page's server.
#[derive(Debug, Clone, PartialEq)]
pub enum RosterProbe {
    /// A supervisor, and the token was accepted.
    Roster(Vec<BotChoice>),
    /// A supervisor, but there is no valid token.
    LoginRequired,
    /// Not a supervisor: a plain gateway (or the request failed).
    NotASupervisor,
}

/// Classify the roster response. Only a supervisor answers with a JSON roster
/// or a JSON 401; a plain gateway serves its web UI (HTML) for unknown paths.
pub fn classify_roster_response(status: u16, content_type: &str, body: &str) -> RosterProbe {
    let is_json = content_type.contains("application/json");
    match status {
        200 if is_json => serde_json::from_str::<Vec<BotChoice>>(body)
            .map(RosterProbe::Roster)
            .unwrap_or(RosterProbe::NotASupervisor),
        401 if is_json => RosterProbe::LoginRequired,
        _ => RosterProbe::NotASupervisor,
    }
}

/// Ask the page's server for the Bot roster with `token`.
pub async fn fetch_roster(token: Option<&str>) -> RosterProbe {
    let mut request = Request::get(&api_url(SUPERVISOR_PREFIX, "/v1/bots"));
    if let Some(token) = token {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let Ok(response) = request.send().await else {
        return RosterProbe::NotASupervisor;
    };
    let status = response.status();
    let content_type = response.headers().get("content-type").unwrap_or_default();
    let body = response.text().await.unwrap_or_default();
    classify_roster_response(status, &content_type, &body)
}

fn stored_token() -> Option<String> {
    SessionStorage::get::<String>(TOKEN_STORAGE_KEY).ok()
}

fn forget_sign_in() {
    SessionStorage::delete(TOKEN_STORAGE_KEY);
    SessionStorage::delete(EMAIL_STORAGE_KEY);
}

/// The whole page: a Bot's chat, the supervisor's roster, or a plain gateway's chat.
#[component]
pub fn Root() -> impl IntoView {
    if bot_base::page_bot().is_some() {
        return view! { <App /> }.into_any();
    }
    view! { <RosterGate /> }.into_any()
}

/// `/` without a Bot in the path: the roster behind a supervisor, the chat otherwise.
#[component]
fn RosterGate() -> impl IntoView {
    // `None` until the first answer.
    let probe = RwSignal::new(None::<RosterProbe>);
    let refresh = move || {
        spawn_local(async move {
            let answer = fetch_roster(stored_token().as_deref()).await;
            if answer == RosterProbe::LoginRequired {
                // An expired or foreign token: sign in again.
                forget_sign_in();
            }
            probe.set(Some(answer));
        });
    };
    refresh();
    // Keep the Bots' states current while the roster is on screen.
    set_interval(
        move || {
            if matches!(probe.get_untracked(), Some(RosterProbe::Roster(_))) {
                refresh();
            }
        },
        ROSTER_REFRESH_INTERVAL,
    );

    view! {
        {move || match probe.get() {
            None => view! { <RosterLoading /> }.into_any(),
            Some(RosterProbe::NotASupervisor) => view! { <App /> }.into_any(),
            Some(RosterProbe::LoginRequired) => {
                view! { <RosterSignIn on_signed_in=move || refresh() /> }.into_any()
            }
            Some(RosterProbe::Roster(bots)) => {
                let sign_out = move || {
                    forget_sign_in();
                    probe.set(Some(RosterProbe::LoginRequired));
                };
                view! { <RosterPage bots=bots on_sign_out=sign_out /> }.into_any()
            }
        }}
    }
}

#[component]
fn RosterLoading() -> impl IntoView {
    view! {
        <div
            role="status"
            aria-live="polite"
            class="flex min-h-screen flex-col items-center justify-center gap-3 text-slate-600"
        >
            <div class="h-8 w-8 animate-spin rounded-full border-4 border-slate-200 border-t-slate-900"></div>
            <div>"Loading…"</div>
        </div>
    }
}

/// Sign in once for every Bot.
#[component]
fn RosterSignIn(on_signed_in: impl Fn() + 'static + Copy) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let pending = RwSignal::new(false);
    let submit = move |email: String, password: String| {
        error.set(None);
        pending.set(true);
        spawn_local(async move {
            match login(SUPERVISOR_PREFIX, &email, &password).await {
                Ok(token) => {
                    let _ = SessionStorage::set(TOKEN_STORAGE_KEY, &token);
                    let _ = SessionStorage::set(EMAIL_STORAGE_KEY, &email);
                    on_signed_in();
                }
                Err(err) => error.set(Some(err.to_string())),
            }
            pending.set(false);
        });
    };
    view! {
        <div class="min-h-screen bg-slate-50">
            <LoginForm
                error=Signal::derive(move || error.get())
                pending=Signal::derive(move || pending.get())
                on_submit=submit
                on_minimize=|| ()
                show_minimize=false
                centered=true
            />
        </div>
    }
}

/// The roster: one card per Bot. A running Bot's card opens its chat.
#[component]
fn RosterPage(bots: Vec<BotChoice>, on_sign_out: impl Fn() + 'static + Copy) -> impl IntoView {
    let email = SessionStorage::get::<String>(EMAIL_STORAGE_KEY).ok();
    let cards = if bots.is_empty() {
        view! {
            <p class="rounded-xl border border-dashed border-slate-300 p-6 text-center text-sm text-slate-500">
                "No Bots yet. Create one with "
                <code class="rounded bg-slate-100 px-1">"rust-bot bots create <name>"</code>
                "."
            </p>
        }
        .into_any()
    } else {
        bots.into_iter()
            .map(|bot| view! { <BotCard bot=bot /> })
            .collect_view()
            .into_any()
    };
    view! {
        <main class="min-h-screen bg-slate-50 px-4 py-10">
            <div class="mx-auto flex max-w-2xl flex-col gap-6">
                <header class="flex items-center justify-between gap-4">
                    <div>
                        <h1 class="text-2xl font-semibold text-slate-900">"Bots"</h1>
                        <p class="text-sm text-slate-500">"Pick a Bot to chat with."</p>
                    </div>
                    <div class="flex items-center gap-3 text-sm text-slate-500">
                        {email.map(|email| view! { <span class="truncate">{email}</span> })}
                        <button
                            type="button"
                            class="rounded-full border border-slate-300 px-3 py-1 text-slate-700 hover:bg-slate-100"
                            on:click=move |_| on_sign_out()
                        >
                            "Sign out"
                        </button>
                    </div>
                </header>
                <div class="grid gap-3 sm:grid-cols-2">{cards}</div>
            </div>
        </main>
    }
}

/// A Bot's card; only a running Bot can be opened.
#[component]
fn BotCard(bot: BotChoice) -> impl IntoView {
    let running = bot.is_running();
    let page = bot_base::bot_page_path(&bot.name);
    let state_class = if running {
        "rounded-full bg-emerald-100 px-2 py-0.5 text-xs font-medium text-emerald-800"
    } else {
        "rounded-full bg-slate-200 px-2 py-0.5 text-xs font-medium text-slate-600"
    };
    view! {
        <button
            type="button"
            disabled=!running
            title=if running { format!("Chat with {}", bot.display_title()) } else { format!("{} is {}", bot.display_title(), bot.state) }
            class="flex flex-col gap-2 rounded-xl bg-white p-4 text-left shadow-sm ring-1 ring-slate-200 transition hover:ring-slate-400 disabled:cursor-not-allowed disabled:opacity-60 disabled:hover:ring-slate-200"
            on:click=move |_| bot_base::navigate_to(&page)
        >
            <span class="flex items-center justify-between gap-2">
                <span class="truncate font-semibold text-slate-900">{bot.display_title().to_string()}</span>
                <span class=state_class>{bot.state.clone()}</span>
            </span>
            <span class="font-mono text-xs text-slate-400">{bot.name.clone()}</span>
            {(!bot.description.is_empty())
                .then(|| view! { <span class="text-sm text-slate-600">{bot.description.clone()}</span> })}
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &str = "application/json";

    #[test]
    fn a_json_roster_is_a_supervisor_roster() {
        let body = r#"[{"name":"alpha","title":"Alpha","description":"","enabled":true,"state":"running"}]"#;
        match classify_roster_response(200, JSON, body) {
            RosterProbe::Roster(bots) => assert_eq!(bots[0].name, "alpha"),
            other => panic!("expected a roster, got {other:?}"),
        }
    }

    #[test]
    fn a_json_401_asks_for_sign_in() {
        let body = r#"{"error":{"message":"a bearer token is required","code":401}}"#;
        assert_eq!(
            classify_roster_response(401, "application/json; charset=utf-8", body),
            RosterProbe::LoginRequired
        );
    }

    #[test]
    fn a_plain_gateway_is_not_a_supervisor() {
        // Its web UI fallback answers unknown paths with index.html.
        assert_eq!(
            classify_roster_response(200, "text/html", "<!DOCTYPE html>"),
            RosterProbe::NotASupervisor
        );
        assert_eq!(
            classify_roster_response(404, "", ""),
            RosterProbe::NotASupervisor
        );
        assert_eq!(
            classify_roster_response(401, "text/plain", "Unauthorized"),
            RosterProbe::NotASupervisor
        );
        assert_eq!(
            classify_roster_response(200, JSON, r#"{"not":"a roster"}"#),
            RosterProbe::NotASupervisor
        );
    }
}
