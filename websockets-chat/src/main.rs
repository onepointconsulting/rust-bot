mod api;
mod app;
mod bot_base;
mod bot_roster;
mod components;
mod protocol;
mod shortcuts;
mod sso_handoff;
mod state;
mod storage_keys;

use bot_roster::Root;
use leptos::mount::mount_to;
use leptos::prelude::document;
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

fn main() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Warn);

    // Same `#rust-bot-chat` mount id as `web-chat`, intentionally: this app
    // is a drop-in swap for it in any host page.
    let el = document()
        .get_element_by_id("rust-bot-chat")
        .expect("missing #rust-bot-chat")
        .unchecked_into::<HtmlElement>();

    // Remove the static "Loading chat…" placeholder from index.html; `mount_to`
    // appends rather than replaces, so it would otherwise stay visible.
    el.set_inner_html("");

    // `Root` picks the page: a Bot supervisor's roster, or the chat.
    mount_to(el, Root).forget();
}
