use leptos::prelude::*;
use leptos::task::spawn_local;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::Element;

use crate::components::message_bubble::IconClose;
use crate::markdown;
use crate::mermaid;

fn copy_text_to_clipboard(text: &str) -> Result<js_sys::Promise, String> {
    let window = web_sys::window().ok_or_else(|| "No window".to_string())?;
    let clipboard = window.navigator().clipboard();
    Ok(clipboard.write_text(text))
}

fn element_from_event_target(target: &web_sys::EventTarget) -> Option<Element> {
    target.dyn_ref::<Element>().cloned().or_else(|| {
        target
            .dyn_ref::<web_sys::Node>()
            .and_then(web_sys::Node::parent_element)
    })
}

/// Copy the `<pre><code>` body of the nearest `.code-block`. The chrome is
/// static HTML from [`markdown::render`], so clicks are handled here by
/// delegation rather than per-button Leptos listeners.
fn copy_code_block_from_button(button: &Element) {
    let Ok(Some(block)) = button.closest(".code-block") else {
        return;
    };
    let Ok(Some(code)) = block.query_selector("pre code") else {
        return;
    };
    let Some(text) = code.text_content() else {
        return;
    };
    if button.get_attribute("data-busy").as_deref() == Some("1") {
        return;
    }
    let _ = button.set_attribute("data-busy", "1");
    let previous = button.text_content();
    button.set_text_content(Some("Copied"));

    let button = button.clone();
    spawn_local(async move {
        let copied = match copy_text_to_clipboard(&text) {
            Ok(promise) => JsFuture::from(promise).await.is_ok(),
            Err(_) => false,
        };
        if !copied {
            button.set_text_content(previous.as_deref());
            let _ = button.remove_attribute("data-busy");
            return;
        }
        if let Some(window) = web_sys::window() {
            let reset = Closure::once(move || {
                button.set_text_content(previous.as_deref());
                let _ = button.remove_attribute("data-busy");
            });
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                reset.as_ref().unchecked_ref(),
                1500,
            );
            reset.forget();
        }
    });
}

/// Toggle a `.mermaid-block` between Preview and Code when `tab` is clicked.
fn select_mermaid_tab(tab: &Element) {
    let Ok(Some(block)) = tab.closest(".mermaid-block") else {
        return;
    };
    if let Some(view) = tab.get_attribute("data-view") {
        mermaid::set_block_view(&block, &view);
    }
}

/// SVG markup of the rendered diagram when `element` is inside a finished
/// `.mermaid-block__preview`; `None` for pending/error previews and anything
/// else, so only real diagrams open the lightbox.
fn rendered_diagram_svg(element: &Element) -> Option<String> {
    let preview = element
        .closest(r#".mermaid-block__preview[data-mermaid-state="done"]"#)
        .ok()
        .flatten()?;
    Some(preview.inner_html())
}

/// Renders Markdown as sanitized HTML inside a `.markdown`-styled `<div>`.
///
/// Click handling for fenced-block Copy buttons and Mermaid tabs is
/// delegated on this container: those buttons are part of the `inner_html`
/// string, not Leptos nodes, so they have no component-level `on:click`.
///
/// Mermaid diagrams are rendered after each HTML update, except while
/// `streaming` is true (half-written diagrams would only produce errors).
#[component]
pub fn MarkdownView(
    #[prop(into)] source: Signal<String>,
    #[prop(into, optional)] streaming: Signal<bool>,
) -> impl IntoView {
    let html_string = Memo::new(move |_| markdown::render(&source.get()));
    let container: NodeRef<leptos::html::Div> = NodeRef::new();
    // SVG markup of the diagram currently enlarged in the lightbox. It comes
    // from Mermaid's strict-mode output (see `mermaid.rs`), never from
    // message text.
    let lightbox_svg: RwSignal<Option<String>> = RwSignal::new(None);
    let lightbox_panel: NodeRef<leptos::html::Div> = NodeRef::new();

    Effect::new(move |_| {
        if lightbox_svg.get().is_none() {
            return;
        }
        if let Some(panel) = lightbox_panel.get() {
            let _ = panel.focus();
        }
    });

    Effect::new(move |_| {
        html_string.track();
        if streaming.get() {
            return;
        }
        if let Some(root) = container.get() {
            mermaid::render_pending_diagrams(&root);
        }
    });

    view! {
        <div
            class="markdown"
            node_ref=container
            inner_html=move || html_string.get()
            on:click=move |ev| {
                let Some(target) = ev.target() else {
                    return;
                };
                let Some(element) = element_from_event_target(&target) else {
                    return;
                };
                if let Ok(Some(tab)) = element.closest(".mermaid-block__tab") {
                    select_mermaid_tab(&tab);
                    return;
                }
                if let Some(svg) = rendered_diagram_svg(&element) {
                    lightbox_svg.set(Some(svg));
                    return;
                }
                let Ok(Some(button)) = element.closest(".code-block__copy") else {
                    return;
                };
                copy_code_block_from_button(&button);
            }
        ></div>
        <Show when=move || lightbox_svg.get().is_some()>
            <div class="fixed inset-0 z-[60] flex items-center justify-center p-4">
                <div
                    class="absolute inset-0 bg-slate-900/80"
                    aria-hidden="true"
                    on:click=move |_| lightbox_svg.set(None)
                ></div>
                <div
                    node_ref=lightbox_panel
                    role="dialog"
                    aria-modal="true"
                    aria-label="Diagram preview"
                    tabindex="-1"
                    class="mermaid-lightbox"
                    on:keydown=move |ev| {
                        if ev.key() == "Escape" {
                            lightbox_svg.set(None);
                        }
                    }
                >
                    <div class="mermaid-lightbox__scroll">
                        <div
                            class="mermaid-lightbox__diagram"
                            inner_html=move || lightbox_svg.get().unwrap_or_default()
                        ></div>
                    </div>
                    <button
                        type="button"
                        aria-label="Close diagram preview"
                        class="absolute -top-3 -right-3 flex h-8 w-8 items-center justify-center rounded-full bg-white text-slate-600 shadow-lg transition hover:bg-slate-100 hover:text-slate-900"
                        on:click=move |_| lightbox_svg.set(None)
                    >
                        <IconClose />
                    </button>
                </div>
            </div>
        </Show>
    }
}
