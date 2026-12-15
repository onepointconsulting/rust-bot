//! Dropping stale model reasoning from the history replayed to the model.
//!
//! Thinking models put their chain of thought in an assistant message's
//! `reasoning_content`. Replaying every old thought on every request is the largest
//! single consumer of context in a long tool-using turn (measured at 43-57% of a
//! benchmark session) and carries almost no information the tool calls and results do
//! not already hold. This module removes it from the copy of the history that is sent
//! to the model; the stored session is never touched.
//!
//! Rules (see [`strip_stale_reasoning`]):
//! * the reasoning of the most recent `keep_recent` assistant messages is always kept;
//! * reasoning from earlier turns is always dropped;
//! * reasoning inside the current turn is dropped only once the prompt is large
//!   (see [`exceeds_strip_threshold`]), so short runs keep a stable prompt prefix and
//!   with it their provider-side prompt cache;
//! * models whose API needs earlier reasoning replayed are exempt
//!   (see [`model_requires_reasoning_replay`]).

use serde_json::Value;

/// Number of most recent assistant messages whose reasoning is always replayed.
pub const DEFAULT_REASONING_KEEP_RECENT: usize = 4;

/// Fraction of the prompt token budget above which reasoning inside the current turn
/// starts being dropped.
pub const CURRENT_TURN_STRIP_BUDGET_FRACTION: f64 = 0.5;

/// Lower-case substrings of model names whose API wants earlier reasoning passed back
/// (or degrades without it). Deliberately conservative: exempting a model costs only
/// context, while stripping one that needs it can fail the request.
const REPLAY_REQUIRED_MODEL_MARKERS: &[&str] = &["deepseek", "kimi", "moonshot", "minimax", "glm"];

/// Whether `model` must keep its earlier reasoning in the replayed history.
///
/// Matches on the model name rather than the provider, so the same model is exempt
/// whether it is reached directly or through a gateway such as OpenRouter.
pub fn model_requires_reasoning_replay(model: &str) -> bool {
    let lowered = model.to_lowercase();
    REPLAY_REQUIRED_MODEL_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Whether a prompt of `estimated_tokens` is large enough, against `budget`, that
/// reasoning inside the current turn should be dropped.
pub fn exceeds_strip_threshold(estimated_tokens: usize, budget: usize) -> bool {
    estimated_tokens as f64 > budget as f64 * CURRENT_TURN_STRIP_BUDGET_FRACTION
}

/// Role of `message`, if it has one.
fn role_of(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

/// Whether `message` carries a non-empty `reasoning_content`.
fn has_reasoning(message: &Value) -> bool {
    message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .is_some_and(|reasoning| !reasoning.is_empty())
}

/// Return a copy of `messages` with stale `reasoning_content` removed.
///
/// * `keep_recent` - how many of the latest assistant messages keep their reasoning,
///   wherever they sit in the history. A very large value disables stripping.
/// * `strip_current_turn` - whether reasoning inside the current turn (everything from
///   the last `user` message on) may be dropped. Earlier turns are always eligible.
/// * `bound_prefix_end` - index of the last message a signed thinking block is bound
///   to; that message and everything before it is replayed unchanged, because the
///   provider rejects a prefix that differs from the one the signature was made for.
///
/// Only the `reasoning_content` key is removed; content, tool calls and
/// `thinking_blocks` are left intact.
pub fn strip_stale_reasoning(
    messages: &[Value],
    keep_recent: usize,
    strip_current_turn: bool,
    bound_prefix_end: Option<usize>,
) -> Vec<Value> {
    let current_turn_start = messages
        .iter()
        .rposition(|message| role_of(message) == Some("user"));
    let assistant_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| role_of(message) == Some("assistant"))
        .map(|(index, _)| index)
        .collect();
    // Index of the oldest protected assistant message; everything before it may go.
    let first_protected = assistant_indices
        .get(assistant_indices.len().saturating_sub(keep_recent))
        .copied()
        .unwrap_or(usize::MAX);

    let mut stripped = messages.to_vec();
    for &index in &assistant_indices {
        if index >= first_protected
            || bound_prefix_end.is_some_and(|bound_end| index <= bound_end)
            || !has_reasoning(&messages[index])
        {
            continue;
        }
        let in_current_turn = current_turn_start.is_none_or(|start| index > start);
        if in_current_turn && !strip_current_turn {
            continue;
        }
        if let Some(object) = stripped[index].as_object_mut() {
            object.remove("reasoning_content");
        }
    }
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn assistant(reasoning: &str) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "c", "type": "function", "function": {"name": "exec", "arguments": "{}"}}],
            "reasoning_content": reasoning,
        })
    }

    fn tool_result() -> Value {
        json!({"role": "tool", "tool_call_id": "c", "name": "exec", "content": "ok"})
    }

    /// One user message followed by `rounds` assistant/tool pairs, thoughts "t0", "t1", ...
    fn turn(rounds: usize) -> Vec<Value> {
        let mut messages = vec![user("task")];
        for round in 0..rounds {
            messages.push(assistant(&format!("t{round}")));
            messages.push(tool_result());
        }
        messages
    }

    fn reasoning_of(message: &Value) -> Option<&str> {
        message.get("reasoning_content").and_then(Value::as_str)
    }

    fn surviving_thoughts(messages: &[Value]) -> Vec<String> {
        messages
            .iter()
            .filter_map(|message| reasoning_of(message).map(str::to_string))
            .collect()
    }

    #[test]
    fn deepseek_kimi_minimax_and_glm_models_require_replay() {
        for model in [
            "deepseek-r1",
            "deepseek/deepseek-v3.2",
            "moonshotai/Kimi-K2-Thinking",
            "MiniMax-M2",
            "glm-4.7",
        ] {
            assert!(model_requires_reasoning_replay(model), "{model}");
        }
    }

    #[test]
    fn other_models_do_not_require_replay() {
        for model in ["qwen3.8-27b", "gpt-5", "claude-opus-4-6", "llama-3.3-70b"] {
            assert!(!model_requires_reasoning_replay(model), "{model}");
        }
    }

    #[test]
    fn threshold_is_half_the_budget() {
        assert!(!exceeds_strip_threshold(5_000, 10_000));
        assert!(exceeds_strip_threshold(5_001, 10_000));
    }

    #[test]
    fn current_turn_keeps_all_reasoning_while_the_prompt_is_small() {
        let messages = turn(8);
        let result = strip_stale_reasoning(&messages, 4, false, None);
        assert_eq!(surviving_thoughts(&result).len(), 8);
    }

    #[test]
    fn current_turn_keeps_only_the_most_recent_reasoning_when_large() {
        let messages = turn(8);
        let result = strip_stale_reasoning(&messages, 4, true, None);
        assert_eq!(surviving_thoughts(&result), ["t4", "t5", "t6", "t7"]);
    }

    #[test]
    fn earlier_turns_are_stripped_even_while_the_prompt_is_small() {
        let mut messages = turn(6);
        messages.push(user("next question"));
        messages.push(assistant("current"));
        let result = strip_stale_reasoning(&messages, 1, false, None);
        // Only the protected (last) assistant message keeps its thought.
        assert_eq!(surviving_thoughts(&result), ["current"]);
    }

    #[test]
    fn the_latest_assistant_messages_stay_protected_across_a_turn_boundary() {
        let mut messages = turn(3);
        messages.push(user("next question"));
        let result = strip_stale_reasoning(&messages, 2, false, None);
        // No assistant message in the new turn yet: the last two prior ones survive.
        assert_eq!(surviving_thoughts(&result), ["t1", "t2"]);
    }

    #[test]
    fn a_huge_keep_recent_disables_stripping() {
        let mut messages = turn(5);
        messages.push(user("again"));
        messages.extend(turn(5).into_iter().skip(1));
        let result = strip_stale_reasoning(&messages, usize::MAX, true, None);
        assert_eq!(surviving_thoughts(&result).len(), 10);
    }

    #[test]
    fn zero_keep_recent_strips_everything_eligible() {
        let messages = turn(3);
        let result = strip_stale_reasoning(&messages, 0, true, None);
        assert!(surviving_thoughts(&result).is_empty());
    }

    #[test]
    fn messages_up_to_a_bound_thinking_block_are_replayed_unchanged() {
        let messages = turn(8);
        // The signed block sits on message 6 (the third assistant message).
        let result = strip_stale_reasoning(&messages, 2, true, Some(6));
        // t0..t2 are bound; t3..t5 are stripped; t6..t7 are the protected tail.
        assert_eq!(surviving_thoughts(&result), ["t0", "t1", "t2", "t6", "t7"]);
    }

    #[test]
    fn only_the_reasoning_key_is_removed() {
        let messages = turn(6);
        let result = strip_stale_reasoning(&messages, 1, true, None);
        let first_assistant = &result[1];
        assert!(first_assistant.get("reasoning_content").is_none());
        assert_eq!(first_assistant["tool_calls"], messages[1]["tool_calls"]);
        assert_eq!(result.len(), messages.len());
        assert_eq!(result[2], messages[2]);
    }

    #[test]
    fn the_input_history_is_not_modified() {
        let messages = turn(6);
        let before = messages.clone();
        let _ = strip_stale_reasoning(&messages, 1, true, None);
        assert_eq!(messages, before);
    }

    #[test]
    fn a_history_without_a_user_message_counts_as_the_current_turn() {
        let messages: Vec<Value> = turn(6).into_iter().skip(1).collect();
        let kept = strip_stale_reasoning(&messages, 1, false, None);
        assert_eq!(surviving_thoughts(&kept).len(), 6);
        let stripped = strip_stale_reasoning(&messages, 1, true, None);
        assert_eq!(surviving_thoughts(&stripped), ["t5"]);
    }
}
