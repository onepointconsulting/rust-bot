//! Shrinking old, bulky tool traffic inside a long turn.
//!
//! A single benchmark-style task is one user message followed by hundreds of tool
//! calls, so the generic history trimming (which always keeps the whole current turn)
//! cannot keep it inside the context window. Two things dominate such a turn besides
//! reasoning (see [`crate::agent::reasoning_replay`]): the file contents the model
//! wrote through `write_file` / `edit_file`, and large tool results. Both are
//! recoverable - the files are on disk and the model can read them again - so old ones
//! are replaced by short stubs, in the copy of the history sent to the model only.
//!
//! The latest [`KEEP_RECENT_TOOL_ROUNDS`] rounds are always left intact, every message
//! stays in place (so each tool call keeps its result), and a shrunk message is
//! shrunk the same way on every later request, which keeps the prompt prefix stable
//! for provider-side caching.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether (and how) old tool traffic inside the current turn is shrunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CurrentTurnCompaction {
    /// Leave the history alone (the default).
    #[default]
    Off,
    /// Replace old bulky tool-call arguments and results with stubs once the prompt
    /// passes [`COMPACTION_BUDGET_FRACTION`] of the token budget.
    Clear,
}

/// Number of most recent tool rounds (an assistant message with tool calls) that are
/// never shrunk.
pub const KEEP_RECENT_TOOL_ROUNDS: usize = 6;

/// Fraction of the prompt token budget above which shrinking starts. It is higher than
/// the reasoning threshold so the lossless step always goes first.
pub const COMPACTION_BUDGET_FRACTION: f64 = 0.6;

/// Argument strings shorter than this are not worth replacing.
const ARGUMENT_MIN_CHARS: usize = 800;
/// Tool results shorter than this are left alone.
const RESULT_MIN_CHARS: usize = 2_000;
/// Characters kept from the start and from the end of a shrunk tool result.
const RESULT_KEEP_EDGE_CHARS: usize = 700;

/// Tools whose call arguments carry file content, with the argument fields to stub.
const CONTENT_ARGUMENT_FIELDS: &[(&str, &[&str])] = &[
    ("write_file", &["content"]),
    ("edit_file", &["old_text", "new_text"]),
];

/// Tools whose results are bulky and can be reproduced by calling the tool again.
const BULKY_RESULT_TOOLS: &[&str] = &[
    "read_file",
    "shell",
    "exec",
    "grep",
    "glob",
    "list_dir",
    "web_search",
    "web_fetch",
];

/// Whether a prompt of `estimated_tokens` is large enough, against `budget`, that old
/// tool traffic should be shrunk.
pub fn exceeds_compaction_threshold(estimated_tokens: usize, budget: usize) -> bool {
    estimated_tokens as f64 > budget as f64 * COMPACTION_BUDGET_FRACTION
}

/// `8123` -> `"8.1k"`, `420` -> `"420"`.
fn format_chars(count: usize) -> String {
    if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

/// Stub text for an argument `field` of `chars` characters in a call touching `path`.
fn argument_stub(field: &str, chars: usize, path: Option<&str>) -> String {
    match path {
        Some(path) => format!(
            "[{field} omitted: {} chars; applied to {path}]",
            format_chars(chars)
        ),
        None => format!("[{field} omitted: {} chars]", format_chars(chars)),
    }
}

/// Replace the bulky content arguments of one tool call; `true` when anything changed.
fn shrink_call_arguments(call: &mut Value) -> bool {
    let Some(function) = call.get_mut("function") else {
        return false;
    };
    let Some(fields) = function
        .get("name")
        .and_then(Value::as_str)
        .and_then(|name| {
            CONTENT_ARGUMENT_FIELDS
                .iter()
                .find(|(tool, _)| *tool == name)
                .map(|(_, fields)| *fields)
        })
    else {
        return false;
    };
    let Some(Value::Object(mut arguments)) = function
        .get("arguments")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str(raw).ok())
    else {
        return false;
    };

    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut changed = false;
    for field in fields {
        let Some(Value::String(text)) = arguments.get(*field) else {
            continue;
        };
        let chars = text.chars().count();
        if chars < ARGUMENT_MIN_CHARS {
            continue;
        }
        let stub = argument_stub(field, chars, path.as_deref());
        arguments.insert((*field).to_string(), Value::String(stub));
        changed = true;
    }
    if changed && let Ok(serialised) = serde_json::to_string(&Value::Object(arguments)) {
        function["arguments"] = Value::String(serialised);
        return true;
    }
    false
}

/// Keep the head and the tail of `text`, replacing the middle with a marker. Returns
/// `None` when `text` is short enough to keep whole.
fn shrink_result_text(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < RESULT_MIN_CHARS {
        return None;
    }
    let head: String = chars[..RESULT_KEEP_EDGE_CHARS].iter().collect();
    let tail: String = chars[chars.len() - RESULT_KEEP_EDGE_CHARS..]
        .iter()
        .collect();
    let omitted = chars.len() - 2 * RESULT_KEEP_EDGE_CHARS;
    Some(format!(
        "{head}\n[... {} chars omitted from this earlier output; run the tool again if needed ...]\n{tail}",
        format_chars(omitted)
    ))
}

/// Whether `message` is an assistant message that made tool calls.
fn is_tool_round(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
}

/// Return a copy of `messages` with old bulky tool traffic shrunk.
///
/// * `keep_recent_rounds` - the latest tool rounds, and everything after the oldest of
///   them, are left untouched.
/// * `bound_prefix_end` - index of the last message a signed thinking block is bound
///   to; that message and everything before it is replayed unchanged.
///
/// Only content-carrying arguments of `write_file` / `edit_file` calls and the results
/// of the tools in [`BULKY_RESULT_TOOLS`] are rewritten; no message is added or
/// removed, so tool calls and their results stay paired.
pub fn shrink_old_tool_traffic(
    messages: &[Value],
    keep_recent_rounds: usize,
    bound_prefix_end: Option<usize>,
) -> Vec<Value> {
    let round_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_tool_round(message))
        .map(|(index, _)| index)
        .collect();
    if round_indices.len() <= keep_recent_rounds {
        return messages.to_vec();
    }
    // With `keep_recent_rounds == 0` nothing is protected, so everything is eligible.
    let first_protected = round_indices
        .get(round_indices.len() - keep_recent_rounds)
        .copied()
        .unwrap_or(messages.len());

    let mut shrunk = messages.to_vec();
    for (index, message) in shrunk.iter_mut().enumerate().take(first_protected) {
        if bound_prefix_end.is_some_and(|bound_end| index <= bound_end) {
            continue;
        }
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for call in calls {
                        shrink_call_arguments(call);
                    }
                }
            }
            Some("tool") => {
                let bulky = message
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| BULKY_RESULT_TOOLS.contains(&name));
                if let Some(replacement) = bulky
                    .then(|| message.get("content").and_then(Value::as_str))
                    .flatten()
                    .and_then(shrink_result_text)
                {
                    message["content"] = Value::String(replacement);
                }
            }
            _ => {}
        }
    }
    shrunk
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_call(path: &str, content: &str) -> Value {
        json!({"id": "w", "type": "function", "function": {
            "name": "write_file",
            "arguments": json!({"path": path, "content": content}).to_string(),
        }})
    }

    fn edit_call(path: &str, old_text: &str, new_text: &str) -> Value {
        json!({"id": "e", "type": "function", "function": {
            "name": "edit_file",
            "arguments": json!({"path": path, "old_text": old_text, "new_text": new_text}).to_string(),
        }})
    }

    fn round(call: Value) -> Value {
        json!({"role": "assistant", "content": null, "tool_calls": [call]})
    }

    fn result(name: &str, content: &str) -> Value {
        json!({"role": "tool", "tool_call_id": "x", "name": name, "content": content})
    }

    fn arguments_of(message: &Value) -> Value {
        let raw = message["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        serde_json::from_str(raw).unwrap()
    }

    /// `rounds` write rounds, each followed by a small result.
    fn writes(rounds: usize, content: &str) -> Vec<Value> {
        let mut messages = vec![json!({"role": "user", "content": "task"})];
        for round_number in 0..rounds {
            messages.push(round(write_call(
                &format!("/app/f{round_number}.c"),
                content,
            )));
            messages.push(result("write_file", "Successfully wrote"));
        }
        messages
    }

    #[test]
    fn exceeds_threshold_at_sixty_percent() {
        assert!(!exceeds_compaction_threshold(6_000, 10_000));
        assert!(exceeds_compaction_threshold(6_001, 10_000));
    }

    #[test]
    fn formats_sizes_with_a_k_suffix_from_a_thousand() {
        assert_eq!(format_chars(420), "420");
        assert_eq!(format_chars(8_123), "8.1k");
    }

    #[test]
    fn old_write_content_becomes_a_stub_that_names_the_file() {
        let big = "x".repeat(8_123);
        let messages = writes(10, &big);
        let result = shrink_old_tool_traffic(&messages, 6, None);
        let first = arguments_of(&result[1]);
        assert_eq!(first["path"], "/app/f0.c");
        assert_eq!(
            first["content"],
            "[content omitted: 8.1k chars; applied to /app/f0.c]"
        );
    }

    #[test]
    fn the_latest_rounds_keep_their_full_content() {
        let big = "x".repeat(8_123);
        let messages = writes(10, &big);
        let result = shrink_old_tool_traffic(&messages, 6, None);
        // Rounds 4..=9 are the latest six.
        for round_number in 4..10 {
            let message = &result[1 + 2 * round_number];
            assert_eq!(
                arguments_of(message)["content"],
                big.as_str(),
                "{round_number}"
            );
        }
        assert_ne!(arguments_of(&result[1 + 2 * 3])["content"], big.as_str());
    }

    #[test]
    fn nothing_is_shrunk_with_no_more_rounds_than_the_keep_window() {
        let messages = writes(6, &"x".repeat(8_000));
        assert_eq!(shrink_old_tool_traffic(&messages, 6, None), messages);
    }

    #[test]
    fn short_arguments_are_left_alone() {
        let messages = writes(10, "tiny");
        assert_eq!(shrink_old_tool_traffic(&messages, 6, None), messages);
    }

    #[test]
    fn edit_file_old_and_new_text_are_both_stubbed_but_the_path_survives() {
        let mut messages = vec![json!({"role": "user", "content": "task"})];
        messages.push(round(edit_call(
            "/app/a.c",
            &"o".repeat(1_500),
            &"n".repeat(2_500),
        )));
        messages.push(result("edit_file", "ok"));
        messages.extend(writes(7, "tiny").into_iter().skip(1));
        let result = shrink_old_tool_traffic(&messages, 6, None);
        let arguments = arguments_of(&result[1]);
        assert_eq!(arguments["path"], "/app/a.c");
        assert_eq!(
            arguments["old_text"],
            "[old_text omitted: 1.5k chars; applied to /app/a.c]"
        );
        assert_eq!(
            arguments["new_text"],
            "[new_text omitted: 2.5k chars; applied to /app/a.c]"
        );
    }

    #[test]
    fn rewritten_arguments_are_still_valid_json() {
        let messages = writes(10, &"x".repeat(5_000));
        let result = shrink_old_tool_traffic(&messages, 6, None);
        let raw = result[1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(serde_json::from_str::<Value>(raw).is_ok());
    }

    #[test]
    fn old_large_results_keep_their_head_and_tail() {
        let output: String = (0..400).map(|line| format!("line {line}\n")).collect();
        let mut messages = vec![json!({"role": "user", "content": "task"})];
        messages.push(round(json!({"id": "r", "type": "function",
            "function": {"name": "shell", "arguments": "{}"}})));
        messages.push(result("shell", &output));
        messages.extend(writes(7, "tiny").into_iter().skip(1));
        let result = shrink_old_tool_traffic(&messages, 6, None);
        let shrunk = result[2]["content"].as_str().unwrap();
        assert!(shrunk.starts_with("line 0\n"));
        assert!(shrunk.trim_end().ends_with("line 399"));
        assert!(shrunk.contains("chars omitted"));
        assert!(shrunk.len() < output.len() / 2);
    }

    #[test]
    fn results_of_other_tools_and_short_results_are_not_touched() {
        let long = "y".repeat(5_000);
        let mut messages = vec![json!({"role": "user", "content": "task"})];
        messages.push(round(write_call("/app/a", "tiny")));
        messages.push(result("some_other_tool", &long));
        messages.push(round(write_call("/app/b", "tiny")));
        messages.push(result("read_file", "short"));
        messages.extend(writes(7, "tiny").into_iter().skip(1));
        let result = shrink_old_tool_traffic(&messages, 6, None);
        assert_eq!(result[2]["content"], long.as_str());
        assert_eq!(result[4]["content"], "short");
    }

    #[test]
    fn shrinking_is_idempotent_so_the_prompt_prefix_stays_stable() {
        let mut messages = writes(10, &"x".repeat(8_000));
        let output: String = (0..400).map(|line| format!("line {line}\n")).collect();
        messages.insert(2, result("shell", &output));
        let once = shrink_old_tool_traffic(&messages, 6, None);
        let twice = shrink_old_tool_traffic(&once, 6, None);
        assert_eq!(once, twice);
    }

    #[test]
    fn messages_up_to_a_bound_thinking_block_are_replayed_unchanged() {
        let messages = writes(10, &"x".repeat(8_000));
        // Bound through message 5 (the third round's call): rounds 0..=2 keep content.
        let result = shrink_old_tool_traffic(&messages, 6, Some(5));
        assert_eq!(
            arguments_of(&result[1])["content"],
            "x".repeat(8_000).as_str()
        );
        assert_eq!(
            arguments_of(&result[5])["content"],
            "x".repeat(8_000).as_str()
        );
        assert!(
            arguments_of(&result[7])["content"]
                .as_str()
                .unwrap()
                .starts_with("[content omitted")
        );
    }

    #[test]
    fn no_message_is_added_or_removed_and_the_input_is_not_modified() {
        let messages = writes(10, &"x".repeat(8_000));
        let before = messages.clone();
        let result = shrink_old_tool_traffic(&messages, 6, None);
        assert_eq!(result.len(), messages.len());
        assert_eq!(messages, before);
    }

    #[test]
    fn malformed_arguments_are_left_unchanged() {
        let mut messages = writes(10, "tiny");
        messages[1]["tool_calls"][0]["function"]["arguments"] = json!("{not json");
        let result = shrink_old_tool_traffic(&messages, 6, None);
        assert_eq!(result[1], messages[1]);
    }

    #[test]
    fn the_setting_deserialises_from_lowercase_names() {
        assert_eq!(
            serde_json::from_str::<CurrentTurnCompaction>("\"clear\"").unwrap(),
            CurrentTurnCompaction::Clear
        );
        assert_eq!(CurrentTurnCompaction::default(), CurrentTurnCompaction::Off);
    }
}
