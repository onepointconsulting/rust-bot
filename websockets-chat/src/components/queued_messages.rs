use leptos::prelude::*;

use crate::state::{QueuedMessage, MAX_QUEUED_MESSAGES};

/// Heading text for the queue strip, e.g. `Queued 2/5`.
fn queue_heading(queued: usize) -> String {
    format!("Queued {queued}/{MAX_QUEUED_MESSAGES}")
}

/// Messages typed while a turn is running, shown above the composer. Each can
/// be removed; when the queue is `paused` (after Stop or an error) a
/// Resume / Clear control replaces the automatic drain.
#[component]
pub fn QueuedMessages(
    #[prop(into)] queue: Signal<Vec<QueuedMessage>>,
    #[prop(into)] paused: Signal<bool>,
    on_remove: Callback<String>,
    on_resume: Callback<()>,
    on_clear: Callback<()>,
) -> impl IntoView {
    view! {
        <Show when=move || !queue.get().is_empty()>
            <div class="border-t border-slate-200 bg-slate-50 px-3 py-2 text-xs text-slate-600">
                <div class="mb-1 flex items-center gap-2">
                    <span class="font-semibold">{move || queue_heading(queue.get().len())}</span>
                    <Show when=move || paused.get()>
                        <span class="text-amber-700">"Queue paused"</span>
                        <button
                            type="button"
                            class="rounded bg-orange-600 px-2 py-0.5 font-medium text-white hover:bg-orange-700"
                            on:click=move |_| on_resume.run(())
                        >
                            "Resume"
                        </button>
                        <button
                            type="button"
                            class="rounded bg-slate-200 px-2 py-0.5 font-medium text-slate-700 hover:bg-slate-300"
                            on:click=move |_| on_clear.run(())
                        >
                            "Clear"
                        </button>
                    </Show>
                </div>
                <ul class="flex flex-col gap-1">
                    <For each=move || queue.get() key=|message| message.id.clone() let(message)>
                        <li class="flex items-center gap-2 rounded-lg border border-slate-200 bg-white px-2 py-1">
                            <span class="min-w-0 flex-1 truncate">{message.preview()}</span>
                            <button
                                type="button"
                                aria-label="Remove queued message"
                                title="Remove"
                                class="shrink-0 text-slate-400 hover:text-slate-700"
                                on:click={
                                    let id = message.id.clone();
                                    move |_| on_remove.run(id.clone())
                                }
                            >
                                "\u{00D7}"
                            </button>
                        </li>
                    </For>
                </ul>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::queue_heading;

    #[test]
    fn heading_shows_count_out_of_cap() {
        assert_eq!(queue_heading(2), "Queued 2/5");
    }
}
