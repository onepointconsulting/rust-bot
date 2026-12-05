//! Client-side rendering of Mermaid diagrams.
//!
//! [`crate::markdown::render`] emits an inert `.mermaid-block` per
//! ```` ```mermaid ```` fence. After the HTML is in the DOM,
//! [`render_pending_diagrams`] turns each pending preview into an SVG by
//! calling the vendored Mermaid bundle (loaded lazily by
//! `assets/mermaid/mermaid-init.js`, `securityLevel: "strict"`). The
//! diagram source is only ever passed as text.

use std::cell::RefCell;
use std::collections::HashMap;

use leptos::task::spawn_local;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::Element;

const PENDING_PREVIEW_SELECTOR: &str = r#".mermaid-block__preview[data-mermaid-state="pending"]"#;
const STATE_ATTRIBUTE: &str = "data-mermaid-state";
const VIEW_ATTRIBUTE: &str = "data-view";

#[wasm_bindgen]
extern "C" {
    /// `window.__mermaidRender(source) -> Promise<string>` from the JS shim.
    #[wasm_bindgen(js_namespace = window, js_name = __mermaidRender, catch)]
    fn mermaid_render(source: &str) -> Result<js_sys::Promise, JsValue>;
}

/// Source-text → SVG memo so DOM resets (streaming updates, session
/// switches) restore diagrams without re-running Mermaid.
#[derive(Default)]
struct SvgCache {
    svg_by_source: HashMap<String, String>,
}

impl SvgCache {
    fn get(&self, source: &str) -> Option<&String> {
        self.svg_by_source.get(source)
    }

    fn insert(&mut self, source: String, svg: String) {
        self.svg_by_source.insert(source, svg);
    }
}

thread_local! {
    static SVG_CACHE: RefCell<SvgCache> = RefCell::new(SvgCache::default());
}

/// True when the JS shim script loaded and exposed `__mermaidRender`.
pub fn is_available() -> bool {
    web_sys::window()
        .and_then(|window| {
            js_sys::Reflect::get(&window, &JsValue::from_str("__mermaidRender")).ok()
        })
        .is_some_and(|value| value.is_function())
}

/// Switch a `.mermaid-block` between `preview`, `code` and `error` views.
pub fn set_block_view(block: &Element, view: &str) {
    let _ = block.set_attribute(VIEW_ATTRIBUTE, view);
}

/// Render every still-pending diagram below `root`. Each preview is claimed
/// (`rendering`) synchronously so repeated calls never double-render.
pub fn render_pending_diagrams(root: &Element) {
    let Ok(previews) = root.query_selector_all(PENDING_PREVIEW_SELECTOR) else {
        return;
    };
    for index in 0..previews.length() {
        let Some(preview) = previews
            .item(index)
            .and_then(|node| node.dyn_into::<Element>().ok())
        else {
            continue;
        };
        let Some(source) = diagram_source(&preview) else {
            continue;
        };
        let _ = preview.set_attribute(STATE_ATTRIBUTE, "rendering");
        if let Some(svg) = SVG_CACHE.with(|cache| cache.borrow().get(&source).cloned()) {
            show_diagram(&preview, &svg);
            continue;
        }
        spawn_local(async move {
            match render_source(&source).await {
                Ok(svg) => {
                    SVG_CACHE.with(|cache| cache.borrow_mut().insert(source, svg.clone()));
                    show_diagram(&preview, &svg);
                }
                Err(message) => show_error(&preview, &message),
            }
        });
    }
}

/// Mermaid source: the `<code>` text of the block containing `preview`.
fn diagram_source(preview: &Element) -> Option<String> {
    let block = preview.closest(".mermaid-block").ok().flatten()?;
    let code = block
        .query_selector(".mermaid-block__source code")
        .ok()
        .flatten()?;
    code.text_content()
}

async fn render_source(source: &str) -> Result<String, String> {
    if !is_available() {
        return Err("Mermaid renderer is not available".to_string());
    }
    let promise = mermaid_render(source).map_err(describe_js_error)?;
    let svg = JsFuture::from(promise).await.map_err(describe_js_error)?;
    svg.as_string()
        .ok_or_else(|| "Mermaid returned no SVG".to_string())
}

fn describe_js_error(error: JsValue) -> String {
    js_sys::Reflect::get(&error, &JsValue::from_str("message"))
        .ok()
        .and_then(|message| message.as_string())
        .or_else(|| error.as_string())
        .unwrap_or_else(|| "Unknown Mermaid error".to_string())
}

/// SVG comes from Mermaid in strict mode, never from the message text.
fn show_diagram(preview: &Element, svg: &str) {
    preview.set_inner_html(svg);
    let _ = preview.set_attribute(STATE_ATTRIBUTE, "done");
}

/// Show the error text and expose the source so the block is never blank.
fn show_error(preview: &Element, message: &str) {
    preview.set_text_content(Some(message));
    let _ = preview.set_attribute(STATE_ATTRIBUTE, "error");
    if let Ok(Some(block)) = preview.closest(".mermaid-block") {
        set_block_view(&block, "error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_returns_inserted_svg_for_same_source() {
        let mut cache = SvgCache::default();
        assert!(cache.get("graph TD").is_none());
        cache.insert("graph TD".to_string(), "<svg/>".to_string());
        assert_eq!(cache.get("graph TD").map(String::as_str), Some("<svg/>"));
        assert!(cache.get("graph LR").is_none());
    }
}
