use leptos::html::{Input, Textarea};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use web_sys::{File, FileList, HtmlInputElement, HtmlTextAreaElement};

use crate::models::{
    format_compact_tokens, split_tools_by_availability, ImageAttachment, OutgoingMessage,
    SessionTokenUsage, SkillSummary, ToolExposure, ToolSummary,
};

const MAX_TEXTAREA_HEIGHT_PX: f64 = 160.0;
/// Client-side guard against attaching huge images before base64 encoding.
const MAX_ATTACHMENT_BYTES: f64 = 8.0 * 1024.0 * 1024.0;

fn resize_textarea(el: &HtmlTextAreaElement) {
    // Collapse first so scrollHeight reflects the real content height.
    // Fully-qualify HtmlElement::style so Leptos's ElementExt::style doesn't win.
    let style = web_sys::HtmlElement::style(el);
    let _ = style.set_property("height", "auto");
    let height = el.scroll_height() as f64;
    let capped = height.min(MAX_TEXTAREA_HEIGHT_PX);
    let _ = style.set_property("height", &format!("{capped}px"));
    let overflow = if height > MAX_TEXTAREA_HEIGHT_PX {
        "auto"
    } else {
        "hidden"
    };
    let _ = style.set_property("overflow-y", overflow);
}

/// Write `value` onto the textarea (when it differs) and then remeasure.
///
/// `prop:value` may not have flushed yet when `send()` or a `draft` Effect
/// runs, so measuring without this keeps the previous multi-line `scrollHeight`.
fn sync_textarea_value_and_resize(el: &HtmlTextAreaElement, value: &str) {
    if el.value() != value {
        el.set_value(value);
    }
    resize_textarea(el);
}

/// `true` when a composer keydown should recall the previous message:
/// plain ArrowUp (no Shift/Ctrl/Alt/Meta), not mid IME composition,
/// and the field is empty (so the caret is at position 0).
///
/// Requiring an empty field means a half-typed draft is never overwritten and
/// Up keeps its normal caret behaviour whenever there is text to move through.
fn should_recall_previous_message(
    key: &str,
    has_modifier: bool,
    is_composing: bool,
    current_draft: &str,
) -> bool {
    key == "ArrowUp" && !has_modifier && !is_composing && current_draft.is_empty()
}

/// Put `previous_message_text` into the composer and place the caret at its end.
///
/// The value is written onto the textarea immediately (rather than waiting
/// for `prop:value` to flush) so the selection can be set right away; DOM
/// selection offsets count UTF-16 code units, hence `encode_utf16`.
fn recall_previous_message_into(
    el: &HtmlTextAreaElement,
    draft: RwSignal<String>,
    previous_message_text: &str,
) {
    draft.set(previous_message_text.to_string());
    sync_textarea_value_and_resize(el, previous_message_text);
    let caret_offset = previous_message_text.encode_utf16().count() as u32;
    let _ = el.set_selection_range(caret_offset, caret_offset);
}

/// Read a `File`'s bytes as a `data:` URL and hand the result to `on_loaded`.
fn read_file_as_data_url(file: File, on_loaded: impl Fn(String) + 'static) {
    let Ok(reader) = web_sys::FileReader::new() else {
        return;
    };
    let reader_for_closure = reader.clone();
    let onload = Closure::wrap(Box::new(move |_event: web_sys::ProgressEvent| {
        if let Ok(result) = reader_for_closure.result() {
            if let Some(data_url) = result.as_string() {
                on_loaded(data_url);
            }
        }
    }) as Box<dyn FnMut(web_sys::ProgressEvent)>);
    reader.set_onload(Some(onload.as_ref().unchecked_ref()));
    onload.forget();
    let _ = reader.read_as_data_url(&file);
}

/// Validate a single file (must be an image within the size cap) and, once
/// read, append it to `attachments`.
fn queue_image_file(file: File, attachments: RwSignal<Vec<ImageAttachment>>) {
    use web_sys::Blob;

    let blob: &Blob = file.as_ref();
    if !blob.type_().starts_with("image/") {
        return;
    }
    if blob.size() > MAX_ATTACHMENT_BYTES {
        return;
    }
    let name = file.name();
    let label = if name.is_empty() { None } else { Some(name) };
    read_file_as_data_url(file, move |data_url| {
        let label = label.clone();
        attachments.update(|list| {
            list.push(ImageAttachment {
                url: data_url,
                label,
            });
        });
    });
}

/// Validate and queue every image file found in a `FileList` (file input or drop).
fn queue_image_files(files: FileList, attachments: RwSignal<Vec<ImageAttachment>>) {
    for index in 0..files.length() {
        if let Some(file) = files.get(index) {
            queue_image_file(file, attachments);
        }
    }
}

/// Snapshot pending attachments with their index, for the chip list `<For>`.
/// Pulled into a plain function (rather than inline turbofish in the view!
/// macro) since `::<Vec<_>>` angle brackets confuse the view! tag parser.
fn indexed_attachments(
    attachments: RwSignal<Vec<ImageAttachment>>,
) -> Vec<(usize, ImageAttachment)> {
    attachments.get().into_iter().enumerate().collect()
}

/// Model-preset drop-up trigger + menu, rendered on the toolbar row under
/// the composer. Opens **upward** (`bottom-full`) since the composer sits at
/// the bottom of the chat — same overlay + click-outside pattern as
/// [`crate::components::ChatHeaderActions`]'s mobile menu, just flipped.
///
/// Absent entirely (not just disabled) when `presets` is empty: `web-chat`
/// passes no picker props at all, and an older/HTTP gateway with no catalog
/// yet shouldn't show a trigger with nothing to pick.
#[component]
fn ModelPresetPicker(
    presets: Signal<Vec<String>>,
    selected: Signal<String>,
    on_select: Callback<String>,
) -> impl IntoView {
    let menu_open = RwSignal::new(false);

    view! {
        <Show when=move || !presets.get().is_empty()>
            <div class="relative">
                <button
                    type="button"
                    aria-haspopup="menu"
                    aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                    class="flex items-center gap-1 rounded-full px-2.5 py-1 text-xs font-medium text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                    on:click=move |_| menu_open.update(|open| *open = !*open)
                >
                    <span>{move || selected.get()}</span>
                    <svg
                        xmlns="http://www.w3.org/2000/svg"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        class="h-3 w-3"
                        aria-hidden="true"
                    >
                        <path d="m18 15-6-6-6 6" />
                    </svg>
                </button>
                <div class=move || {
                    if menu_open.get() { "block" } else { "hidden" }
                }>
                    <div
                        class="fixed inset-0 z-10"
                        aria-hidden="true"
                        on:click=move |_| menu_open.set(false)
                    ></div>
                    <div
                        role="menu"
                        class="absolute bottom-full z-20 mb-1 w-40 overflow-hidden rounded-xl bg-white py-1 shadow-lg ring-1 ring-slate-200"
                    >
                        <For
                            each=move || presets.get()
                            key=|name| name.clone()
                            let(name)
                        >
                            {
                                let name_for_click = name.clone();
                                let name_for_check = name.clone();
                                view! {
                                    <button
                                        type="button"
                                        role="menuitem"
                                        class="flex w-full items-center justify-between gap-2.5 px-3 py-2 text-left text-sm font-medium text-slate-700 hover:bg-slate-50"
                                        on:click=move |_| {
                                            menu_open.set(false);
                                            on_select.run(name_for_click.clone());
                                        }
                                    >
                                        <span>{name.clone()}</span>
                                        <Show when=move || selected.get() == name_for_check>
                                            <span aria-hidden="true">"\u{2713}"</span>
                                        </Show>
                                    </button>
                                }
                            }
                        </For>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// Display text for an agent-mode wire value: `no_mcp` reads as "no mcp".
fn agent_mode_label(mode: &str) -> String {
    mode.replace('_', " ")
}

#[component]
fn AgentModePicker(selected: Signal<String>, on_select: Callback<String>) -> impl IntoView {
    let menu_open = RwSignal::new(false);
    // Wire values; `agent_mode_label` renders them for display.
    let modes = vec![
        "standard".to_string(),
        "minimal".to_string(),
        "no_mcp".to_string(),
    ];

    view! {
        <div class="relative">
            <button
                type="button"
                aria-haspopup="menu"
                aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                aria-label="Agent mode"
                title="Agent mode"
                class="flex items-center gap-1 rounded-full px-2.5 py-1 text-xs font-medium text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                on:click=move |_| menu_open.update(|open| *open = !*open)
            >
                <span>{move || agent_mode_label(&selected.get())}</span>
                <svg
                    xmlns="http://www.w3.org/2000/svg"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    class="h-3 w-3"
                    aria-hidden="true"
                >
                    <path d="m18 15-6-6-6 6" />
                </svg>
            </button>
            <div class=move || { if menu_open.get() { "block" } else { "hidden" } }>
                <div
                    class="fixed inset-0 z-10"
                    aria-hidden="true"
                    on:click=move |_| menu_open.set(false)
                ></div>
                <div
                    role="menu"
                    class="absolute bottom-full z-20 mb-1 w-40 overflow-hidden rounded-xl bg-white py-1 shadow-lg ring-1 ring-slate-200"
                >
                    <For
                        each=move || modes.clone()
                        key=|name| name.clone()
                        let(name)
                    >
                        {
                            let name_for_click = name.clone();
                            let name_for_check = name.clone();
                            view! {
                                <button
                                    type="button"
                                    role="menuitem"
                                    class="flex w-full items-center justify-between gap-2.5 px-3 py-2 text-left text-sm font-medium text-slate-700 hover:bg-slate-50"
                                    on:click=move |_| {
                                        menu_open.set(false);
                                        on_select.run(name_for_click.clone());
                                    }
                                >
                                    <span>{agent_mode_label(&name)}</span>
                                    <Show when=move || selected.get() == name_for_check>
                                        <span aria-hidden="true">"\u{2713}"</span>
                                    </Show>
                                </button>
                            }
                        }
                    </For>
                </div>
            </div>
        </div>
    }
}

/// Compact `"38.6K in · 412 out"` summary for the chip trigger. A field the
/// provider never reported renders as `?` rather than `0`, matching
/// [`SessionTokenUsage`]'s "missing is not zero" convention.
fn usage_summary_text(usage: SessionTokenUsage) -> String {
    let input = usage
        .prompt_tokens()
        .map(format_compact_tokens)
        .unwrap_or_else(|| "?".to_string());
    let output = usage
        .output_tokens
        .map(format_compact_tokens)
        .unwrap_or_else(|| "?".to_string());
    format!("{input} in · {output} out")
}

fn format_usd(amount: f64) -> String {
    format!("${amount:.6}")
}

/// Labeled rows for the popup detail list — only fields the provider
/// actually reported, in roughly the order they were incurred.
fn usage_detail_rows(usage: SessionTokenUsage) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(v) = usage.input_tokens {
        rows.push(("Input", v.to_string()));
    }
    if let Some(v) = usage.cache_creation_input_tokens {
        rows.push(("Cache write", v.to_string()));
    }
    if let Some(v) = usage.cache_read_input_tokens {
        rows.push(("Cache read", v.to_string()));
    }
    if let Some(v) = usage.output_tokens {
        rows.push(("Output", v.to_string()));
    }
    if let Some(v) = usage.reasoning_tokens {
        rows.push(("Reasoning", v.to_string()));
    }
    if let Some(v) = usage.total_tokens() {
        rows.push(("Total tokens", v.to_string()));
    }
    if let Some(v) = usage.input_cost {
        rows.push(("Input cost", format_usd(v)));
    }
    if let Some(v) = usage.output_cost {
        rows.push(("Output cost", format_usd(v)));
    }
    if let Some(v) = usage.total_cost() {
        rows.push(("Total cost", format_usd(v)));
    }
    rows
}

/// Session usage drop-up, rendered on the toolbar row right after
/// [`ModelPresetPicker`]. Absent entirely (not just disabled) once `usage`
/// resolves to `None`/empty — a brand new chat, or an older gateway that
/// doesn't send `token_usage` yet — same reasoning as the preset picker's
/// own `Show`.
///
/// Two triggers share one drop-up: a text chip on `sm+` (desktop) and an
/// icon-only button below `sm` (mobile), toggled by the same `menu_open`
/// signal — see the component doc for [`crate::components::ChatHeaderActions`]
/// for the equivalent desktop/mobile split elsewhere in this crate.
#[component]
fn SessionUsageChip(usage: Signal<Option<SessionTokenUsage>>) -> impl IntoView {
    let menu_open = RwSignal::new(false);
    let has_usage = move || usage.get().is_some_and(|u| !u.is_empty());

    view! {
        <Show when=has_usage>
            <div class="relative">
                <button
                    type="button"
                    aria-haspopup="menu"
                    aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                    class="hidden items-center gap-1 rounded-full px-2.5 py-1 text-xs font-medium text-slate-500 hover:bg-slate-100 hover:text-slate-700 sm:flex"
                    on:click=move |_| menu_open.update(|open| *open = !*open)
                >
                    <span>{move || usage.get().map(usage_summary_text).unwrap_or_default()}</span>
                </button>
                <button
                    type="button"
                    aria-haspopup="menu"
                    aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                    aria-label="Session usage"
                    title="Session usage"
                    class="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-slate-500 hover:bg-slate-100 hover:text-slate-700 sm:hidden"
                    on:click=move |_| menu_open.update(|open| *open = !*open)
                >
                    <svg
                        xmlns="http://www.w3.org/2000/svg"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        class="h-4 w-4"
                        aria-hidden="true"
                    >
                        <path d="M3 3v18h18" />
                        <path d="M18 17V9" />
                        <path d="M13 17V5" />
                        <path d="M8 17v-3" />
                    </svg>
                </button>
                <div class=move || {
                    if menu_open.get() { "block" } else { "hidden" }
                }>
                    <div
                        class="fixed inset-0 z-10"
                        aria-hidden="true"
                        on:click=move |_| menu_open.set(false)
                    ></div>
                    <div
                        role="menu"
                        class="absolute bottom-full right-0 z-20 mb-1 w-56 max-w-[calc(100vw-1rem)] overflow-hidden sm:left-0 sm:right-auto rounded-xl bg-white py-2 shadow-lg ring-1 ring-slate-200"
                    >
                        <p class="px-3 pb-1 text-xs font-semibold uppercase tracking-wide text-slate-400">
                            "Session usage"
                        </p>
                        <For
                            each=move || usage.get().map(usage_detail_rows).unwrap_or_default()
                            key=|(label, value)| format!("{label}:{value}")
                            let((label, value))
                        >
                            <div class="flex items-center justify-between gap-3 px-3 py-1 text-sm text-slate-700">
                                <span class="text-slate-500">{label}</span>
                                <span class="font-medium">{value}</span>
                            </div>
                        </For>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// The composer text that runs skill `skill_name`: `/<name> ` with a trailing
/// space, ready for the user to type arguments after it.
fn skill_command_draft(skill_name: &str) -> String {
    format!("/{skill_name} ")
}

/// Skills drop-up, rendered on the toolbar row immediately before
/// [`ModelPresetPicker`]. Absent entirely (not just disabled) when `skills`
/// is empty — `web-chat` (no gateway skills protocol) never sets this, and
/// an older/HTTP gateway with no catalog yet shouldn't show a trigger with
/// nothing to browse. Choosing a skill puts `/<name> ` in the composer
/// (see [`skill_command_draft`]) so the user can add arguments and send it.
#[component]
fn SkillsPopup(skills: Signal<Vec<SkillSummary>>, draft: RwSignal<String>) -> impl IntoView {
    let menu_open = RwSignal::new(false);

    view! {
        <Show when=move || !skills.get().is_empty()>
            <div class="relative">
                <button
                    type="button"
                    aria-haspopup="menu"
                    aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                    aria-label="Skills"
                    title="Skills"
                    class="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                    on:click=move |_| menu_open.update(|open| *open = !*open)
                >
                    <svg
                        xmlns="http://www.w3.org/2000/svg"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                        stroke-linejoin="round"
                        class="h-4 w-4"
                        aria-hidden="true"
                    >
                        <path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z" />
                        <path d="M20 3v4" />
                        <path d="M22 5h-4" />
                        <path d="M4 17v2" />
                        <path d="M5 18H3" />
                    </svg>
                </button>
                <div class=move || {
                    if menu_open.get() { "block" } else { "hidden" }
                }>
                    <div
                        class="fixed inset-0 z-10"
                        aria-hidden="true"
                        on:click=move |_| menu_open.set(false)
                    ></div>
                    <div
                        role="menu"
                        class="absolute bottom-full left-0 z-20 mb-1 max-h-64 w-72 overflow-y-auto rounded-xl bg-white py-1 shadow-lg ring-1 ring-slate-200"
                    >
                        <p class="px-3 pb-1 pt-2 text-xs font-semibold uppercase tracking-wide text-slate-400">
                            "Skills"
                        </p>
                        <For
                            each=move || skills.get()
                            key=|skill| skill.name.clone()
                            let(skill)
                        >
                            <button
                                type="button"
                                role="menuitem"
                                class="block w-full px-3 py-2 text-left hover:bg-slate-50"
                                on:click={
                                    let command_draft = skill_command_draft(&skill.name);
                                    move |_| {
                                        draft.set(command_draft.clone());
                                        menu_open.set(false);
                                    }
                                }
                            >
                                <p class="text-sm font-medium text-slate-700">{skill.name.clone()}</p>
                                <p class="line-clamp-2 text-xs text-slate-500">{skill.description.clone()}</p>
                            </button>
                        </For>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// One row of the tools table: name, description, and a "loaded" badge for a tool
/// `tool_search` loaded in this chat. `first_line_only` shortens the description (used
/// for the on-demand list, where an MCP server may contribute many tools).
#[component]
fn ToolRow(tool: ToolSummary, first_line_only: bool) -> impl IntoView {
    let description = if first_line_only {
        tool.description
            .trim()
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    } else {
        tool.description.clone()
    };
    let loaded = tool.exposure == ToolExposure::Loaded;
    view! {
        <tr class="border-b border-slate-100 align-top last:border-0">
            <td class="break-words px-3 py-2 font-mono text-xs font-medium text-slate-700">
                {tool.name.clone()}
                <Show when=move || loaded>
                    <span class="ml-1 rounded bg-emerald-50 px-1 py-px font-sans text-[10px] font-medium text-emerald-700 ring-1 ring-emerald-200">
                        "loaded"
                    </span>
                </Show>
            </td>
            <td class="px-3 py-2 text-xs text-slate-500">{description}</td>
        </tr>
    }
}

/// Tools drop-up, rendered on the toolbar row right after [`SkillsPopup`].
/// A wrench button opens a table of tool name + description. Unlike the
/// skills popup it is always shown (the list is fetched on demand, so it is
/// legitimately empty before the first click): `on_open` fires each time the
/// popup opens so the caller can request the list for the chat's *current*
/// agent mode. Read-only.
///
/// The header counts the tools the model can call now. Deferred tools that are not
/// loaded yet are listed below, in a collapsed "Available on demand" group.
#[component]
fn ToolsPopup(tools: Signal<Vec<ToolSummary>>, on_open: Callback<()>) -> impl IntoView {
    let menu_open = RwSignal::new(false);
    let tool_groups = Memo::new(move |_| split_tools_by_availability(&tools.get()));
    let callable_tools = move || tool_groups.get().0;
    let on_demand_tools = move || tool_groups.get().1;

    view! {
        <div class="relative">
            <button
                type="button"
                aria-haspopup="dialog"
                aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                aria-label="Available tools"
                title="Available tools"
                class="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                on:click=move |_| {
                    let opening = !menu_open.get_untracked();
                    menu_open.set(opening);
                    if opening {
                        on_open.run(());
                    }
                }
            >
                <svg
                    xmlns="http://www.w3.org/2000/svg"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    class="h-4 w-4"
                    aria-hidden="true"
                >
                    <path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z" />
                </svg>
            </button>
            <div class=move || {
                if menu_open.get() { "block" } else { "hidden" }
            }>
                <div
                    class="fixed inset-0 z-10"
                    aria-hidden="true"
                    on:click=move |_| menu_open.set(false)
                ></div>
                <div
                    role="dialog"
                    aria-label=move || format!("Available tools ({})", callable_tools().len())
                    class="absolute bottom-full left-0 z-20 mb-1 max-h-72 w-[min(34rem,calc(100vw-4rem))] overflow-y-auto rounded-xl bg-white shadow-lg ring-1 ring-slate-200"
                >
                    <p class="px-3 pb-1 pt-2 text-xs font-semibold uppercase tracking-wide text-slate-400">
                        {move || format!("Tools ({})", callable_tools().len())}
                    </p>
                    <Show
                        when=move || !tools.get().is_empty()
                        fallback=|| {
                            view! {
                                <p class="px-3 py-4 text-center text-xs text-slate-400">
                                    "No tools available."
                                </p>
                            }
                        }
                    >
                        <table class="w-full table-fixed border-collapse text-left">
                            <thead class="sticky top-0 bg-white">
                                <tr class="border-b border-slate-200 text-xs font-semibold uppercase tracking-wide text-slate-400">
                                    <th class="w-2/5 px-3 py-2">"Tool"</th>
                                    <th class="px-3 py-2">"Description"</th>
                                </tr>
                            </thead>
                            <tbody>
                                <For
                                    each=callable_tools
                                    key=|tool| (tool.name.clone(), tool.exposure)
                                    let(tool)
                                >
                                    <ToolRow tool=tool first_line_only=false />
                                </For>
                            </tbody>
                        </table>
                        <Show when=move || !on_demand_tools().is_empty()>
                            <details class="border-t border-slate-200">
                                <summary class="cursor-pointer px-3 py-2 text-xs font-semibold uppercase tracking-wide text-slate-400 hover:text-slate-600">
                                    {move || {
                                        format!("Available on demand ({})", on_demand_tools().len())
                                    }}
                                </summary>
                                <p class="px-3 pb-1 text-xs text-slate-400">
                                    "Not loaded yet. The agent loads these with tool_search when a request needs them."
                                </p>
                                <table class="w-full table-fixed border-collapse text-left">
                                    <tbody>
                                        <For
                                            each=on_demand_tools
                                            key=|tool| tool.name.clone()
                                            let(tool)
                                        >
                                            <ToolRow tool=tool first_line_only=true />
                                        </For>
                                    </tbody>
                                </table>
                            </details>
                        </Show>
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn AttachmentChip(
    index: usize,
    attachment: ImageAttachment,
    on_remove: impl Fn(usize) + 'static + Copy,
) -> impl IntoView {
    view! {
        <div class="group relative h-14 w-14 shrink-0 overflow-hidden rounded-lg border border-slate-200">
            <img
                src=attachment.url.clone()
                alt=attachment.label.clone().unwrap_or_default()
                class="h-full w-full object-cover"
            />
            <button
                type="button"
                aria-label="Remove attachment"
                title="Remove"
                class="absolute right-0.5 top-0.5 flex h-4 w-4 items-center justify-center rounded-full bg-slate-900/70 text-[10px] leading-none text-white opacity-0 transition group-hover:opacity-100"
                on:click=move |_| on_remove(index)
            >
                "\u{00D7}"
            </button>
        </div>
    }
}

/// The composer.
///
/// `on_abort`, when supplied, turns the send button into a Stop button for as
/// long as `pending` is true, so a caller whose backend can cancel an
/// in-flight turn gets that affordance and one that cannot (`web-chat`,
/// whose HTTP request has nothing to cancel) simply omits the prop and keeps
/// today's disabled-while-pending button.
#[component]
pub fn ChatInput(
    #[prop(into)] pending: Signal<bool>,
    draft: RwSignal<String>,
    on_send: impl Fn(OutgoingMessage) + 'static + Copy,
    #[prop(optional)] on_abort: Option<Callback<()>>,
    /// True once Stop has been pressed and the caller is waiting for the
    /// backend to confirm. The Stop button then reads "Stopping…" and is
    /// disabled, so a second click is not mistaken for "Stop did nothing".
    /// Omitted means the button never shows that state.
    #[prop(into, optional)]
    stopping: Option<Signal<bool>>,
    /// When supplied, Enter/Send while `pending` hands the message to this
    /// callback instead of being ignored. It returns whether the message was
    /// accepted; on `false` (queue full) the draft is kept and `queue_full_hint`
    /// is shown. Omitted (`web-chat`) keeps the send-is-ignored-while-pending
    /// behaviour.
    #[prop(optional)]
    on_queue: Option<Callback<OutgoingMessage, bool>>,
    /// The process/session model-preset catalog, e.g. `["default", "fast"]`.
    /// Omitted or empty hides the picker entirely — `web-chat` (no gateway
    /// preset protocol) never sets this.
    #[prop(into, optional)]
    model_presets: Option<Signal<Vec<String>>>,
    /// Currently-selected preset name, resolved server-side (never a raw
    /// stale/unknown name — see `model_preset_attached_fields`).
    #[prop(into, optional)]
    selected_model_preset: Option<Signal<String>>,
    #[prop(optional)] on_select_model_preset: Option<Callback<String>>,
    /// Current agent mode (`standard` / `minimal` / `no_mcp`). Omitted hides the picker.
    #[prop(into, optional)]
    selected_agent_mode: Option<Signal<String>>,
    #[prop(optional)] on_select_agent_mode: Option<Callback<String>>,
    /// This session's lifetime token/cost totals. Omitted, or resolving to
    /// `None`/empty, hides the usage chip entirely — `web-chat` (no gateway
    /// usage protocol) never sets this.
    #[prop(into, optional)]
    session_usage: Option<Signal<Option<SessionTokenUsage>>>,
    /// Skills installed on this process. Omitted or empty hides the popup
    /// entirely — `web-chat` (no gateway skills protocol) never sets this.
    #[prop(into, optional)]
    skills: Option<Signal<Vec<SkillSummary>>>,
    /// Tools visible under the chat's current agent mode. Omitted hides the
    /// tools button entirely — `web-chat` (no gateway tools protocol) never
    /// sets this. Requires `on_open_tools` to also be set.
    #[prop(into, optional)]
    tools: Option<Signal<Vec<ToolSummary>>>,
    /// Fired each time the tools popup opens, so the caller can (re)request
    /// the list for the chat's current mode.
    #[prop(optional)]
    on_open_tools: Option<Callback<()>>,
    /// Counter the caller bumps to move keyboard focus into the textarea
    /// (e.g. after "New chat"). The initial value is ignored; only later
    /// increments focus. Omitted means the composer never steals focus.
    #[prop(optional)]
    focus_request: Option<RwSignal<u32>>,
    /// Text the Up arrow recalls into an empty composer (the user's last
    /// message). Omitted or `None` disables the shortcut — `web-chat` never sets this.
    #[prop(into, optional)]
    previous_message: Option<Signal<Option<String>>>,
) -> impl IntoView {
    let attachments = RwSignal::new(Vec::<ImageAttachment>::new());
    let show_url_field = RwSignal::new(false);
    let url_draft = RwSignal::new(String::new());
    let drag_over = RwSignal::new(false);
    let textarea_ref = NodeRef::<Textarea>::new();
    let file_input_ref = NodeRef::<Input>::new();

    Effect::new(move |_| {
        let Some(request) = focus_request else {
            return;
        };
        if request.get() == 0 {
            return;
        }
        if let Some(el) = textarea_ref.get() {
            let _ = el.focus();
        }
    });

    // When something outside the composer (e.g. an example-prompt click)
    // sets `draft`, keep the textarea's auto-sized height in sync too.
    Effect::new(move |_| {
        let value = draft.get();
        if let Some(el) = textarea_ref.get() {
            sync_textarea_value_and_resize(&el, &value);
        }
    });

    let queue_full_shown = RwSignal::new(false);

    let send = move || {
        let is_pending = pending.get();
        if is_pending && on_queue.is_none() {
            return;
        }
        let text = draft.get().trim().to_string();
        let current_attachments = attachments.get();
        if text.is_empty() && current_attachments.is_empty() {
            return;
        }
        let outgoing = OutgoingMessage {
            text,
            attachments: current_attachments,
        };
        match on_queue {
            Some(queue) if is_pending => {
                // Refused (queue full): keep the draft so nothing is lost.
                let accepted = queue.run(outgoing);
                queue_full_shown.set(!accepted);
                if !accepted {
                    return;
                }
            }
            _ => {
                queue_full_shown.set(false);
                on_send(outgoing);
            }
        }
        draft.set(String::new());
        attachments.set(Vec::new());
        show_url_field.set(false);
        url_draft.set(String::new());
        if let Some(el) = textarea_ref.get() {
            sync_textarea_value_and_resize(&el, "");
        }
    };

    let add_url_attachment = move || {
        let raw = url_draft.get();
        let trimmed = raw.trim();
        let is_supported = trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("data:image/");
        if trimmed.is_empty() || !is_supported {
            return;
        }
        let url = trimmed.to_string();
        attachments.update(|list| {
            list.push(ImageAttachment { url, label: None });
        });
        url_draft.set(String::new());
        show_url_field.set(false);
    };

    let remove_attachment = move |index: usize| {
        attachments.update(|list| {
            if index < list.len() {
                list.remove(index);
            }
        });
    };

    let can_abort = on_abort.is_some();
    let show_stop_button = move || can_abort && pending.get();
    let is_stopping = move || stopping.is_some_and(|stopping| stopping.get());

    let composer_class = move || {
        if drag_over.get() {
            "border-t border-slate-200 bg-white px-3 py-3 ring-2 ring-orange-400 ring-inset"
        } else {
            "border-t border-slate-200 bg-white px-3 py-3"
        }
    };

    view! {
        <div
            class=composer_class
            on:dragover=move |ev| {
                ev.prevent_default();
                drag_over.set(true);
            }
            on:dragleave=move |_| drag_over.set(false)
            on:drop=move |ev| {
                ev.prevent_default();
                drag_over.set(false);
                if let Some(data_transfer) = ev.data_transfer() {
                    if let Some(files) = data_transfer.files() {
                        queue_image_files(files, attachments);
                    }
                }
            }
        >
            <Show when=move || !attachments.get().is_empty()>
                <div class="mb-2 flex flex-wrap gap-2">
                    <For
                        each=move || indexed_attachments(attachments)
                        key=|(index, attachment)| format!("{index}-{}", attachment.url)
                        let(item)
                    >
                        <AttachmentChip index=item.0 attachment=item.1.clone() on_remove=remove_attachment />
                    </For>
                </div>
            </Show>

            <Show when=move || show_url_field.get()>
                <div class="mb-2 flex items-center gap-2">
                    <input
                        type="text"
                        placeholder="Paste image URL..."
                        class="flex-1 rounded-lg border border-slate-200 px-2 py-1.5 text-xs outline-none focus:border-orange-500"
                        prop:value=url_draft
                        on:input=move |ev| url_draft.set(event_target_value(&ev))
                        on:keydown=move |ev| {
                            if ev.key() == "Enter" {
                                ev.prevent_default();
                                add_url_attachment();
                            }
                        }
                    />
                    <button
                        type="button"
                        class="shrink-0 rounded-lg bg-slate-100 px-2.5 py-1.5 text-xs font-medium text-slate-600 hover:bg-slate-200"
                        on:click=move |_| add_url_attachment()
                    >
                        "Add"
                    </button>
                </div>
            </Show>

            <Show when=move || queue_full_shown.get() && pending.get()>
                <p class="mb-1 text-xs text-amber-700" role="status">
                    "Queue full \u{2013} wait for the current turn before adding more."
                </p>
            </Show>

            <form
                class="flex items-end gap-1.5"
                on:submit=move |ev| {
                    ev.prevent_default();
                    send();
                }
            >
                <textarea
                    node_ref=textarea_ref
                    rows="1"
                    placeholder="Ask follow up..."
                    class="flex-1 resize-none overflow-hidden rounded-xl border border-slate-200 px-3 py-2 text-sm outline-none focus:border-orange-500"
                    prop:value=draft
                    on:input=move |ev| {
                        draft.set(event_target_value(&ev));
                        if let Some(el) = ev
                            .target()
                            .and_then(|t| t.dyn_into::<HtmlTextAreaElement>().ok())
                        {
                            resize_textarea(&el);
                        }
                    }
                    on:keydown=move |ev| {
                        // Enter sends; Shift+Enter / Ctrl+Enter insert a newline.
                        if ev.key() == "Enter" && !ev.shift_key() && !ev.ctrl_key() {
                            ev.prevent_default();
                            send();
                            return;
                        }
                        // Up in an empty field recalls the previous message.
                        let Some(previous_message) = previous_message else {
                            return;
                        };
                        let has_modifier =
                            ev.shift_key() || ev.ctrl_key() || ev.alt_key() || ev.meta_key();
                        if !should_recall_previous_message(
                            &ev.key(),
                            has_modifier,
                            ev.is_composing(),
                            &draft.get_untracked(),
                        ) {
                            return;
                        }
                        let Some(previous_message_text) = previous_message.get_untracked() else {
                            return;
                        };
                        if let Some(el) = textarea_ref.get_untracked() {
                            ev.prevent_default();
                            recall_previous_message_into(&el, draft, &previous_message_text);
                        }
                    }
                    on:paste=move |ev| {
                        let Some(data_transfer) = ev.clipboard_data() else {
                            return;
                        };
                        let items = data_transfer.items();
                        let mut had_image = false;
                        for index in 0..items.length() {
                            let Some(item) = items.get(index) else { continue };
                            if item.kind() == "file" && item.type_().starts_with("image/") {
                                had_image = true;
                                if let Ok(Some(file)) = item.get_as_file() {
                                    queue_image_file(file, attachments);
                                }
                            }
                        }
                        // Only intercept the paste when it actually carried an
                        // image; plain-text pastes still insert normally.
                        if had_image {
                            ev.prevent_default();
                        }
                    }
                ></textarea>
                <Show
                    when=move || show_stop_button()
                    fallback=move || {
                        view! {
                            <button
                                type="submit"
                                disabled=move || {
                                    (pending.get() && on_queue.is_none())
                                        || (draft.get().trim().is_empty()
                                            && attachments.get().is_empty())
                                }
                                class="rounded-full bg-orange-600 px-4 py-2 text-sm font-semibold text-white transition hover:bg-orange-700 disabled:cursor-not-allowed disabled:opacity-50"
                            >
                                "Send"
                            </button>
                        }
                    }
                >
                    <button
                        type="button"
                        aria-label="Stop generating"
                        title="Stop generating"
                        disabled=is_stopping
                        class="flex items-center gap-1.5 rounded-full bg-slate-800 px-4 py-2 text-sm font-semibold text-white transition hover:bg-slate-900 disabled:cursor-wait disabled:opacity-60"
                        on:click=move |_| {
                            if let Some(on_abort) = on_abort {
                                on_abort.run(());
                            }
                        }
                    >
                        <span class="h-2.5 w-2.5 rounded-sm bg-white" aria-hidden="true"></span>
                        {move || if is_stopping() { "Stopping…" } else { "Stop" }}
                    </button>
                </Show>
            </form>

            <div class="mt-1.5 flex items-center gap-1.5">
                <div class="flex items-center gap-1">
                    <input
                        node_ref=file_input_ref
                        type="file"
                        accept="image/*"
                        multiple
                        class="hidden"
                        on:change=move |ev| {
                            if let Some(input) = ev
                                .target()
                                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                            {
                                if let Some(files) = input.files() {
                                    queue_image_files(files, attachments);
                                }
                                input.set_value("");
                            }
                        }
                    />
                    <button
                        type="button"
                        aria-label="Attach image file"
                        title="Attach image file"
                        class="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                        on:click=move |_| {
                            if let Some(el) = file_input_ref.get() {
                                el.click();
                            }
                        }
                    >
                        <svg
                            xmlns="http://www.w3.org/2000/svg"
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                            class="h-4 w-4"
                            aria-hidden="true"
                        >
                            <path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" />
                        </svg>
                    </button>
                    <button
                        type="button"
                        aria-label="Attach image URL"
                        title="Attach image URL"
                        class="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-slate-500 hover:bg-slate-100 hover:text-slate-700"
                        on:click=move |_| show_url_field.update(|value| *value = !*value)
                    >
                        <svg
                            xmlns="http://www.w3.org/2000/svg"
                            viewBox="0 0 24 24"
                            fill="none"
                            stroke="currentColor"
                            stroke-width="2"
                            stroke-linecap="round"
                            stroke-linejoin="round"
                            class="h-4 w-4"
                            aria-hidden="true"
                        >
                            <path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" />
                            <path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" />
                        </svg>
                    </button>
                </div>

                {move || {
                    match skills {
                        Some(skills) => view! { <SkillsPopup skills=skills draft=draft /> }.into_any(),
                        None => view! { <></> }.into_any(),
                    }
                }}
                {move || {
                    match (tools, on_open_tools) {
                        (Some(tools), Some(on_open)) => {
                            view! { <ToolsPopup tools=tools on_open=on_open /> }.into_any()
                        }
                        _ => view! { <></> }.into_any(),
                    }
                }}
                {move || {
                    match (model_presets, selected_model_preset, on_select_model_preset) {
                        (Some(presets), Some(selected), Some(on_select)) => {
                            view! {
                                <ModelPresetPicker
                                    presets=presets
                                    selected=selected
                                    on_select=on_select
                                />
                            }
                                .into_any()
                        }
                        _ => view! { <></> }.into_any(),
                    }
                }}
                {move || {
                    match (selected_agent_mode, on_select_agent_mode) {
                        (Some(selected), Some(on_select)) => {
                            view! {
                                <AgentModePicker selected=selected on_select=on_select />
                            }
                                .into_any()
                        }
                        _ => view! { <></> }.into_any(),
                    }
                }}
                {move || {
                    match session_usage {
                        Some(usage) => view! { <SessionUsageChip usage=usage /> }.into_any(),
                        None => view! { <></> }.into_any(),
                    }
                }}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{agent_mode_label, should_recall_previous_message, skill_command_draft};

    #[test]
    fn skill_command_draft_is_a_slash_command_with_room_for_arguments() {
        assert_eq!(skill_command_draft("tdd"), "/tdd ");
    }

    #[test]
    fn agent_mode_label_replaces_underscores_with_spaces() {
        assert_eq!(agent_mode_label("no_mcp"), "no mcp");
    }

    #[test]
    fn plain_arrow_up_in_empty_field_recalls_previous_message() {
        assert!(should_recall_previous_message("ArrowUp", false, false, ""));
    }

    #[test]
    fn arrow_up_with_draft_text_keeps_normal_caret_behaviour() {
        assert!(!should_recall_previous_message(
            "ArrowUp", false, false, "abc"
        ));
    }

    #[test]
    fn arrow_up_with_modifier_does_not_recall() {
        assert!(!should_recall_previous_message("ArrowUp", true, false, ""));
    }

    #[test]
    fn arrow_up_during_ime_composition_does_not_recall() {
        assert!(!should_recall_previous_message("ArrowUp", false, true, ""));
    }

    #[test]
    fn other_keys_do_not_recall() {
        assert!(!should_recall_previous_message(
            "ArrowDown",
            false,
            false,
            ""
        ));
        assert!(!should_recall_previous_message("Up", false, false, ""));
        assert!(!should_recall_previous_message("Enter", false, false, ""));
    }

    #[test]
    fn agent_mode_label_leaves_plain_names_alone() {
        assert_eq!(agent_mode_label("standard"), "standard");
        assert_eq!(agent_mode_label("minimal"), "minimal");
    }
}
