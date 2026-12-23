use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::checkpoint_payload;
use crate::agent::circuit_breaker::{
    CIRCUIT_BREAKER_STOP_REASON, CIRCUIT_BREAKER_USER_MESSAGE, DEFAULT_N_IDENTICAL_MESSAGES,
    MessageCircuitBreaker, is_tripped_error,
};
use crate::agent::crash_points::crash_point;
use crate::agent::hook::{AgentHook, AgentHookContext};
use crate::agent::runaway_generation::{RUNAWAY_STOP_REASON, RunawayGeneration};
use crate::agent::reasoning_replay::{
    DEFAULT_REASONING_KEEP_RECENT, exceeds_strip_threshold, model_requires_reasoning_replay,
    strip_stale_reasoning,
};
use crate::agent::tool_event::ToolStatus;
use crate::agent::tool_pipeline::{
    ToolOutcome, complete_tool_call, normalize_tool_result, prepare_tool_call,
};
use crate::agent::tools::registry::ToolRegistry;
use crate::agent::turn_compaction::{
    CurrentTurnCompaction, KEEP_RECENT_TOOL_ROUNDS, exceeds_compaction_threshold,
    shrink_old_tool_traffic,
};
use crate::agent::turn_journal::TurnJournal;
use crate::bus::outbound_events::ProgressKind;
use crate::providers::base::{
    BoxedProgressCallback, BoxedStreamCallback, LLMProviderDyn, LLMResponse, LLMUsage,
    ToolCallRequest, is_unsupported_image_input_error,
};
use crate::session::journal::{JournalRecord, StepKind};
use crate::session::keys::HIDDEN_HISTORY_KEY;
use crate::utils::helpers::{
    build_assistant_message, estimate_message_tokens, estimate_prompt_tokens,
    find_legal_message_start,
};

use crate::utils::runtime::{
    EMPTY_FINAL_RESPONSE_MESSAGE, build_finalization_retry_message, build_length_recovery_message,
    build_truncated_tool_call_recovery_message, coerce_tool_execute_result, is_blank_text,
};

const DEFAULT_ERROR_MESSAGE: &str = "Sorry, I encountered an error calling the AI model.";
const UNSUPPORTED_IMAGE_INPUT_MESSAGE: &str = "The selected model does not support image input. Switch to a vision-capable model, or send the message without an image.";
const MAX_EMPTY_RETRIES: usize = 2;
const MAX_LENGTH_RECOVERIES: usize = 3;
/// Consecutive looping replies that are retried with a corrective prompt before giving up.
const MAX_REPETITION_RECOVERIES: usize = 2;
const SNIP_SAFETY_BUFFER: usize = 1024;
const MICROCOMPACT_KEEP_RECENT: usize = 10;
const MICROCOMPACT_MIN_CHARS: usize = 500;
const COMPACTABLE_TOOLS: &[&str] = &[
    "read_file",
    "exec",
    "grep",
    "glob",
    "web_search",
    "web_fetch",
    "list_dir",
];
const BACKFILL_CONTENT: &str = "[Tool result unavailable — call was interrupted or lost]";

/// Configuration for a single agent execution.
pub struct AgentRunSpec {
    pub initial_messages: Vec<Value>,
    pub tools: ToolRegistry,
    pub model: String,
    pub max_iterations: usize,
    pub max_tool_result_chars: usize,
    pub temperature: Option<f32>,
    pub max_tokens: Option<usize>,
    pub reasoning_effort: Option<String>,
    pub hook: Option<Arc<dyn AgentHook>>,
    pub error_message: Option<String>,
    pub max_iterations_message: Option<String>,
    pub concurrent_tools: bool,
    pub fail_on_tool_error: bool,
    pub workspace: Option<PathBuf>,
    pub session_key: Option<String>,
    /// Origin channel of the turn, copied onto every [`AgentHookContext`].
    pub channel: Option<String>,
    /// Origin chat id of the turn, copied onto every [`AgentHookContext`].
    pub chat_id: Option<String>,
    pub context_window_tokens: Option<u64>,
    pub context_block_limit: Option<u32>,
    pub provider_retry_mode: String,
    pub progress_callback: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    pub checkpoint_callback: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    /// Write-ahead journal of this turn; `None` (subagents, memory runs, tests)
    /// disables journaling entirely.
    pub journal: Option<TurnJournal>,
    /// Longest one tool call may run; `None` (the default) means no limit.
    /// Tools that report `exempt_from_execute_timeout` ignore it.
    pub tool_timeout: Option<Duration>,
    /// How many of the latest assistant messages keep their `reasoning_content` in the
    /// history sent to the model; older reasoning is dropped (see
    /// [`crate::agent::reasoning_replay`]). A very large value disables the dropping.
    pub reasoning_replay_keep_recent: usize,
    /// Whether old bulky tool-call arguments and results inside the current turn are
    /// replaced by stubs once the prompt grows large (see
    /// [`crate::agent::turn_compaction`]).
    pub current_turn_compaction: CurrentTurnCompaction,
}

impl Default for AgentRunSpec {
    fn default() -> Self {
        Self {
            initial_messages: Vec::new(),
            tools: ToolRegistry::new(),
            model: String::new(),
            max_iterations: 0,
            max_tool_result_chars: 0,
            temperature: None,
            max_tokens: Some(4096 * 2),
            reasoning_effort: None,
            hook: None,
            error_message: Some(DEFAULT_ERROR_MESSAGE.to_string()),
            max_iterations_message: None,
            concurrent_tools: false,
            fail_on_tool_error: false,
            workspace: None,
            session_key: None,
            channel: None,
            chat_id: None,
            context_window_tokens: None,
            context_block_limit: None,
            provider_retry_mode: "standard".to_string(),
            progress_callback: None,
            checkpoint_callback: None,
            journal: None,
            tool_timeout: None,
            reasoning_replay_keep_recent: DEFAULT_REASONING_KEEP_RECENT,
            current_turn_compaction: CurrentTurnCompaction::Off,
        }
    }
}

/// Outcome of a shared agent execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunResult {
    pub final_content: Option<String>,
    pub messages: Vec<Value>,
    pub tools_used: Vec<String>,
    pub usage: LLMUsage,
    pub stop_reason: String,
    pub error: Option<String>,
    pub tool_events: Vec<HashMap<String, String>>,
}

impl Default for AgentRunResult {
    fn default() -> Self {
        Self {
            final_content: None,
            messages: Vec::new(),
            tools_used: Vec::new(),
            usage: LLMUsage::new(),
            stop_reason: "completed".to_string(),
            error: None,
            tool_events: Vec::new(),
        }
    }
}

/// Run a tool-capable LLM loop without product-layer concerns.
pub struct AgentRunner {
    pub provider: Arc<dyn LLMProviderDyn>,
}

impl AgentRunner {
    pub fn new(provider: Arc<dyn LLMProviderDyn>) -> Self {
        Self { provider }
    }

    /// Insert synthetic error results for orphaned tool_use blocks.
    fn backfill_missing_tool_results(messages: &[Value]) -> Vec<Value> {
        // (assistant_idx, call_id, name)
        let mut declared: Vec<(usize, String, String)> = Vec::new();
        let mut fulfilled: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (idx, msg) in messages.iter().enumerate() {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant" {
                if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in tool_calls {
                        if let Some(id) = tc.get("id").and_then(Value::as_str) {
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            declared.push((idx, id.to_string(), name));
                        }
                    }
                }
            } else if role == "tool"
                && let Some(tid) = msg.get("tool_call_id").and_then(Value::as_str)
            {
                fulfilled.insert(tid.to_string());
            }
        }

        let missing: Vec<(usize, String, String)> = declared
            .into_iter()
            .filter(|(_, cid, _)| !fulfilled.contains(cid))
            .collect();

        if missing.is_empty() {
            return messages.to_vec();
        }

        let mut updated = messages.to_vec();
        for (offset, (assistant_idx, call_id, name)) in missing.into_iter().enumerate() {
            let mut insert_at = assistant_idx + 1 + offset;
            while insert_at < updated.len()
                && updated[insert_at].get("role").and_then(Value::as_str) == Some("tool")
            {
                insert_at += 1;
            }
            updated.insert(
                insert_at,
                serde_json::json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "name": name,
                    "content": BACKFILL_CONTENT,
                }),
            );
        }
        updated
    }

    /// Replace old compactable tool results with one-line summaries.
    ///
    /// Tool results after the last user message (the current turn) are never
    /// compacted — including earlier tool rounds in that turn — so the model
    /// keeps the context it is actively using. Among older compactable results,
    /// keeps the most recent `MICROCOMPACT_KEEP_RECENT` intact and collapses any
    /// older ones that exceed `MICROCOMPACT_MIN_CHARS` down to a single
    /// placeholder line.
    ///
    /// Results at or before the last assistant message carrying a signed
    /// Anthropic thinking block (see [`Self::last_bound_thinking_index`]) are
    /// never collapsed either. That block's signature binds it to the exact
    /// prefix it was produced with (system, tools and every earlier message);
    /// Anthropic's preserved-thinking check rejects the request with a 400
    /// ("bound to a different conversation") if any of it changes later. The
    /// keep-recent window slides as results accumulate, so collapsing an old
    /// result on a later turn would rewrite history a block is bound to.
    /// Sessions without signed thinking (GPT, mimo, …) are unaffected.
    fn microcompact(messages: &[Value]) -> Vec<Value> {
        let current_turn_start = messages
            .iter()
            .rposition(|msg| msg.get("role").and_then(Value::as_str) == Some("user"));
        let bound_prefix_end = Self::last_bound_thinking_index(messages);

        let compactable_indices: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(idx, msg)| {
                if current_turn_start.is_some_and(|start| *idx > start) {
                    return false;
                }
                if bound_prefix_end.is_some_and(|bound_end| *idx <= bound_end) {
                    return false;
                }
                msg.get("role").and_then(Value::as_str) == Some("tool")
                    && msg
                        .get("name")
                        .and_then(Value::as_str)
                        .map(|name| COMPACTABLE_TOOLS.contains(&name))
                        .unwrap_or(false)
            })
            .map(|(idx, _)| idx)
            .collect();

        if compactable_indices.len() <= MICROCOMPACT_KEEP_RECENT {
            return messages.to_vec();
        }

        let stale_count = compactable_indices.len() - MICROCOMPACT_KEEP_RECENT;
        let stale = &compactable_indices[..stale_count];

        let mut updated: Option<Vec<Value>> = None;
        for &idx in stale {
            let msg = &messages[idx];
            let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
            if content.len() < MICROCOMPACT_MIN_CHARS {
                continue;
            }
            let name = msg.get("name").and_then(Value::as_str).unwrap_or("tool");
            let summary = format!("[{name} result omitted from context]");
            let updated = updated.get_or_insert_with(|| messages.to_vec());
            updated[idx]["content"] = Value::String(summary);
        }

        updated.unwrap_or_else(|| messages.to_vec())
    }

    /// Index of the last assistant message whose `thinking_blocks` hold a
    /// signed Anthropic `thinking` block (non-empty `signature`), or `None`.
    ///
    /// Everything up to that index is the prefix the signature is bound to and
    /// must be replayed unchanged. Other entries in `thinking_blocks` (e.g. the
    /// OpenAI Responses replay log, `openai_responses_item`) are not bound to a
    /// prefix and do not count.
    fn last_bound_thinking_index(messages: &[Value]) -> Option<usize> {
        messages.iter().rposition(|msg| {
            msg.get("role").and_then(Value::as_str) == Some("assistant")
                && msg
                    .get("thinking_blocks")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks.iter().any(Self::is_signed_thinking_block))
        })
    }

    /// Whether `block` is an Anthropic `thinking` block with a non-empty signature.
    fn is_signed_thinking_block(block: &Value) -> bool {
        block.get("type").and_then(Value::as_str) == Some("thinking")
            && block
                .get("signature")
                .and_then(Value::as_str)
                .is_some_and(|signature| !signature.is_empty())
    }

    /// Normalise a raw tool result (see [`normalize_tool_result`]).
    fn normalize_tool_result(
        &self,
        spec: &AgentRunSpec,
        tool_call_id: &str,
        tool_name: &str,
        result: Value,
    ) -> Value {
        normalize_tool_result(spec, tool_call_id, tool_name, result)
    }

    /// Apply the tool-result character budget across all tool messages.
    ///
    /// Each tool message is run through `normalize_tool_result`. The message list
    /// is only cloned on the first message that actually changes (copy-on-write),
    /// so calls where nothing changes are allocation-free.
    fn apply_tool_result_budget(&self, spec: &AgentRunSpec, messages: &[Value]) -> Vec<Value> {
        let mut updated: Option<Vec<Value>> = None;

        for (idx, message) in messages.iter().enumerate() {
            if message.get("role").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            let tool_call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("tool_{idx}"));
            let tool_name = message
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let content = message.get("content").cloned().unwrap_or(Value::Null);

            let normalized =
                self.normalize_tool_result(spec, &tool_call_id, &tool_name, content.clone());

            if normalized != content {
                let updated = updated.get_or_insert_with(|| messages.to_vec());
                updated[idx]["content"] = normalized;
            }
        }

        updated.unwrap_or_else(|| messages.to_vec())
    }

    /// Token budget for the prompt sent to the model, or `None` when no limit applies.
    ///
    /// Prefers `context_block_limit` when set; otherwise it is
    /// `context_window_tokens - max_output - SNIP_SAFETY_BUFFER`, where `max_output` is
    /// `spec.max_tokens` (or 8192 as a fallback). A zero budget means "no limit".
    fn prompt_token_budget(spec: &AgentRunSpec) -> Option<usize> {
        let context_window_tokens = spec.context_window_tokens?;
        let max_output = spec.max_tokens.unwrap_or(4096 * 2);
        let budget = spec
            .context_block_limit
            .map(|n| n as usize)
            .unwrap_or_else(|| {
                (context_window_tokens as usize)
                    .saturating_sub(max_output)
                    .saturating_sub(SNIP_SAFETY_BUFFER)
            });
        (budget > 0).then_some(budget)
    }

    /// Drop stale `reasoning_content` from the history that is about to be sent.
    ///
    /// Reasoning from earlier turns always goes; reasoning inside the current turn
    /// goes only once the prompt passes [`exceeds_strip_threshold`] of the token
    /// budget, and the latest `spec.reasoning_replay_keep_recent` assistant messages
    /// always keep theirs. Models whose API needs reasoning replayed
    /// ([`model_requires_reasoning_replay`]) and messages covered by a signed thinking
    /// block are left unchanged. See [`crate::agent::reasoning_replay`].
    fn drop_stale_reasoning(&self, spec: &AgentRunSpec, messages: &[Value]) -> Vec<Value> {
        if model_requires_reasoning_replay(&spec.model) {
            return messages.to_vec();
        }
        let strip_current_turn = Self::prompt_token_budget(spec).is_some_and(|budget| {
            exceeds_strip_threshold(Self::estimate_request_tokens(spec, messages), budget)
        });
        strip_stale_reasoning(
            messages,
            spec.reasoning_replay_keep_recent,
            strip_current_turn,
            Self::last_bound_thinking_index(messages),
        )
    }

    /// Estimated prompt tokens of `messages` plus the tool definitions of `spec`.
    fn estimate_request_tokens(spec: &AgentRunSpec, messages: &[Value]) -> usize {
        let tool_defs = spec.tools.get_definitions();
        let tools_slice: Option<&[Value]> = if tool_defs.is_empty() {
            None
        } else {
            Some(&tool_defs)
        };
        estimate_prompt_tokens(messages, tools_slice)
    }

    /// Replace old bulky tool-call arguments and results with stubs once the prompt
    /// passes [`exceeds_compaction_threshold`] of the token budget.
    ///
    /// Does nothing unless `spec.current_turn_compaction` is
    /// [`CurrentTurnCompaction::Clear`]. The latest [`KEEP_RECENT_TOOL_ROUNDS`] rounds
    /// and messages covered by a signed thinking block are left unchanged. See
    /// [`crate::agent::turn_compaction`].
    fn shrink_old_tool_traffic_if_large(
        &self,
        spec: &AgentRunSpec,
        messages: &[Value],
    ) -> Vec<Value> {
        if spec.current_turn_compaction != CurrentTurnCompaction::Clear {
            return messages.to_vec();
        }
        let large = Self::prompt_token_budget(spec).is_some_and(|budget| {
            exceeds_compaction_threshold(Self::estimate_request_tokens(spec, messages), budget)
        });
        if !large {
            return messages.to_vec();
        }
        shrink_old_tool_traffic(
            messages,
            KEEP_RECENT_TOOL_ROUNDS,
            Self::last_bound_thinking_index(messages),
        )
    }

    /// Trim the oldest non-system messages so the prompt fits within the context-window budget.
    ///
    /// The algorithm works as follows:
    ///   1. Do nothing if no messages are provided or no context window limit is configured.
    ///   2. Compute a token budget: prefer `context_block_limit` when set; otherwise derive it
    ///      as `context_window_tokens - max_output - SNIP_SAFETY_BUFFER`, where `max_output` is
    ///      `spec.max_tokens` (or 4096 as a fallback).
    ///   3. Estimate the current prompt size; return unchanged if it already fits.
    ///   4. Separate system messages (which are always kept) from the rest.
    ///   5. Locate the last `user` message — it anchors the *current* turn, which must never be
    ///      dropped even if its accompanying tool results alone exceed the remaining budget.
    ///      Everything from that user message to the end of the list is kept unconditionally.
    ///      Older turns are then considered newest-first against the leftover budget
    ///      (`total budget - system tokens - tool-definition tokens`, minimum 128). A full
    ///      prior turn is kept when it fits; otherwise the turn is compacted to the user
    ///      message plus the last text-only assistant reply (dropping tool dumps). This
    ///      keeps in-session facts ("I live in …") even when a previous tool-heavy turn
    ///      would otherwise consume the whole window. If no `user` message exists at all
    ///      (e.g. a system-triggered turn), fall back to greedy newest-to-oldest
    ///      accumulation, skipping messages that do not fit rather than stopping.
    ///   6. Trim the kept slice so it has no orphaned tool results (via `find_legal_message_start`).
    ///   7. If nothing survives the trim, fall back to the last four non-system messages and
    ///      apply the same legality check.
    ///   8. Return system messages followed by the trimmed history.
    fn snip_history(&self, spec: &AgentRunSpec, messages: Vec<Value>) -> Vec<Value> {
        let Some(budget) = Self::prompt_token_budget(spec) else {
            return messages;
        };
        if messages.is_empty() {
            return messages;
        }

        let tool_defs = spec.tools.get_definitions();
        let tools_slice: Option<&[Value]> = if tool_defs.is_empty() {
            None
        } else {
            Some(&tool_defs)
        };
        let estimate = estimate_prompt_tokens(&messages, tools_slice);
        log::debug!("estimate: {}, budget: {}", estimate, budget);
        if estimate <= budget {
            return messages;
        }

        let system_messages: Vec<Value> = messages
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
            .cloned()
            .collect();
        let non_system: Vec<Value> = messages
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
            .cloned()
            .collect();
        if non_system.is_empty() {
            return messages;
        }

        let system_tokens: usize = system_messages.iter().map(estimate_message_tokens).sum();
        let tool_defs_tokens = tools_slice
            .map(|slice| estimate_prompt_tokens(&[], Some(slice)))
            .unwrap_or(0);
        let remaining_budget = budget
            .saturating_sub(system_tokens)
            .saturating_sub(tool_defs_tokens)
            .max(128);

        let last_user_idx = non_system
            .iter()
            .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));

        let mut kept: Vec<Value> = Vec::new();
        match last_user_idx {
            Some(idx) => {
                // The current turn (last user message onward) is mandatory: it is
                // kept in full even if it alone exceeds the remaining budget, so the
                // model never loses sight of the question it is meant to answer.
                let mandatory = &non_system[idx..];
                let mut kept_tokens: usize = mandatory.iter().map(estimate_message_tokens).sum();
                let prefix = Self::select_prior_turns_for_budget(
                    &non_system[..idx],
                    remaining_budget,
                    &mut kept_tokens,
                );
                kept = prefix;
                kept.extend(mandatory.iter().cloned());
            }
            None => {
                // No user message in this batch — greedy newest-to-oldest, skipping
                // messages that do not fit so a large tool dump cannot hide a
                // smaller earlier message.
                let mut kept_tokens = 0usize;
                for message in non_system.iter().rev() {
                    let msg_tokens = estimate_message_tokens(message);
                    if !kept.is_empty() && kept_tokens + msg_tokens > remaining_budget {
                        continue;
                    }
                    kept.push(message.clone());
                    kept_tokens += msg_tokens;
                }
                kept.reverse();
            }
        }

        if !kept.is_empty() {
            let start = find_legal_message_start(&kept);
            if start > 0 {
                kept = kept[start..].to_vec();
            }
        }

        if kept.is_empty() {
            let tail = non_system.len().min(4);
            kept = non_system[non_system.len() - tail..].to_vec();
            let start = find_legal_message_start(&kept);
            if start > 0 {
                kept = kept[start..].to_vec();
            }
        }

        let mut result = system_messages;
        result.extend(kept);
        if result.len() != messages.len() {
            log::info!(
                "snip_history dropped {} of {} messages (estimate={estimate}, budget={budget}, kept={})",
                messages.len().saturating_sub(result.len()),
                messages.len(),
                result.len(),
            );
        }
        result
    }

    /// Keep as much of `prefix` as fits `remaining_budget`, preferring whole
    /// prior turns and falling back to user text + the last text-only reply.
    ///
    /// `kept_tokens` is the token count already committed (typically the
    /// current turn). It is updated as prefix messages are selected.
    fn select_prior_turns_for_budget(
        prefix: &[Value],
        remaining_budget: usize,
        kept_tokens: &mut usize,
    ) -> Vec<Value> {
        if prefix.is_empty() {
            return Vec::new();
        }

        let mut user_starts: Vec<usize> = prefix
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                (m.get("role").and_then(Value::as_str) == Some("user")).then_some(i)
            })
            .collect();

        // Leading non-user rows (e.g. a restored assistant/tool prefix) are
        // treated as their own turn so we still try to keep or compact them.
        if user_starts.first().copied() != Some(0) {
            user_starts.insert(0, 0);
        }

        let mut selected: Vec<Value> = Vec::new();
        for (turn_idx, &start) in user_starts.iter().enumerate().rev() {
            let end = user_starts
                .get(turn_idx + 1)
                .copied()
                .unwrap_or(prefix.len());
            if start >= end {
                continue;
            }
            let turn = &prefix[start..end];
            let turn_tokens: usize = turn.iter().map(estimate_message_tokens).sum();
            if *kept_tokens + turn_tokens <= remaining_budget {
                selected.splice(0..0, turn.iter().cloned());
                *kept_tokens += turn_tokens;
                continue;
            }

            let compact = Self::compact_prior_turn(turn);
            if compact.is_empty() {
                continue;
            }
            let compact_tokens: usize = compact.iter().map(estimate_message_tokens).sum();
            if *kept_tokens + compact_tokens <= remaining_budget {
                selected.splice(0..0, compact);
                *kept_tokens += compact_tokens;
            }
        }
        selected
    }

    /// Reduce a prior turn to the user message and the last text-only assistant
    /// reply, dropping tool calls and their (usually huge) results.
    fn compact_prior_turn(turn: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some(first) = turn.first()
            && first.get("role").and_then(Value::as_str) == Some("user")
        {
            out.push(first.clone());
        }
        if let Some(assistant) = turn.iter().rev().find(|m| {
            m.get("role").and_then(Value::as_str) == Some("assistant")
                && Self::assistant_has_text(m)
                && !Self::assistant_has_tool_calls(m)
        }) {
            out.push(assistant.clone());
        }
        out
    }

    fn assistant_has_tool_calls(message: &Value) -> bool {
        message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
    }

    fn assistant_has_text(message: &Value) -> bool {
        match message.get("content") {
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(blocks)) => !blocks.is_empty(),
            _ => false,
        }
    }

    /// Send one LLM request and return the response.
    ///
    /// Mirrors Python's `_request_model`:
    ///   - Builds the request parameters from `spec`.
    ///   - If the hook requests streaming, each content delta is forwarded to
    ///     `hook.on_stream` as it arrives from the provider.
    pub async fn request_model(
        &self,
        spec: &AgentRunSpec,
        messages: Vec<Value>,
        hook: Arc<dyn AgentHook>,
        context: &mut AgentHookContext,
    ) -> LLMResponse {
        log::info!(
            "Using model: {} reasoning effort: {}",
            spec.model,
            spec.reasoning_effort.clone().unwrap_or("none".to_string())
        );
        let tools = spec.tools.get_definitions();
        let tools_opt = if tools.is_empty() { None } else { Some(tools) };

        if hook.wants_streaming() {
            // `BoxedStreamCallback` is `'static + Send + Sync`, so it cannot
            // capture `&dyn AgentHook` or `&mut AgentHookContext`. Hold the hook
            // in an `Arc` and clone an owned context snapshot instead.
            let hook_cb = Arc::clone(&hook);
            let ctx_snapshot = context.clone();
            let progress_hook = Arc::clone(&hook_cb);
            let progress_ctx = ctx_snapshot.clone();
            let callback: BoxedStreamCallback = Box::new(move |delta: String| {
                let hook = Arc::clone(&hook_cb);
                let mut ctx = ctx_snapshot.clone();
                Box::pin(async move {
                    hook.on_stream(&mut ctx, &delta).await;
                })
            });
            let progress_cb: BoxedProgressCallback = Box::new(move |content, kind| {
                let hook = Arc::clone(&progress_hook);
                let mut ctx = progress_ctx.clone();
                Box::pin(async move {
                    match kind {
                        ProgressKind::ReasoningDelta => {
                            hook.on_reasoning_delta(&mut ctx, &content).await;
                        }
                        ProgressKind::ReasoningEnd => {
                            hook.on_reasoning_end(&mut ctx).await;
                        }
                        _ => {}
                    }
                })
            });

            return self
                .provider
                .chat_stream_with_retry_boxed(
                    messages,
                    tools_opt,
                    Some(spec.model.clone()),
                    spec.max_tokens,
                    spec.temperature,
                    spec.reasoning_effort.clone(),
                    None,
                    Some(callback),
                    Some(progress_cb),
                )
                .await;
        }

        self.provider
            .chat_with_retry(
                messages,
                tools_opt,
                Some(spec.model.clone()),
                spec.max_tokens,
                spec.temperature,
                spec.reasoning_effort.clone(),
                None,
            )
            .await
    }

    fn accumulate_usage(target: &mut LLMUsage, addition: &LLMUsage) {
        target.add(addition);
    }

    fn emit_checkpoint(spec: &AgentRunSpec, payload: Value) {
        if let Some(ref callback) = spec.checkpoint_callback {
            callback(payload);
        }
    }

    /// Index of the turn's first message (the latest user message) in `messages`.
    ///
    /// Everything before it is session history that is already persisted.
    fn turn_start_index(messages: &[Value]) -> usize {
        messages
            .iter()
            .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .unwrap_or(0)
    }

    /// Persist a step checkpoint holding the turn's messages so far.
    ///
    /// With a journal the snapshot is one small append and the session file is
    /// not rewritten. Without one, or when the journal cannot be written, the
    /// older session-metadata callback gets the same payload instead.
    fn emit_step_checkpoint(
        spec: &AgentRunSpec,
        step: StepKind,
        kind: &str,
        messages: &[Value],
        turn_start: usize,
    ) {
        let payload = checkpoint_payload::build(kind, &messages[turn_start.min(messages.len())..]);
        if let Some(journal) = &spec.journal {
            let written = journal.append(
                JournalRecord::StepCheckpoint {
                    turn_id: journal.turn_id().to_string(),
                    step,
                    payload: payload.clone(),
                },
                false,
            );
            if written {
                return;
            }
        }
        Self::emit_checkpoint(spec, payload);
    }

    /// Execute all tool calls and return their results, telemetry events, and
    /// the first fatal error (if any).
    ///
    /// The calls are grouped into batches by `partition_tool_batches`. Within a
    /// batch the calls are first *prepared* one after another (validation,
    /// authorization, guards), so approval prompts are asked one at a time in call
    /// order, and then *executed*, concurrently when the batch allows it. Every
    /// call yields exactly one `(result, event)`, in the order of `tool_calls`.
    ///
    /// Returns `(results, events, fatal_error, added_context)`; `added_context` is
    /// what post-execute hooks want the model to get once the batch is done.
    async fn execute_tools(
        spec: &AgentRunSpec,
        tool_calls: &[ToolCallRequest],
        external_lookup_counts: Arc<Mutex<HashMap<String, usize>>>,
        message_circuit_breaker: Arc<Mutex<MessageCircuitBreaker>>,
    ) -> (
        Vec<String>,
        Vec<HashMap<String, String>>,
        Option<String>,
        Vec<String>,
    ) {
        let mut added_context: Vec<String> = Vec::new();
        let mut results: Vec<String> = Vec::with_capacity(tool_calls.len());
        let mut events: Vec<HashMap<String, String>> = Vec::with_capacity(tool_calls.len());
        let mut fatal_error: Option<String> = None;

        for batch in Self::partition_tool_batches(spec, tool_calls) {
            let mut prepared = Vec::with_capacity(batch.len());
            for tool_call in &batch {
                prepared.push(
                    prepare_tool_call(
                        spec,
                        tool_call,
                        &external_lookup_counts,
                        &message_circuit_breaker,
                    )
                    .await,
                );
            }

            let outcomes: Vec<ToolOutcome> = if spec.concurrent_tools && batch.len() > 1 {
                futures::future::join_all(
                    batch
                        .iter()
                        .zip(prepared)
                        .map(|(tool_call, prepared)| complete_tool_call(spec, tool_call, prepared)),
                )
                .await
            } else {
                let mut outcomes = Vec::with_capacity(prepared.len());
                for (tool_call, prepared) in batch.iter().zip(prepared) {
                    outcomes.push(complete_tool_call(spec, tool_call, prepared).await);
                }
                outcomes
            };

            for (tool_call, mut outcome) in batch.iter().zip(outcomes) {
                added_context.extend(outcome.take_added_context());
                log::info!(
                    "Tool result: {}",
                    outcome.content().chars().take(100).collect::<String>()
                );
                let (result, event, fatal) = outcome.into_triple(&tool_call.name);
                results.push(result);
                events.push(event);
                if fatal_error.is_none() {
                    fatal_error = fatal;
                }
            }
        }

        (results, events, fatal_error, added_context)
    }

    /// Group tool calls into batches for (optionally concurrent) execution.
    ///
    /// When `spec.concurrent_tools` is `false` every call gets its own
    /// singleton batch, preserving strict sequential ordering.
    ///
    /// When concurrent execution is enabled, consecutive tool calls whose
    /// tool reports `concurrency_safe() == true` are merged into one batch
    /// (to be run in parallel).  A non-safe tool — or one not found in the
    /// registry — flushes the accumulated batch and becomes its own singleton,
    /// acting as a serialisation barrier.  This mirrors the Python behaviour
    /// where `tool.concurrency_safe` is checked via attribute access.
    fn partition_tool_batches<'a>(
        spec: &AgentRunSpec,
        tool_calls: &'a [ToolCallRequest],
    ) -> Vec<Vec<&'a ToolCallRequest>> {
        if !spec.concurrent_tools {
            return tool_calls.iter().map(|tc| vec![tc]).collect();
        }

        let mut batches: Vec<Vec<&ToolCallRequest>> = Vec::new();
        let mut current: Vec<&ToolCallRequest> = Vec::new();

        for tool_call in tool_calls {
            let can_batch = spec
                .tools
                .get(&tool_call.name)
                .map(|t| t.concurrency_safe())
                .unwrap_or(false);

            if can_batch {
                current.push(tool_call);
            } else {
                if !current.is_empty() {
                    batches.push(std::mem::take(&mut current));
                }
                batches.push(vec![tool_call]);
            }
        }

        if !current.is_empty() {
            batches.push(current);
        }

        batches
    }

    /// Run one tool call through the stage pipeline (see
    /// [`crate::agent::tool_pipeline`]) and flatten the outcome.
    ///
    /// The run loop prepares and executes whole batches through
    /// [`Self::execute_tools`]; this single-call form exists for the tests.
    ///
    /// Returns `(result, event, fatal_error)`:
    ///   - `result`      — string fed back to the LLM as the tool result.
    ///   - `event`       — telemetry map (`"name"`, `"status"`, `"detail"`).
    ///   - `fatal_error` — `Some(msg)` when the message circuit breaker trips
    ///     (always abort), or when `spec.fail_on_tool_error` is
    ///     set and an error occurred; the agent loop should abort.
    #[cfg(test)]
    async fn run_tool(
        spec: &AgentRunSpec,
        tool_call: &ToolCallRequest,
        external_lookup_counts: Arc<Mutex<HashMap<String, usize>>>,
        message_circuit_breaker: Arc<Mutex<MessageCircuitBreaker>>,
    ) -> (String, HashMap<String, String>, Option<String>) {
        crate::agent::tool_pipeline::run_tool_call(
            spec,
            tool_call,
            external_lookup_counts,
            message_circuit_breaker,
        )
        .await
        .into_triple(&tool_call.name)
    }

    fn append_final_message(messages: &mut Vec<Value>, content: Option<&str>) {
        if content.is_none() {
            return;
        }
        if !messages.is_empty()
            && messages
                .last()
                .and_then(|m| m.get("role").and_then(Value::as_str))
                == Some("assistant")
            && messages
                .last()
                .and_then(|m| m.get("tool_calls").and_then(Value::as_array))
                .is_none()
        {
            if messages
                .last()
                .and_then(|m| m.get("content").and_then(Value::as_str))
                == content
            {
                return;
            }
            let last_idx = messages.len() - 1;
            messages[last_idx] =
                build_assistant_message(content, Option::None, Option::None, Option::None);
            return;
        }
        messages.push(build_assistant_message(
            content,
            Option::None,
            Option::None,
            Option::None,
        ));
    }

    fn format_provider_error_for_user(detail: Option<&str>, fallback: &str) -> String {
        let detail = detail.unwrap_or("").trim();
        if is_unsupported_image_input_error(Some(detail)) {
            return UNSUPPORTED_IMAGE_INPUT_MESSAGE.to_string();
        }
        if detail.is_empty() {
            return fallback.to_string();
        }
        format!("Error: {detail}\n{fallback}")
    }

    async fn abort_with_provider_error(
        spec: &AgentRunSpec,
        hook: &Arc<dyn AgentHook>,
        ctx: &mut AgentHookContext,
        messages: &mut Vec<Value>,
        detail: Option<&str>,
    ) -> String {
        let fallback = spec
            .error_message
            .as_deref()
            .unwrap_or(DEFAULT_ERROR_MESSAGE);
        let error_msg = Self::format_provider_error_for_user(detail, fallback);
        if hook.wants_streaming() {
            hook.on_stream(ctx, &error_msg).await;
        }
        hook.on_stream_end(ctx, false).await;
        Self::append_final_message(messages, Some(&error_msg));
        log::error!("Provider-signalled error: {}", error_msg);
        ctx.stop_reason = Some("error".to_string());
        ctx.error = Some(error_msg.clone());
        ctx.final_content = Some(error_msg.clone());
        hook.after_iteration(ctx).await;
        error_msg
    }

    async fn request_finalization_retry(
        &self,
        spec: &AgentRunSpec,
        messages: &[Value],
    ) -> LLMResponse {
        let mut retry_messages = messages.to_vec();
        retry_messages.push(build_finalization_retry_message());
        self.provider
            .chat_with_retry(
                retry_messages,
                Option::None,
                Some(spec.model.clone()),
                spec.max_tokens,
                spec.temperature,
                spec.reasoning_effort.clone(),
                Option::None,
            )
            .await
    }

    /// Main agent iteration loop.
    ///
    /// Calls the LLM repeatedly, executing any tool calls it requests, until the
    /// model produces a final text response, an error occurs, or `max_iterations`
    /// is exhausted.  Returns a fully-populated [`AgentRunResult`].
    pub async fn run(&self, spec: AgentRunSpec) -> AgentRunResult {
        // ── Initialise per-run state ──────────────────────────────────────────
        let hook: Arc<dyn AgentHook> = spec.hook.clone().unwrap_or_else(|| Arc::new(NoopHook));

        let mut messages = spec.initial_messages.clone();
        let turn_start = Self::turn_start_index(&messages);
        let mut usage = LLMUsage::new();
        let mut all_tool_events: Vec<HashMap<String, String>> = Vec::new();
        let mut tools_used: Vec<String> = Vec::new();
        let mut stop_reason = "completed".to_string();
        let mut final_result_content: Option<String> = None;
        let mut final_error: Option<String> = None;

        let external_lookup_counts: Arc<Mutex<HashMap<String, usize>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let message_circuit_breaker: Arc<Mutex<MessageCircuitBreaker>> = Arc::new(Mutex::new(
            MessageCircuitBreaker::new(DEFAULT_N_IDENTICAL_MESSAGES),
        ));

        let mut empty_retries = 0usize;
        let mut length_recoveries = 0usize;
        let mut repetition_recoveries = 0usize;
        // Tracks whether the loop ran to completion without breaking — Rust's
        // equivalent of Python's `for … else` idiom.
        let mut exhausted = true;

        'outer: for iteration in 0..spec.max_iterations {
            // ── Context governance ────────────────────────────────────────────
            let backfilled = Self::backfill_missing_tool_results(&messages);
            let compacted = Self::microcompact(&backfilled);
            let reasoning_trimmed = self.drop_stale_reasoning(&spec, &compacted);
            let shrunk = self.shrink_old_tool_traffic_if_large(&spec, &reasoning_trimmed);
            let budgeted = self.apply_tool_result_budget(&spec, &shrunk);
            let messages_for_model = self.snip_history(&spec, budgeted);

            if iteration == 0 {
                // Later model requests are covered by the `tools_completed` checkpoint.
                Self::emit_step_checkpoint(
                    &spec,
                    StepKind::PreModel,
                    checkpoint_payload::TYPE_PRE_MODEL,
                    &messages,
                    turn_start,
                );
            }
            let mut ctx = AgentHookContext::new(iteration, messages.clone());
            ctx.channel = spec.channel.clone();
            ctx.chat_id = spec.chat_id.clone();
            hook.before_iteration(&mut ctx).await;

            log::debug!(
                "Messages for model: {}",
                messages_for_model
                    .clone()
                    .iter()
                    .map(|m| m.to_string().chars().take(400).collect::<String>())
                    .collect::<Vec<String>>()
                    .join("\n")
            );
            crash_point("before_model");
            // ── LLM call ──────────────────────────────────────────────────────
            let response = self
                .request_model(
                    &spec,
                    messages_for_model.clone(),
                    Arc::clone(&hook),
                    &mut ctx,
                )
                .await;
            log::info!(
                "Response: {}",
                response
                    .content
                    .clone()
                    .unwrap_or("".to_string())
                    .chars()
                    .take(400)
                    .collect::<String>()
            );
            log::info!("Usage: {}", response.usage);

            Self::accumulate_usage(&mut usage, &response.usage);
            ctx.usage = response.usage;
            ctx.response = Some(response.clone());

            // ── Runaway generation (looping, or all budget spent on reasoning) ─
            // The reply is discarded, never replayed and never re-sent verbatim: the same
            // request would usually run away again.
            if let Some(runaway) = RunawayGeneration::classify(&response) {
                hook.on_stream_end(&mut ctx, true).await;
                if repetition_recoveries < MAX_REPETITION_RECOVERIES {
                    log::warn!(
                        "{}; retrying with a corrective prompt ({}/{})",
                        runaway.description(),
                        repetition_recoveries + 1,
                        MAX_REPETITION_RECOVERIES
                    );
                    messages.push(runaway.recovery_message());
                    repetition_recoveries += 1;
                    hook.after_iteration(&mut ctx).await;
                    continue;
                }
                log::warn!("{}; giving up after corrective retries", runaway.description());
                let stopped_message = runaway.stopped_message();
                stop_reason = RUNAWAY_STOP_REASON.to_string();
                Self::append_final_message(&mut messages, Some(stopped_message));
                ctx.stop_reason = Some(RUNAWAY_STOP_REASON.to_string());
                hook.after_iteration(&mut ctx).await;
                final_result_content = Some(stopped_message.to_string());
                exhausted = false;
                break 'outer;
            }

            // ── Tool calls branch ─────────────────────────────────────────────
            if !response.tool_calls.is_empty() {
                if response.finish_reason == "length" && length_recoveries < MAX_LENGTH_RECOVERIES {
                    hook.on_stream_end(&mut ctx, true).await;
                    log::warn!(
                        "Tool call response truncated (finish_reason=length); skipping execution"
                    );
                    messages.push(build_truncated_tool_call_recovery_message());
                    length_recoveries += 1;
                    hook.after_iteration(&mut ctx).await;
                    continue;
                }
                log::info!(
                    "Tool calls: {}",
                    response
                        .tool_calls
                        .iter()
                        .map(|tc| tc.to_string())
                        .collect::<Vec<String>>()
                        .join("\n")
                );
                hook.on_stream_end(&mut ctx, true).await;

                let tool_calls_json: Vec<Value> = response
                    .tool_calls
                    .iter()
                    .map(|tc| tc.to_openai_tool_call())
                    .collect();
                let thinking = Self::thinking_blocks_as_values(response.thinking_blocks.as_ref());
                let assistant_msg = build_assistant_message(
                    response.content.as_deref(),
                    Some(tool_calls_json),
                    response.reasoning_content.as_deref(),
                    thinking,
                );
                log::info!(
                    "Assistant message: {}",
                    assistant_msg
                        .clone()
                        .to_string()
                        .chars()
                        .take(400)
                        .collect::<String>()
                );
                messages.push(assistant_msg);
                Self::emit_step_checkpoint(
                    &spec,
                    StepKind::PreTool,
                    checkpoint_payload::TYPE_AWAITING_TOOLS,
                    &messages,
                    turn_start,
                );

                ctx.tool_calls = response.tool_calls.clone();
                hook.on_tool_calls(&mut ctx).await;

                let (results, events, fatal_error, added_context) = Self::execute_tools(
                    &spec,
                    &response.tool_calls,
                    Arc::clone(&external_lookup_counts),
                    Arc::clone(&message_circuit_breaker),
                )
                .await;

                // A blocked call never ran, so it does not count as a used tool.
                for (tc, event) in response.tool_calls.iter().zip(&events) {
                    let blocked = event.get("status").map(String::as_str)
                        == Some(ToolStatus::Blocked.as_str());
                    if !blocked && !tools_used.contains(&tc.name) {
                        tools_used.push(tc.name.clone());
                    }
                }
                all_tool_events.extend(events.clone());
                ctx.tool_events = events;

                if let Some(err) = fatal_error.as_ref().filter(|e| !is_tripped_error(e)) {
                    log::error!("Fatal tool error: {}", err);
                    let error_msg = format!(
                        "Error: {}\n{}",
                        err,
                        spec.error_message
                            .as_deref()
                            .unwrap_or(DEFAULT_ERROR_MESSAGE)
                    );
                    stop_reason = "tool_error".to_string();
                    Self::append_final_message(&mut messages, Some(&error_msg));
                    ctx.stop_reason = Some("tool_error".to_string());
                    ctx.error = Some(err.clone());
                    hook.after_iteration(&mut ctx).await;
                    final_result_content = Some(error_msg.to_string());
                    final_error = Some(err.clone());
                    exhausted = false;
                    break 'outer;
                }

                // Append the tool result messages. The pipeline already normalised
                // each result, so the transcript and the journal hold the same text.
                for (tc, result) in response.tool_calls.iter().zip(results) {
                    let tool_msg = serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "name": tc.name,
                        "content": coerce_tool_execute_result(result),
                    });
                    ctx.tool_results.push(tool_msg.clone());
                    messages.push(tool_msg);
                }
                // Only now, after every result of the batch, so each call keeps
                // its result right behind it. Saved for the model, not shown as a chat turn.
                if !added_context.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": added_context.join("

"),
                        HIDDEN_HISTORY_KEY: true,
                    }));
                }

                if fatal_error.as_deref().is_some_and(is_tripped_error) {
                    log::warn!("{CIRCUIT_BREAKER_USER_MESSAGE}");
                    stop_reason = CIRCUIT_BREAKER_STOP_REASON.to_string();
                    Self::append_final_message(&mut messages, Some(CIRCUIT_BREAKER_USER_MESSAGE));
                    ctx.stop_reason = Some(CIRCUIT_BREAKER_STOP_REASON.to_string());
                    ctx.error = fatal_error.clone();
                    hook.after_iteration(&mut ctx).await;
                    final_result_content = Some(CIRCUIT_BREAKER_USER_MESSAGE.to_string());
                    final_error = fatal_error;
                    exhausted = false;
                    break 'outer;
                }

                crash_point("after_tools_before_checkpoint");
                Self::emit_step_checkpoint(
                    &spec,
                    StepKind::PreModel,
                    checkpoint_payload::TYPE_TOOLS_COMPLETED,
                    &messages,
                    turn_start,
                );
                empty_retries = 0;
                length_recoveries = 0;
                repetition_recoveries = 0;
                hook.after_iteration(&mut ctx).await;
                continue;
            }

            // ── Text response branch ──────────────────────────────────────────
            let content = hook.finalize_content(&ctx, response.content.clone());

            // Provider-signalled error — surface it before empty-retry logic
            // so streaming clients receive the message in the open bubble
            // instead of an empty stream_end.
            if response.finish_reason == "error" {
                let error_msg = Self::abort_with_provider_error(
                    &spec,
                    &hook,
                    &mut ctx,
                    &mut messages,
                    content.as_deref().or(response.content.as_deref()),
                )
                .await;
                stop_reason = "error".to_string();
                final_result_content = Some(error_msg.clone());
                final_error = Some(error_msg);
                exhausted = false;
                break 'outer;
            }

            // Blank with retries remaining — keep going.
            if is_blank_text(content.as_deref()) && empty_retries < MAX_EMPTY_RETRIES {
                hook.on_stream_end(&mut ctx, false).await;
                ctx.final_content = content;
                hook.after_iteration(&mut ctx).await;
                empty_retries += 1;
                continue;
            }

            // Blank with retries exhausted — one last finalization attempt.
            let (final_content, finish_reason) = if is_blank_text(content.as_deref()) {
                let retry_resp = self
                    .request_finalization_retry(&spec, &messages_for_model)
                    .await;
                Self::accumulate_usage(&mut usage, &retry_resp.usage);
                let retry_content = hook.finalize_content(&ctx, retry_resp.content.clone());
                (retry_content, retry_resp.finish_reason)
            } else {
                log::info!("final_content: {:?}", content);
                (content, response.finish_reason.clone())
            };

            // Length-truncated response — append partial + recovery prompt.
            if finish_reason == "length" && length_recoveries < MAX_LENGTH_RECOVERIES {
                hook.on_stream_end(&mut ctx, true).await;
                let partial_thinking =
                    Self::thinking_blocks_as_values(response.thinking_blocks.as_ref());
                let partial_msg = build_assistant_message(
                    final_content.as_deref(),
                    None,
                    response.reasoning_content.as_deref(),
                    partial_thinking,
                );
                messages.push(partial_msg);
                messages.push(build_length_recovery_message());
                ctx.final_content = final_content;
                hook.after_iteration(&mut ctx).await;
                length_recoveries += 1;
                continue;
            }

            // Finalization retry (or a late-arriving provider error) can still
            // signal failure after the original response looked blank.
            if finish_reason == "error" {
                let error_msg = Self::abort_with_provider_error(
                    &spec,
                    &hook,
                    &mut ctx,
                    &mut messages,
                    final_content.as_deref(),
                )
                .await;
                stop_reason = "error".to_string();
                final_result_content = Some(error_msg.clone());
                final_error = Some(error_msg);
                exhausted = false;
                break 'outer;
            }

            hook.on_stream_end(&mut ctx, false).await;

            // Still blank after all retry paths.
            if is_blank_text(final_content.as_deref()) {
                stop_reason = "empty_final_response".to_string();
                Self::append_final_message(&mut messages, Some(EMPTY_FINAL_RESPONSE_MESSAGE));
                ctx.stop_reason = Some("empty_final_response".to_string());
                hook.after_iteration(&mut ctx).await;
                final_result_content = Some(EMPTY_FINAL_RESPONSE_MESSAGE.to_string());
                exhausted = false;
                break 'outer;
            }

            // Normal completion.
            let normal_thinking =
                Self::thinking_blocks_as_values(response.thinking_blocks.as_ref());
            let assistant_msg = build_assistant_message(
                final_content.as_deref(),
                None,
                response.reasoning_content.as_deref(),
                normal_thinking,
            );
            messages.push(assistant_msg);
            Self::emit_step_checkpoint(
                &spec,
                StepKind::Final,
                checkpoint_payload::TYPE_FINAL,
                &messages,
                turn_start,
            );
            ctx.final_content = final_content.clone();
            hook.after_iteration(&mut ctx).await;
            final_result_content = final_content;
            exhausted = false;
            break 'outer;
        }

        // ── Post-loop: max_iterations exhausted ───────────────────────────────
        if exhausted {
            stop_reason = "max_iterations".to_string();
            let max_iter_msg = spec.max_iterations_message.as_deref();
            Self::append_final_message(&mut messages, max_iter_msg);
            final_result_content = max_iter_msg.map(str::to_string);
        }

        AgentRunResult {
            final_content: final_result_content,
            messages,
            tools_used,
            usage,
            stop_reason,
            error: final_error,
            tool_events: all_tool_events,
        }
    }

    /// Convert `LLMResponse::thinking_blocks` into the `Vec<Value>` form that
    /// `build_assistant_message` expects.
    fn thinking_blocks_as_values(
        blocks: Option<&Vec<HashMap<String, serde_json::Value>>>,
    ) -> Option<Vec<Value>> {
        blocks.map(|tb| {
            tb.iter()
                .map(|m| Value::Object(m.clone().into_iter().collect()))
                .collect()
        })
    }
}

/// No-op fallback hook used when `AgentRunSpec::hook` is `None`.
struct NoopHook;

#[async_trait::async_trait]
impl AgentHook for NoopHook {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::message::MessageTool;
    use crate::agent::tools::test_support::{NamedTool, ScriptedTool, spec_with_tool};
    use crate::bus::events::OutboundMessage;
    use crate::providers::base::{GenerationSettings, LLMProviderDyn, LLMResponse};
    use crate::providers::registry::ProviderSpec;
    use crate::providers::generation_guard::REPETITION_FINISH_REASON;
    use crate::utils::runtime::{
        REASONING_BUDGET_RECOVERY_PROMPT, REASONING_BUDGET_STOPPED_MESSAGE,
        REPETITION_RECOVERY_PROMPT, REPETITION_STOPPED_MESSAGE,
    };

    fn unused_message_circuit_breaker() -> Arc<Mutex<MessageCircuitBreaker>> {
        Arc::new(Mutex::new(MessageCircuitBreaker::new(
            DEFAULT_N_IDENTICAL_MESSAGES,
        )))
    }

    /// Minimal provider that satisfies `LLMProviderDyn` for tests that don't
    /// exercise the provider (e.g. `normalize_tool_result`).
    struct StubProvider {
        settings: GenerationSettings,
    }

    impl StubProvider {
        fn new_boxed() -> Arc<dyn LLMProviderDyn> {
            Arc::new(Self {
                settings: GenerationSettings::new(),
            })
        }
    }

    #[async_trait::async_trait]
    impl LLMProviderDyn for StubProvider {
        fn api_key(&self) -> Option<String> {
            None
        }
        fn api_base(&self) -> Option<String> {
            None
        }
        fn extra_headers(&self) -> Option<std::collections::HashMap<String, String>> {
            None
        }
        fn generation_settings(&self) -> &GenerationSettings {
            &self.settings
        }
        fn generation_settings_mut(&mut self) -> &mut GenerationSettings {
            &mut self.settings
        }
        fn spec(&self) -> Option<&ProviderSpec> {
            None
        }
        fn get_default_model(&self) -> String {
            String::new()
        }
        async fn chat(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            unimplemented!()
        }
        async fn safe_chat(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            unimplemented!()
        }
        async fn chat_with_retry(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            LLMResponse {
                content: Some("Hello, world!".to_string()),
                finish_reason: "stop".to_string(),
                tool_calls: Vec::new(),
                usage: LLMUsage::new(),
                reasoning_content: None,
                thinking_blocks: None,
            }
        }
        async fn chat_stream_with_retry_boxed(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
            _: Option<BoxedStreamCallback>,
            _: Option<BoxedProgressCallback>,
        ) -> LLMResponse {
            unimplemented!()
        }
    }

    fn make_runner() -> AgentRunner {
        AgentRunner::new(StubProvider::new_boxed())
    }

    struct FixedResponseProvider {
        settings: GenerationSettings,
        response: LLMResponse,
    }

    impl FixedResponseProvider {
        fn new_boxed(response: LLMResponse) -> Arc<dyn LLMProviderDyn> {
            Arc::new(Self {
                settings: GenerationSettings::new(),
                response,
            })
        }
    }

    #[async_trait::async_trait]
    impl LLMProviderDyn for FixedResponseProvider {
        fn api_key(&self) -> Option<String> {
            None
        }
        fn api_base(&self) -> Option<String> {
            None
        }
        fn extra_headers(&self) -> Option<std::collections::HashMap<String, String>> {
            None
        }
        fn generation_settings(&self) -> &GenerationSettings {
            &self.settings
        }
        fn generation_settings_mut(&mut self) -> &mut GenerationSettings {
            &mut self.settings
        }
        fn spec(&self) -> Option<&ProviderSpec> {
            None
        }
        fn get_default_model(&self) -> String {
            String::new()
        }
        async fn chat(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.response.clone()
        }
        async fn safe_chat(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.response.clone()
        }
        async fn chat_with_retry(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.response.clone()
        }
        async fn chat_stream_with_retry_boxed(
            &self,
            _: Vec<Value>,
            _: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
            _: Option<BoxedStreamCallback>,
            _: Option<BoxedProgressCallback>,
        ) -> LLMResponse {
            self.response.clone()
        }
    }

    struct RecordingHook {
        wants_stream: bool,
        stream_content: Mutex<String>,
    }

    impl RecordingHook {
        fn streaming() -> Arc<Self> {
            Arc::new(Self {
                wants_stream: true,
                stream_content: Mutex::new(String::new()),
            })
        }

        fn streamed(&self) -> String {
            self.stream_content
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentHook for RecordingHook {
        fn wants_streaming(&self) -> bool {
            self.wants_stream
        }

        async fn on_stream(&self, _ctx: &mut AgentHookContext, delta: &str) {
            self.stream_content
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_str(delta);
        }
    }

    fn vision_error_response() -> LLMResponse {
        LLMResponse {
            content: Some("No endpoints found that support image input".to_string()),
            finish_reason: "error".to_string(),
            tool_calls: Vec::new(),
            usage: LLMUsage::new(),
            reasoning_content: None,
            thinking_blocks: None,
        }
    }

    #[test]
    fn test_default_spec() {
        let spec = AgentRunSpec::default();
        assert_eq!(spec.initial_messages, Vec::<Value>::new());
        assert_eq!(spec.model, String::new());
        assert_eq!(spec.max_iterations, 0);
        assert_eq!(spec.max_tool_result_chars, 0);
        assert_eq!(spec.temperature, None);
    }

    #[test]
    fn test_default_result() {
        let result = AgentRunResult::default();
        println!("result: {:?}", result);
        assert_eq!(result.final_content, None);
        assert_eq!(result.messages, Vec::<Value>::new());
        assert_eq!(result.tools_used, Vec::<String>::new());
        assert_eq!(result.usage, LLMUsage::new());
        assert_eq!(result.stop_reason, "completed");
        assert_eq!(result.error, None);
    }

    #[test]
    fn test_backfill_missing_tool_results() {
        // No tool calls at all — messages returned unchanged.
        let no_tools = vec![
            serde_json::json!({"role": "user", "content": "hello"}),
            serde_json::json!({"role": "assistant", "content": "hi"}),
        ];
        let result = AgentRunner::backfill_missing_tool_results(&no_tools);
        assert_eq!(result, no_tools);
    }

    #[test]
    fn test_all_tools_with_matching_results() {
        // All tool calls already have matching results — no insertion.
        let fulfilled = vec![
            serde_json::json!({"role": "user", "content": "go"}),
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{"id": "call_1", "function": {"name": "read_file"}}]
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "call_1", "name": "read_file", "content": "data"}),
        ];
        let result = AgentRunner::backfill_missing_tool_results(&fulfilled);
        assert_eq!(result, fulfilled);
    }

    #[test]
    fn test_backfill_missing_tool_results_with_missing_results() {
        // One orphaned tool call — a synthetic result should be inserted after the assistant message.
        let orphaned = vec![
            serde_json::json!({"role": "user", "content": "go"}),
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{"id": "call_missing", "function": {"name": "exec"}}]
            }),
            serde_json::json!({"role": "assistant", "content": "done"}),
        ];
        let result = AgentRunner::backfill_missing_tool_results(&orphaned);
        assert_eq!(result.len(), 4);
        let inserted = &result[2];
        assert_eq!(inserted["role"], "tool");
        assert_eq!(inserted["tool_call_id"], "call_missing");
        assert_eq!(inserted["name"], "exec");
        assert_eq!(inserted["content"], BACKFILL_CONTENT);
    }

    #[test]
    fn test_two_orphaned_calls_in_same_assistant_message() {
        // Two orphaned calls in the same assistant message — both get synthetic results inserted
        // in order, before the next non-tool message.
        let two_orphaned = vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [
                    {"id": "id_a", "function": {"name": "grep"}},
                    {"id": "id_b", "function": {"name": "glob"}},
                ]
            }),
            serde_json::json!({"role": "assistant", "content": "done"}),
        ];
        let result = AgentRunner::backfill_missing_tool_results(&two_orphaned);
        assert_eq!(result.len(), 4);
        assert_eq!(result[1]["tool_call_id"], "id_a");
        assert_eq!(result[2]["tool_call_id"], "id_b");
        assert_eq!(result[3]["role"], "assistant");
    }

    #[test]
    fn test_backfill_mixed_fulfilled_and_orphaned() {
        // Mixed: one fulfilled, one orphaned — only the unfulfilled one gets backfilled.
        let mixed = vec![
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [
                    {"id": "present", "function": {"name": "read_file"}},
                    {"id": "absent",  "function": {"name": "exec"}},
                ]
            }),
            serde_json::json!({"role": "tool", "tool_call_id": "present", "name": "read_file", "content": "ok"}),
        ];
        let result = AgentRunner::backfill_missing_tool_results(&mixed);
        assert_eq!(result.len(), 3);
        let backfilled = result
            .iter()
            .find(|m| m["tool_call_id"] == "absent")
            .unwrap();
        assert_eq!(backfilled["name"], "exec");
        assert_eq!(backfilled["content"], BACKFILL_CONTENT);
    }

    #[test]
    fn test_microcompact_no_change_when_few_results() {
        // Fewer compactable results than the keep-recent threshold — no compaction.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS);
        let messages: Vec<Value> = (0..MICROCOMPACT_KEEP_RECENT)
            .map(|_| serde_json::json!({"role": "tool", "name": "read_file", "content": large_content}))
            .collect();
        assert_eq!(messages.len(), MICROCOMPACT_KEEP_RECENT);
        assert_eq!(MICROCOMPACT_MIN_CHARS, large_content.len());
        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_microcompact_collapses_stale_large_results() {
        // Build MICROCOMPACT_KEEP_RECENT + 2 large compactable results.
        // The first 2 (stale) should be collapsed; the rest stay intact.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let total = MICROCOMPACT_KEEP_RECENT + 2;
        let messages: Vec<Value> = (0..total)
            .map(|_| serde_json::json!({"role": "tool", "name": "read_file", "content": large_content}))
            .collect();

        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result.len(), total);

        // First 2 are stale and large — must be collapsed.
        for item in result.iter().take(2) {
            assert_eq!(item["content"], "[read_file result omitted from context]");
        }
        // Remaining MICROCOMPACT_KEEP_RECENT are untouched.
        for item in result.iter().skip(2) {
            assert_eq!(item["content"], large_content.as_str());
        }
    }

    #[test]
    fn test_microcompact_skips_small_stale_results() {
        // Stale results below MICROCOMPACT_MIN_CHARS are left alone.
        let small_content = "x".repeat(MICROCOMPACT_MIN_CHARS - 1);
        let total = MICROCOMPACT_KEEP_RECENT + 1;
        let messages: Vec<Value> = (0..total)
            .map(|_| serde_json::json!({"role": "tool", "name": "grep", "content": small_content}))
            .collect();

        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_microcompact_ignores_non_compactable_tools() {
        // Tool messages whose name is not in COMPACTABLE_TOOLS are never touched.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let total = MICROCOMPACT_KEEP_RECENT + 2;
        let messages: Vec<Value> = (0..total)
            .map(|_| serde_json::json!({"role": "tool", "name": "custom_tool", "content": large_content}))
            .collect();

        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_microcompact_never_collapses_current_turn_results() {
        // Tools after the last user message are the current turn, including
        // earlier assistant rounds. They must stay intact even when they
        // outnumber MICROCOMPACT_KEEP_RECENT.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let tool =
            serde_json::json!({"role": "tool", "name": "read_file", "content": large_content});
        let mut messages = vec![
            serde_json::json!({"role": "user", "content": "do the task"}),
            serde_json::json!({"role": "assistant", "content": "round 1"}),
        ];
        messages.extend((0..MICROCOMPACT_KEEP_RECENT + 1).map(|_| tool.clone()));
        messages.push(serde_json::json!({"role": "assistant", "content": "round 2"}));
        messages.push(tool);

        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_microcompact_still_collapses_previous_turn_results() {
        // Compactable results before the last user message are still stale.
        // Current-turn tools (including earlier rounds) do not count toward
        // KEEP_RECENT and are left intact.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let tool =
            serde_json::json!({"role": "tool", "name": "read_file", "content": large_content});
        let omitted = "[read_file result omitted from context]";
        let previous_count = MICROCOMPACT_KEEP_RECENT + 2;

        let mut messages = vec![serde_json::json!({"role": "user", "content": "old question"})];
        messages.extend((0..previous_count).map(|_| tool.clone()));
        messages.push(serde_json::json!({"role": "assistant", "content": "done"}));
        messages.push(serde_json::json!({"role": "user", "content": "next question"}));
        messages.push(serde_json::json!({"role": "assistant", "content": "round 1"}));
        messages.push(tool.clone());
        messages.push(serde_json::json!({"role": "assistant", "content": "round 2"}));
        messages.push(tool);

        let result = AgentRunner::microcompact(&messages);
        assert_eq!(result.len(), messages.len());

        // First two previous-turn tools are stale and large — collapsed.
        // previous-turn tools occupy indices 1..=previous_count.
        assert_eq!(result[1]["content"], omitted);
        assert_eq!(result[2]["content"], omitted);
        for item in &result[3..=previous_count] {
            assert_eq!(item["content"], large_content.as_str());
        }
        // Last user message onward is untouched.
        let current_turn_start = previous_count + 2; // assistant after old tools, then user
        assert_eq!(
            &result[current_turn_start..],
            &messages[current_turn_start..]
        );
    }

    /// An assistant reply carrying a signed Anthropic thinking block.
    fn signed_thinking_reply() -> Value {
        serde_json::json!({
            "role": "assistant",
            "content": "answer",
            "thinking_blocks": [{"type": "thinking", "thinking": "", "signature": "sig"}],
        })
    }

    #[test]
    fn test_microcompact_keeps_results_before_signed_thinking() {
        // Stale results that precede a signed thinking block belong to the
        // prefix it is bound to; collapsing them would trigger a 400.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let tool =
            serde_json::json!({"role": "tool", "name": "web_search", "content": large_content});
        let mut messages = vec![serde_json::json!({"role": "user", "content": "q1"})];
        messages.extend((0..MICROCOMPACT_KEEP_RECENT + 2).map(|_| tool.clone()));
        messages.push(signed_thinking_reply());
        messages.push(serde_json::json!({"role": "user", "content": "q2"}));

        let result = AgentRunner::microcompact(&messages);

        assert_eq!(result, messages);
    }

    #[test]
    fn test_microcompact_collapses_results_after_last_signed_thinking() {
        // Results after the last signed block are not bound yet, so the usual
        // keep-recent rule still applies to them.
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let tool =
            serde_json::json!({"role": "tool", "name": "web_search", "content": large_content});
        let omitted = "[web_search result omitted from context]";
        let mut messages = vec![
            serde_json::json!({"role": "user", "content": "q1"}),
            tool.clone(),
            signed_thinking_reply(),
            serde_json::json!({"role": "user", "content": "q2"}),
        ];
        let unbound_start = messages.len();
        messages.extend((0..MICROCOMPACT_KEEP_RECENT + 2).map(|_| tool.clone()));
        messages.push(serde_json::json!({"role": "assistant", "content": "plain"}));
        messages.push(serde_json::json!({"role": "user", "content": "q3"}));

        let result = AgentRunner::microcompact(&messages);

        assert_eq!(&result[..unbound_start], &messages[..unbound_start]);
        assert_eq!(result[unbound_start]["content"], omitted);
        assert_eq!(result[unbound_start + 1]["content"], omitted);
        assert_eq!(result[unbound_start + 2]["content"], large_content.as_str());
    }

    #[test]
    fn test_microcompact_ignores_unsigned_reasoning_items() {
        // The OpenAI Responses replay log is not bound to a prefix, so it must
        // not freeze compaction (and neither does an unsigned thinking block).
        let large_content = "x".repeat(MICROCOMPACT_MIN_CHARS + 1);
        let tool =
            serde_json::json!({"role": "tool", "name": "read_file", "content": large_content});
        let mut messages = vec![serde_json::json!({"role": "user", "content": "q1"})];
        messages.extend((0..MICROCOMPACT_KEEP_RECENT + 1).map(|_| tool.clone()));
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": "answer",
            "thinking_blocks": [
                {"type": "openai_responses_item", "item": {"type": "reasoning", "encrypted_content": "enc"}},
                {"type": "thinking", "thinking": "hmm", "signature": ""},
            ],
        }));
        messages.push(serde_json::json!({"role": "user", "content": "q2"}));

        let result = AgentRunner::microcompact(&messages);

        assert_eq!(
            result[1]["content"],
            "[read_file result omitted from context]"
        );
        assert_eq!(result[2]["content"], large_content.as_str());
    }

    // ── normalize_tool_result ─────────────────────────────────────────────────

    #[test]
    fn test_normalize_null_result_replaced() {
        // Null input is replaced by ensure_nonempty_tool_result with a non-empty message.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let out = runner.normalize_tool_result(&spec, "call_1", "my_tool", Value::Null);
        match out {
            Value::String(s) => assert!(!s.is_empty()),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn test_normalize_blank_string_result_replaced() {
        // A whitespace-only string is also considered empty and gets replaced.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let out =
            runner.normalize_tool_result(&spec, "call_1", "my_tool", Value::String("   ".into()));
        match out {
            Value::String(s) => assert!(!s.trim().is_empty()),
            other => panic!("expected non-blank String, got {other:?}"),
        }
    }

    #[test]
    fn test_normalize_content_within_limit_unchanged() {
        // A short result within max_tool_result_chars is returned as-is.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let content = "hello world".to_string();
        let out = runner.normalize_tool_result(
            &spec,
            "call_1",
            "my_tool",
            Value::String(content.clone()),
        );
        assert_eq!(out, Value::String(content));
    }

    #[test]
    fn test_normalize_content_truncated_when_over_limit() {
        // A string longer than max_tool_result_chars is truncated (no workspace, so no persist).
        let runner = make_runner();
        let limit = 20;
        let spec = AgentRunSpec {
            max_tool_result_chars: limit,
            ..Default::default()
        };
        let long_content = "a".repeat(limit + 50);
        let out =
            runner.normalize_tool_result(&spec, "call_1", "my_tool", Value::String(long_content));
        match out {
            Value::String(s) => assert!(s.len() <= limit + "\n... (truncated)".len()),
            other => panic!("expected truncated String, got {other:?}"),
        }
    }

    #[test]
    fn test_normalize_zero_limit_disables_truncation() {
        // max_tool_result_chars = 0 means unlimited: even very long content is not truncated.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 0,
            ..Default::default()
        };
        let long_content = "z".repeat(10_000);
        let out = runner.normalize_tool_result(
            &spec,
            "call_1",
            "my_tool",
            Value::String(long_content.clone()),
        );
        assert_eq!(out, Value::String(long_content));
    }

    #[test]
    fn test_normalize_persists_large_result_to_workspace() {
        // With a workspace and a result over the limit, maybe_persist_tool_result
        // writes the content to disk and returns a reference string instead.
        let runner = make_runner();
        let workspace = tempfile::tempdir().unwrap();
        let limit = 50;
        let spec = AgentRunSpec {
            max_tool_result_chars: limit,
            workspace: Some(workspace.path().to_path_buf()),
            session_key: Some("test-session".into()),
            ..Default::default()
        };
        let large_content = "x".repeat(limit + 200);
        let out = runner.normalize_tool_result(
            &spec,
            "call_persist",
            "read_file",
            Value::String(large_content),
        );
        // The persisted reference is a short string pointing to the file on disk,
        // not the original large payload.
        match out {
            Value::String(s) => assert!(s.len() <= limit + "\n... (truncated)".len()),
            other => panic!("expected reference String, got {other:?}"),
        }
    }

    // ── apply_tool_result_budget ──────────────────────────────────────────────

    #[test]
    fn test_apply_budget_no_tool_messages_unchanged() {
        // No tool messages — returned unchanged, no allocation.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 10,
            ..Default::default()
        };
        let messages = vec![
            serde_json::json!({"role": "user", "content": "hello"}),
            serde_json::json!({"role": "assistant", "content": "hi"}),
        ];
        let result = runner.apply_tool_result_budget(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_apply_budget_short_content_unchanged() {
        // Tool message content within the limit is not modified.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let messages = vec![
            serde_json::json!({"role": "tool", "tool_call_id": "c1", "name": "exec", "content": "ok"}),
        ];
        let result = runner.apply_tool_result_budget(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_apply_budget_truncates_long_content() {
        // Tool message content exceeding the limit is truncated.
        let runner = make_runner();
        let limit = 20;
        let spec = AgentRunSpec {
            max_tool_result_chars: limit,
            ..Default::default()
        };
        let long = "x".repeat(limit + 100);
        let messages = vec![
            serde_json::json!({"role": "tool", "tool_call_id": "c1", "name": "exec", "content": long}),
        ];
        let result = runner.apply_tool_result_budget(&spec, &messages);
        let out = result[0]["content"].as_str().unwrap();
        assert!(out.len() <= limit + "\n... (truncated)".len());
    }

    #[test]
    fn test_apply_budget_null_content_replaced() {
        // A null content field is replaced with a non-empty placeholder.
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let messages = vec![
            serde_json::json!({"role": "tool", "tool_call_id": "c1", "name": "exec", "content": null}),
        ];
        let result = runner.apply_tool_result_budget(&spec, &messages);
        let out = result[0]["content"].as_str().unwrap();
        assert!(!out.is_empty());
    }

    #[test]
    fn test_apply_budget_missing_tool_call_id_uses_fallback() {
        // When tool_call_id is absent the method falls back to "tool_{idx}".
        let runner = make_runner();
        let spec = AgentRunSpec {
            max_tool_result_chars: 1000,
            ..Default::default()
        };
        let messages = vec![serde_json::json!({"role": "tool", "name": "exec", "content": "done"})];
        // No panic — fallback id is generated internally.
        let result = runner.apply_tool_result_budget(&spec, &messages);
        assert_eq!(result[0]["content"].as_str().unwrap(), "done");
    }

    #[test]
    fn test_apply_budget_only_modifies_tool_messages() {
        // Non-tool messages adjacent to a truncated tool message are untouched.
        let runner = make_runner();
        let limit = 10;
        let spec = AgentRunSpec {
            max_tool_result_chars: limit,
            ..Default::default()
        };
        let long = "y".repeat(limit + 50);
        let messages = vec![
            serde_json::json!({"role": "user", "content": "go"}),
            serde_json::json!({"role": "tool", "tool_call_id": "c1", "name": "exec", "content": long}),
            serde_json::json!({"role": "assistant", "content": "done"}),
        ];
        let result = runner.apply_tool_result_budget(&spec, &messages);
        assert_eq!(result[0], messages[0]);
        assert_eq!(result[2], messages[2]);
        let tool_out = result[1]["content"].as_str().unwrap();
        assert!(tool_out.len() <= limit + "\n... (truncated)".len());
    }

    #[test]
    fn test_snip_history_no_change_when_within_budget() {
        // Two tiny messages — well within any reasonable budget, returned unchanged.
        let messages = vec![
            serde_json::json!({"role": "user", "content": "go"}),
            serde_json::json!({"role": "assistant", "content": "done"}),
        ];
        let spec = AgentRunSpec {
            context_window_tokens: Some(8_000),
            context_block_limit: Some(4_000),
            ..Default::default()
        };
        let runner = make_runner();
        let result = runner.snip_history(&spec, messages.clone());
        assert_eq!(result, messages);
    }

    #[test]
    fn test_snip_history_trims_old_messages() {
        // Build a history where old turns are very large and a recent turn is tiny.
        // The budget (200 tokens) fits only the recent user+assistant pair; the two
        // old pairs must be dropped.
        //
        // Token estimates (char / 4 + 4 per message):
        //   old message  : 2 000 chars → ~504 tokens each
        //   recent message:   20 chars →   ~9 tokens each
        //   recent pair total           ≈   18 tokens  ≪  200 budget  ✓
        //   adding any old message      ≈  522 tokens  ≫  200 budget  ✓  (triggers break)
        let old_content = "x".repeat(2_000);
        let recent_user = serde_json::json!({"role": "user",     "content": "what is 2+2?"});
        let recent_asst = serde_json::json!({"role": "assistant", "content": "the answer is 4"});

        let messages = vec![
            serde_json::json!({"role": "user",     "content": old_content.clone()}),
            serde_json::json!({"role": "assistant", "content": old_content.clone()}),
            serde_json::json!({"role": "user",     "content": old_content.clone()}),
            serde_json::json!({"role": "assistant", "content": old_content.clone()}),
            recent_user.clone(),
            recent_asst.clone(),
        ];

        let spec = AgentRunSpec {
            context_window_tokens: Some(8_000),
            context_block_limit: Some(200),
            ..Default::default()
        };
        let runner = make_runner();
        let result = runner.snip_history(&spec, messages);

        // Only the recent pair should survive.
        assert_eq!(result.len(), 2, "expected only the recent pair to be kept");
        assert_eq!(result[0], recent_user);
        assert_eq!(result[1], recent_asst);
    }

    #[test]
    fn test_snip_history_never_drops_current_user_turn() {
        // Regression test for the bug where a single turn's large tool results
        // (e.g. several web_search calls) consumed the entire snip budget on
        // their own, causing the *current* user question to be dropped while
        // its tool results were kept — leaving the model with results but no
        // idea what was asked. The current turn (from the last user message
        // onward) must always survive snipping, even if it alone exceeds the
        // configured budget.
        let user_msg = serde_json::json!({
            "role": "user",
            "content": "What are the best newsletter software offerings for a small business?"
        });
        let assistant_msg = serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "web_search", "arguments": "{}"}},
                {"id": "call_2", "type": "function", "function": {"name": "web_search", "arguments": "{}"}},
                {"id": "call_3", "type": "function", "function": {"name": "web_search", "arguments": "{}"}},
            ]
        });
        let large_result = "x".repeat(2_000);
        let tool_1 = serde_json::json!({"role": "tool", "tool_call_id": "call_1", "name": "web_search", "content": large_result.clone()});
        let tool_2 = serde_json::json!({"role": "tool", "tool_call_id": "call_2", "name": "web_search", "content": large_result.clone()});
        let tool_3 = serde_json::json!({"role": "tool", "tool_call_id": "call_3", "name": "web_search", "content": large_result.clone()});

        let messages = vec![
            user_msg.clone(),
            assistant_msg.clone(),
            tool_1.clone(),
            tool_2.clone(),
            tool_3.clone(),
        ];

        // A tiny budget that the three large tool results alone vastly exceed.
        let spec = AgentRunSpec {
            context_window_tokens: Some(8_000),
            context_block_limit: Some(100),
            ..Default::default()
        };
        let runner = make_runner();
        let result = runner.snip_history(&spec, messages.clone());

        // The user question must survive, and the whole sequence must remain
        // legal (every tool result's call id is declared by a preceding
        // assistant message within the kept window).
        assert!(
            result
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("user")),
            "current user turn was dropped by snip_history: {result:?}"
        );
        assert_eq!(
            result, messages,
            "the whole single turn should be kept intact"
        );
    }

    #[test]
    fn test_snip_history_keeps_prior_user_facts_when_old_tools_overflow() {
        // Mirrors the Willesden Green session: a prior user fact plus a
        // tool-heavy weather lookup, then a short follow-up. Newest-first
        // greedy snip used to hit the huge tool result and drop the fact.
        let prior_user = serde_json::json!({
            "role": "user",
            "content": "I live in Willesden Green. How is the weather there?"
        });
        let lookup = serde_json::json!({
            "role": "assistant",
            "content": "I'll look up the weather.",
            "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "web_search", "arguments": "{}"}}
            ]
        });
        let huge_tool = serde_json::json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "web_search",
            "content": "x".repeat(2_000)
        });
        let prior_reply = serde_json::json!({
            "role": "assistant",
            "content": "Damp and mild, about 17C."
        });
        let follow_up = serde_json::json!({"role": "user", "content": "Where do I live?"});

        let messages = vec![
            prior_user.clone(),
            lookup,
            huge_tool,
            prior_reply.clone(),
            follow_up.clone(),
        ];

        // Fits current question + compacted prior turn, but not the tool dump.
        let spec = AgentRunSpec {
            context_window_tokens: Some(8_000),
            context_block_limit: Some(80),
            ..Default::default()
        };
        let runner = make_runner();
        let result = runner.snip_history(&spec, messages);

        let roles: Vec<&str> = result
            .iter()
            .filter_map(|m| m.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "user"],
            "expected compacted prior turn + follow-up, got {result:?}"
        );
        assert_eq!(result[0], prior_user);
        assert_eq!(result[1], prior_reply);
        assert_eq!(result[2], follow_up);
        assert!(
            !result
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("tool")),
            "huge prior tool result should have been dropped"
        );
    }

    // ── run_tool ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_tool_repeated_external_lookup_blocked() {
        // A repeated external lookup is blocked and returns an error.
        let spec = AgentRunSpec {
            fail_on_tool_error: true,
            ..Default::default()
        };
        let tool_call = crate::providers::base::ToolCallRequest {
            id: "1".to_string(),
            name: "dummy_tool".to_string(),
            arguments: HashMap::new(),
            extra_content: None,
            provider_specific_fields: None,
            function_provider_specific_fields: None,
        };
        let external_lookup_counts = HashMap::<String, usize>::new();
        let (result, event, fatal_error) = AgentRunner::run_tool(
            &spec,
            &tool_call,
            Arc::new(Mutex::new(external_lookup_counts)),
            unused_message_circuit_breaker(),
        )
        .await;
        assert_eq!(
            result,
            "Error: Tool 'dummy_tool' not found. Available: \n\n[Analyze the error above and try a different approach.]"
        );
        assert_eq!(event.get("name").unwrap(), &"dummy_tool".to_string());
        assert_eq!(event.get("status").unwrap(), &"error".to_string());
        assert_eq!(
            event.get("detail").unwrap(),
            &"Tool 'dummy_tool' not found. Available: ".to_string()
        );
        assert_eq!(
            fatal_error,
            Some("Error: Tool 'dummy_tool' not found. Available: ".to_string())
        );
    }

    #[tokio::test]
    async fn test_run_tool_malformed_arguments_json_returns_first_class_error() {
        let spec = AgentRunSpec {
            fail_on_tool_error: true,
            ..Default::default()
        };
        let mut arguments = HashMap::new();
        arguments.insert(
            "__args_json_parse_error".to_string(),
            Value::String("expected `,` at line 1 column 17".to_string()),
        );
        arguments.insert(
            "__args_json_raw".to_string(),
            Value::String("{\"path\":\"a.txt\" \"content\":\"x\"}".to_string()),
        );
        let tool_call = crate::providers::base::ToolCallRequest {
            id: "1".to_string(),
            name: "write_file".to_string(),
            arguments,
            extra_content: None,
            provider_specific_fields: None,
            function_provider_specific_fields: None,
        };
        let external_lookup_counts = HashMap::<String, usize>::new();
        let (result, event, fatal_error) = AgentRunner::run_tool(
            &spec,
            &tool_call,
            Arc::new(Mutex::new(external_lookup_counts)),
            unused_message_circuit_breaker(),
        )
        .await;
        assert!(result.contains("Error: malformed tool arguments JSON for 'write_file'"));
        assert!(result.contains("expected `,` at line 1 column 17"));
        assert_eq!(event.get("name").unwrap(), &"write_file".to_string());
        assert_eq!(event.get("status").unwrap(), &"error".to_string());
        assert!(
            fatal_error
                .unwrap_or_default()
                .contains("malformed tool arguments JSON for 'write_file'")
        );
    }

    #[tokio::test]
    async fn test_run_tool_message_circuit_breaker_skips_nth_send_and_is_always_fatal() {
        let captured: Arc<Mutex<Vec<OutboundMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&captured);
        let callback: crate::agent::tools::message::SendCallback = Arc::new(move |msg| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                sink.lock().unwrap().push(msg);
            })
        });
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(MessageTool::new(
            Some(callback),
            crate::channels::websocket::CHANNEL_NAME,
            "chat-1",
            None,
        )));
        let spec = AgentRunSpec {
            tools,
            fail_on_tool_error: false,
            ..Default::default()
        };
        let breaker = Arc::new(Mutex::new(MessageCircuitBreaker::new(
            DEFAULT_N_IDENTICAL_MESSAGES,
        )));
        let mut arguments = HashMap::new();
        arguments.insert(
            "content".to_string(),
            Value::String("placeholder".to_string()),
        );
        let tool_call = crate::providers::base::ToolCallRequest {
            id: "1".to_string(),
            name: "message".to_string(),
            arguments,
            extra_content: None,
            provider_specific_fields: None,
            function_provider_specific_fields: None,
        };

        for i in 0..DEFAULT_N_IDENTICAL_MESSAGES {
            let (result, event, fatal_error) = AgentRunner::run_tool(
                &spec,
                &tool_call,
                Arc::new(Mutex::new(HashMap::new())),
                Arc::clone(&breaker),
            )
            .await;
            if i + 1 < DEFAULT_N_IDENTICAL_MESSAGES {
                assert!(fatal_error.is_none(), "call {} should be allowed", i + 1);
                assert_eq!(event.get("status").unwrap(), "ok");
                assert!(result.contains("Message sent"));
            } else {
                assert!(is_tripped_error(fatal_error.as_deref().unwrap_or("")));
                assert_eq!(event.get("status").unwrap(), "error");
                assert!(is_tripped_error(&result));
            }
        }

        assert_eq!(
            captured.lock().unwrap().len(),
            DEFAULT_N_IDENTICAL_MESSAGES - 1,
            "the tripping call must not be sent"
        );
    }

    // ── run_tool: outcome characterization ────────────────────────────────────
    //
    // These pin the `(result, event, fatal)` triple of every `run_tool` exit
    // path so the stage-by-stage pipeline refactor cannot change behaviour.

    const ERROR_HINT: &str = "\n\n[Analyze the error above and try a different approach.]";

    /// Spec holding one [`ScriptedTool`] that replies with `reply`.
    fn scripted_spec(reply: &str, fail_on_tool_error: bool) -> AgentRunSpec {
        AgentRunSpec {
            tools: registry_with(vec![Box::new(ScriptedTool {
                reply: reply.to_string(),
            })]),
            fail_on_tool_error,
            ..Default::default()
        }
    }

    /// Run `name` with one string argument per `(key, value)` pair.
    async fn run_named_tool(
        spec: &AgentRunSpec,
        name: &str,
        arguments: &[(&str, &str)],
    ) -> (String, HashMap<String, String>, Option<String>) {
        let mut call = tc(name);
        for (key, value) in arguments {
            call.arguments
                .insert(key.to_string(), Value::String(value.to_string()));
        }
        AgentRunner::run_tool(
            spec,
            &call,
            Arc::new(Mutex::new(HashMap::new())),
            unused_message_circuit_breaker(),
        )
        .await
    }

    #[tokio::test]
    async fn run_tool_success_returns_result_unchanged_with_ok_event() {
        let spec = scripted_spec("hello", true);
        let (result, event, fatal) = run_named_tool(&spec, "scripted", &[("path", "a")]).await;
        assert_eq!(result, "hello");
        assert_eq!(event["name"], "scripted");
        assert_eq!(event["status"], "ok");
        assert_eq!(event["detail"], "hello");
        assert_eq!(fatal, None);
    }

    #[tokio::test]
    async fn run_tool_success_detail_marks_empty_and_ellipsizes_long_results() {
        let spec = scripted_spec("", false);
        let (_, event, _) = run_named_tool(&spec, "scripted", &[("path", "a")]).await;
        assert_eq!(event["detail"], "(empty)");

        let spec = scripted_spec(&format!("{}\n{}", "a".repeat(100), "b".repeat(100)), false);
        let (result, event, _) = run_named_tool(&spec, "scripted", &[("path", "a")]).await;
        assert!(result.contains('\n'), "the result itself is not flattened");
        assert_eq!(
            event["detail"],
            format!("{} {}...", "a".repeat(100), "b".repeat(19))
        );
    }

    #[tokio::test]
    async fn run_tool_soft_error_appends_hint_and_is_fatal_only_when_configured() {
        let spec = scripted_spec("Error: boom\nsecond line", false);
        let (result, event, fatal) = run_named_tool(&spec, "scripted", &[("path", "a")]).await;
        assert_eq!(result, format!("Error: boom\nsecond line{ERROR_HINT}"));
        assert_eq!(event["status"], "error");
        assert_eq!(event["detail"], "Error: boom second line");
        assert_eq!(fatal, None);

        let spec = scripted_spec("Error: boom\nsecond line", true);
        let (result, _, fatal) = run_named_tool(&spec, "scripted", &[("path", "a")]).await;
        assert_eq!(result, format!("Error: boom\nsecond line{ERROR_HINT}"));
        assert_eq!(fatal.as_deref(), Some("Error: boom\nsecond line"));
    }

    #[tokio::test]
    async fn run_tool_invalid_parameters_skip_execute_and_report_the_schema_error() {
        let spec = scripted_spec("must not run", true);
        let (result, event, fatal) = run_named_tool(&spec, "scripted", &[]).await;
        assert!(
            result.starts_with("Error: Invalid parameters for tool 'scripted': "),
            "got {result:?}"
        );
        assert!(result.ends_with(ERROR_HINT));
        assert_eq!(event["status"], "error");
        assert!(event["detail"].starts_with("Invalid parameters for tool 'scripted'"));
        assert!(fatal.unwrap().starts_with("Error: Invalid parameters"));
    }

    #[tokio::test]
    async fn run_tool_blocks_the_fourth_identical_external_lookup() {
        let spec = spec_with_tool(NamedTool {
            name: "web_search".into(),
        });
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let mut call = tc("web_search");
        call.arguments
            .insert("query".into(), Value::String("same".into()));
        let mut last = None;
        for _ in 0..4 {
            last = Some(
                AgentRunner::run_tool(
                    &spec,
                    &call,
                    Arc::clone(&counts),
                    unused_message_circuit_breaker(),
                )
                .await,
            );
        }
        let (result, event, fatal) = last.unwrap();
        assert!(result.starts_with("Error: repeated external lookup blocked."));
        assert!(result.ends_with(ERROR_HINT));
        assert_eq!(event["status"], "error");
        assert_eq!(event["detail"], "repeated external lookup blocked");
        assert_eq!(fatal, None);
    }

    // ── partition_tool_batches ────────────────────────────────────────────────

    /// Build a minimal `ToolCallRequest` with the given name and no arguments.
    fn tc(name: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: name.to_string(),
            name: name.to_string(),
            arguments: HashMap::new(),
            extra_content: None,
            provider_specific_fields: None,
            function_provider_specific_fields: None,
        }
    }

    /// Flatten batch references into names for easy assertions.
    fn batch_names<'a>(batches: &[Vec<&'a ToolCallRequest>]) -> Vec<Vec<&'a str>> {
        batches
            .iter()
            .map(|b| b.iter().map(|tc| tc.name.as_str()).collect())
            .collect()
    }

    /// A tool that explicitly opts in to concurrent execution.
    struct ConcurrentSafeTool(String);
    #[async_trait::async_trait]
    impl crate::agent::tools::base::Tool for ConcurrentSafeTool {
        fn name(&self) -> String {
            self.0.clone()
        }
        fn description(&self) -> String {
            "safe".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        async fn execute(&self, _: &serde_json::Value) -> String {
            "ok".into()
        }
        fn concurrency_safe(&self) -> bool {
            true
        }
    }

    /// A tool that relies on the default (non-concurrent-safe).
    struct SerialTool(String);
    #[async_trait::async_trait]
    impl crate::agent::tools::base::Tool for SerialTool {
        fn name(&self) -> String {
            self.0.clone()
        }
        fn description(&self) -> String {
            "serial".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        async fn execute(&self, _: &serde_json::Value) -> String {
            "ok".into()
        }
        // concurrency_safe() defaults to false
    }

    fn registry_with(tools: Vec<Box<dyn crate::agent::tools::base::Tool>>) -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        for t in tools {
            reg.register(t);
        }
        reg
    }

    fn spec_concurrent(tools: ToolRegistry) -> AgentRunSpec {
        AgentRunSpec {
            concurrent_tools: true,
            tools,
            ..Default::default()
        }
    }

    fn spec_sequential(tools: ToolRegistry) -> AgentRunSpec {
        AgentRunSpec {
            concurrent_tools: false,
            tools,
            ..Default::default()
        }
    }

    #[test]
    fn test_partition_empty_input() {
        // No tool calls → no batches.
        let spec = spec_concurrent(ToolRegistry::new());
        let result = AgentRunner::partition_tool_batches(&spec, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_partition_non_concurrent_mode_always_singletons() {
        // Even concurrency-safe tools must be serialised when the flag is off.
        let reg = registry_with(vec![
            Box::new(ConcurrentSafeTool("a".into())),
            Box::new(ConcurrentSafeTool("b".into())),
        ]);
        let calls = vec![tc("a"), tc("b")];
        let spec = spec_sequential(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["a"], vec!["b"]]
        );
    }

    #[test]
    fn test_partition_all_safe_merged_into_one_batch() {
        // All safe tools with concurrency enabled → single batch.
        let reg = registry_with(vec![
            Box::new(ConcurrentSafeTool("x".into())),
            Box::new(ConcurrentSafeTool("y".into())),
            Box::new(ConcurrentSafeTool("z".into())),
        ]);
        let calls = vec![tc("x"), tc("y"), tc("z")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["x", "y", "z"]]
        );
    }

    #[test]
    fn test_partition_all_serial_each_is_singleton() {
        // Non-safe tools are serialisation barriers — each gets its own batch.
        let reg = registry_with(vec![
            Box::new(SerialTool("p".into())),
            Box::new(SerialTool("q".into())),
        ]);
        let calls = vec![tc("p"), tc("q")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["p"], vec!["q"]]
        );
    }

    #[test]
    fn test_partition_safe_batch_flushed_by_serial_tool() {
        // safe, safe, serial → [safe, safe] then [serial].
        let reg = registry_with(vec![
            Box::new(ConcurrentSafeTool("a".into())),
            Box::new(ConcurrentSafeTool("b".into())),
            Box::new(SerialTool("c".into())),
        ]);
        let calls = vec![tc("a"), tc("b"), tc("c")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["a", "b"], vec!["c"]]
        );
    }

    #[test]
    fn test_partition_serial_tool_followed_by_safe_batch() {
        // serial, safe, safe → [serial] then [safe, safe].
        let reg = registry_with(vec![
            Box::new(SerialTool("a".into())),
            Box::new(ConcurrentSafeTool("b".into())),
            Box::new(ConcurrentSafeTool("c".into())),
        ]);
        let calls = vec![tc("a"), tc("b"), tc("c")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["a"], vec!["b", "c"]]
        );
    }

    #[test]
    fn test_partition_serial_tool_splits_safe_batches() {
        // safe, safe, serial, safe, safe → two safe batches separated by serial.
        let reg = registry_with(vec![
            Box::new(ConcurrentSafeTool("a".into())),
            Box::new(ConcurrentSafeTool("b".into())),
            Box::new(SerialTool("barrier".into())),
            Box::new(ConcurrentSafeTool("c".into())),
            Box::new(ConcurrentSafeTool("d".into())),
        ]);
        let calls = vec![tc("a"), tc("b"), tc("barrier"), tc("c"), tc("d")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["a", "b"], vec!["barrier"], vec!["c", "d"]]
        );
    }

    #[test]
    fn test_partition_unknown_tool_treated_as_non_safe() {
        // A tool not in the registry is treated as a serialisation barrier.
        let reg = registry_with(vec![Box::new(ConcurrentSafeTool("known".into()))]);
        let calls = vec![tc("known"), tc("ghost"), tc("known")];
        let spec = spec_concurrent(reg);
        assert_eq!(
            batch_names(&AgentRunner::partition_tool_batches(&spec, &calls)),
            vec![vec!["known"], vec!["ghost"], vec!["known"]]
        );
    }

    #[test]
    fn test_append_final_message_empty_messages() {
        let mut messages = Vec::new();
        AgentRunner::append_final_message(&mut messages, Some("Hello, world!"));
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages,
            vec![build_assistant_message(
                Some("Hello, world!"),
                Option::None,
                Option::None,
                Option::None
            )]
        );
    }

    #[test]
    fn test_assistant_message_unchanged() {
        let mut messages = vec![build_assistant_message(
            Some("Hello, world!"),
            Option::None,
            Option::None,
            Option::None,
        )];
        AgentRunner::append_final_message(&mut messages, Some("Hello, world!"));
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages,
            vec![build_assistant_message(
                Some("Hello, world!"),
                Option::None,
                Option::None,
                Option::None
            )]
        );
    }

    #[test]
    fn test_assistant_message_changed() {
        let mut messages = vec![build_assistant_message(
            Some("Hello, world!"),
            Option::None,
            Option::None,
            Option::None,
        )];
        AgentRunner::append_final_message(&mut messages, Some("Hello, universe!"));
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages,
            vec![build_assistant_message(
                Some("Hello, universe!"),
                Option::None,
                Option::None,
                Option::None
            )]
        );
    }

    #[tokio::test]
    async fn request_finalization_retry_empty_messages() {
        let runner = make_runner();
        let spec = AgentRunSpec {
            model: "gpt-4o".to_string(),
            max_tokens: Some(1000),
            temperature: Some(0.5),
            reasoning_effort: Some("medium".to_string()),
            ..Default::default()
        };
        let messages = Vec::new();
        let result = runner.request_finalization_retry(&spec, &messages).await;
        assert_eq!(result.content, Some("Hello, world!".to_string()));
    }

    #[test]
    fn format_provider_error_for_user_uses_vision_message() {
        let msg = AgentRunner::format_provider_error_for_user(
            Some("No endpoints found that support image input"),
            DEFAULT_ERROR_MESSAGE,
        );
        assert_eq!(msg, UNSUPPORTED_IMAGE_INPUT_MESSAGE);
        assert!(!msg.contains(DEFAULT_ERROR_MESSAGE));
    }

    #[test]
    fn format_provider_error_for_user_includes_generic_detail() {
        let msg = AgentRunner::format_provider_error_for_user(
            Some("model overloaded"),
            DEFAULT_ERROR_MESSAGE,
        );
        assert!(msg.contains("model overloaded"));
        assert!(msg.contains(DEFAULT_ERROR_MESSAGE));
    }

    #[tokio::test]
    async fn run_surfaces_unsupported_image_input_as_error() {
        let runner = AgentRunner::new(FixedResponseProvider::new_boxed(vision_error_response()));
        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({
                    "role": "user",
                    "content": "describe this image"
                })],
                model: "test".to_string(),
                max_iterations: 2,
                ..Default::default()
            })
            .await;
        assert_eq!(result.stop_reason, "error");
        assert_eq!(
            result.final_content.as_deref(),
            Some(UNSUPPORTED_IMAGE_INPUT_MESSAGE)
        );
        assert_eq!(
            result.error.as_deref(),
            Some(UNSUPPORTED_IMAGE_INPUT_MESSAGE)
        );
    }

    #[tokio::test]
    async fn run_streams_unsupported_image_input_error_to_hook() {
        let hook = RecordingHook::streaming();
        let runner = AgentRunner::new(FixedResponseProvider::new_boxed(vision_error_response()));
        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({
                    "role": "user",
                    "content": "describe this image"
                })],
                model: "test".to_string(),
                max_iterations: 2,
                hook: Some(Arc::clone(&hook) as Arc<dyn AgentHook>),
                ..Default::default()
            })
            .await;
        assert_eq!(result.stop_reason, "error");
        assert_eq!(hook.streamed(), UNSUPPORTED_IMAGE_INPUT_MESSAGE);
    }

    // ── reasoning replay ──────────────────────────────────────────────────────

    /// One user message, then `rounds` assistant/tool pairs whose reasoning is
    /// `thought-<round>` and padded to roughly `padding_chars` characters.
    fn long_reasoning_turn(rounds: usize, padding_chars: usize) -> Vec<Value> {
        let mut messages = vec![serde_json::json!({"role": "user", "content": "task"})];
        for round in 0..rounds {
            let reasoning = format!("thought-{round} {}", "r".repeat(padding_chars));
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "c", "type": "function",
                                "function": {"name": "exec", "arguments": "{}"}}],
                "reasoning_content": reasoning,
            }));
            messages.push(serde_json::json!({
                "role": "tool", "tool_call_id": "c", "name": "exec", "content": "ok"
            }));
        }
        messages
    }

    fn count_reasoning(messages: &[Value]) -> usize {
        messages
            .iter()
            .filter(|message| message.get("reasoning_content").is_some())
            .count()
    }

    #[test]
    fn test_prompt_token_budget_reserves_output_and_safety_buffer() {
        let spec = AgentRunSpec {
            context_window_tokens: Some(10_000),
            max_tokens: Some(2_000),
            ..Default::default()
        };
        assert_eq!(
            AgentRunner::prompt_token_budget(&spec),
            Some(10_000 - 2_000 - SNIP_SAFETY_BUFFER)
        );
    }

    #[test]
    fn test_prompt_token_budget_prefers_context_block_limit() {
        let spec = AgentRunSpec {
            context_window_tokens: Some(10_000),
            context_block_limit: Some(3_000),
            ..Default::default()
        };
        assert_eq!(AgentRunner::prompt_token_budget(&spec), Some(3_000));
    }

    #[test]
    fn test_prompt_token_budget_is_none_without_a_window_or_with_a_zero_budget() {
        assert_eq!(
            AgentRunner::prompt_token_budget(&AgentRunSpec::default()),
            None
        );
        let spec = AgentRunSpec {
            context_window_tokens: Some(100),
            max_tokens: Some(2_000),
            ..Default::default()
        };
        assert_eq!(AgentRunner::prompt_token_budget(&spec), None);
    }

    #[test]
    fn test_drop_stale_reasoning_keeps_a_short_turn_intact() {
        // 8 small thoughts stay far below half of the budget: nothing is dropped.
        let messages = long_reasoning_turn(8, 10);
        let spec = AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(100_000),
            ..Default::default()
        };
        let result = make_runner().drop_stale_reasoning(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_drop_stale_reasoning_trims_a_large_turn_but_keeps_the_latest() {
        // Each thought is ~4k characters (~1k tokens); 30 of them pass half of the
        // 4k-token budget, so everything but the latest 4 thoughts goes.
        let messages = long_reasoning_turn(30, 4_000);
        let spec = AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(6_000),
            max_tokens: Some(1_000),
            ..Default::default()
        };
        let result = make_runner().drop_stale_reasoning(&spec, &messages);
        assert_eq!(count_reasoning(&result), DEFAULT_REASONING_KEEP_RECENT);
        assert!(result.iter().any(|m| {
            m["reasoning_content"]
                .as_str()
                .is_some_and(|r| r.starts_with("thought-29"))
        }));
        assert_eq!(result.len(), messages.len());
    }

    #[test]
    fn test_drop_stale_reasoning_respects_the_configured_keep_recent() {
        let messages = long_reasoning_turn(30, 4_000);
        let spec = AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(6_000),
            max_tokens: Some(1_000),
            reasoning_replay_keep_recent: 1,
            ..Default::default()
        };
        let result = make_runner().drop_stale_reasoning(&spec, &messages);
        assert_eq!(count_reasoning(&result), 1);
    }

    #[test]
    fn test_drop_stale_reasoning_can_be_disabled_with_a_huge_keep_recent() {
        let messages = long_reasoning_turn(30, 4_000);
        let spec = AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(6_000),
            max_tokens: Some(1_000),
            reasoning_replay_keep_recent: usize::MAX,
            ..Default::default()
        };
        let result = make_runner().drop_stale_reasoning(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_drop_stale_reasoning_never_touches_models_that_need_replay() {
        let messages = long_reasoning_turn(30, 4_000);
        for model in ["deepseek-r1", "moonshotai/kimi-k2-thinking", "MiniMax-M2"] {
            let spec = AgentRunSpec {
                model: model.into(),
                context_window_tokens: Some(6_000),
                max_tokens: Some(1_000),
                ..Default::default()
            };
            let result = make_runner().drop_stale_reasoning(&spec, &messages);
            assert_eq!(result, messages, "{model}");
        }
    }

    #[test]
    fn test_drop_stale_reasoning_always_drops_earlier_turns() {
        // A small earlier turn is dropped even though the prompt is far from the budget.
        let mut messages = long_reasoning_turn(8, 10);
        messages.extend(long_reasoning_turn(2, 10));
        let spec = AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(100_000),
            ..Default::default()
        };
        let result = make_runner().drop_stale_reasoning(&spec, &messages);
        // The current turn's 2 thoughts and the 2 latest earlier ones (protected as
        // the latest 4 assistant messages overall) survive; the other 6 go.
        assert_eq!(count_reasoning(&result), DEFAULT_REASONING_KEEP_RECENT);
    }

    // ── current-turn compaction ───────────────────────────────────────────────

    /// One user message, then `rounds` `write_file` rounds each writing `content_chars`
    /// characters, every call followed by a small result.
    fn bulky_write_turn(rounds: usize, content_chars: usize) -> Vec<Value> {
        let mut messages = vec![serde_json::json!({"role": "user", "content": "task"})];
        for round in 0..rounds {
            let arguments = serde_json::json!({
                "path": format!("/app/f{round}.c"),
                "content": "x".repeat(content_chars),
            })
            .to_string();
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": "c", "type": "function",
                                "function": {"name": "write_file", "arguments": arguments}}],
            }));
            messages.push(serde_json::json!({
                "role": "tool", "tool_call_id": "c", "name": "write_file", "content": "ok"
            }));
        }
        messages
    }

    fn compaction_spec(mode: CurrentTurnCompaction) -> AgentRunSpec {
        AgentRunSpec {
            model: "qwen3.8-27b".into(),
            context_window_tokens: Some(6_000),
            max_tokens: Some(1_000),
            current_turn_compaction: mode,
            ..Default::default()
        }
    }

    #[test]
    fn test_shrink_old_tool_traffic_is_off_by_default() {
        let messages = bulky_write_turn(20, 4_000);
        let spec = compaction_spec(CurrentTurnCompaction::Off);
        let result = make_runner().shrink_old_tool_traffic_if_large(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_shrink_old_tool_traffic_waits_until_the_prompt_is_large() {
        // Two small writes are far below 60% of the budget even though the flag is on.
        let messages = bulky_write_turn(8, 20);
        let spec = compaction_spec(CurrentTurnCompaction::Clear);
        let result = make_runner().shrink_old_tool_traffic_if_large(&spec, &messages);
        assert_eq!(result, messages);
    }

    #[test]
    fn test_shrink_old_tool_traffic_stubs_old_writes_once_large() {
        let messages = bulky_write_turn(20, 4_000);
        let spec = compaction_spec(CurrentTurnCompaction::Clear);
        let result = make_runner().shrink_old_tool_traffic_if_large(&spec, &messages);
        assert_eq!(result.len(), messages.len());
        let first = result[1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(first.contains("[content omitted: 4.0k chars; applied to /app/f0.c]"));
        // The latest rounds stay whole.
        let last = result[result.len() - 2]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(last.contains(&"x".repeat(4_000)));
        assert!(estimate_prompt_tokens(&result, None) < estimate_prompt_tokens(&messages, None));
    }

    // ── tool authorization ────────────────────────────────────────────────────

    /// Names of the tools declared on each request, in request order.
    type RequestedToolNames = Arc<Mutex<Vec<Vec<String>>>>;

    struct ScriptedProvider {
        settings: GenerationSettings,
        responses: Mutex<Vec<LLMResponse>>,
        requested_tool_names: RequestedToolNames,
    }

    impl ScriptedProvider {
        fn new_boxed(responses: Vec<LLMResponse>) -> Arc<dyn LLMProviderDyn> {
            Self::new_recording(responses).0
        }

        /// Like [`Self::new_boxed`], plus the tool names each request declared.
        fn new_recording(
            responses: Vec<LLMResponse>,
        ) -> (Arc<dyn LLMProviderDyn>, RequestedToolNames) {
            let requested_tool_names = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(Self {
                settings: GenerationSettings::new(),
                responses: Mutex::new(responses),
                requested_tool_names: Arc::clone(&requested_tool_names),
            });
            (provider, requested_tool_names)
        }

        fn next(&self, tools: &Option<Vec<Value>>) -> LLMResponse {
            let names = tools
                .iter()
                .flatten()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
                .collect();
            self.requested_tool_names
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(names);
            let mut responses = self.responses.lock().unwrap_or_else(|e| e.into_inner());
            if responses.is_empty() {
                LLMResponse {
                    content: Some("done".into()),
                    finish_reason: "stop".into(),
                    tool_calls: Vec::new(),
                    usage: LLMUsage::new(),
                    reasoning_content: None,
                    thinking_blocks: None,
                }
            } else {
                responses.remove(0)
            }
        }
    }

    #[async_trait::async_trait]
    impl LLMProviderDyn for ScriptedProvider {
        fn api_key(&self) -> Option<String> {
            None
        }
        fn api_base(&self) -> Option<String> {
            None
        }
        fn extra_headers(&self) -> Option<std::collections::HashMap<String, String>> {
            None
        }
        fn generation_settings(&self) -> &GenerationSettings {
            &self.settings
        }
        fn generation_settings_mut(&mut self) -> &mut GenerationSettings {
            &mut self.settings
        }
        fn spec(&self) -> Option<&ProviderSpec> {
            None
        }
        fn get_default_model(&self) -> String {
            String::new()
        }
        async fn chat(
            &self,
            _: Vec<Value>,
            tools: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.next(&tools)
        }
        async fn safe_chat(
            &self,
            _: Vec<Value>,
            tools: Option<Vec<Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.next(&tools)
        }
        async fn chat_with_retry(
            &self,
            _: Vec<Value>,
            tools: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
        ) -> LLMResponse {
            self.next(&tools)
        }
        async fn chat_stream_with_retry_boxed(
            &self,
            _: Vec<Value>,
            tools: Option<Vec<Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<Value>,
            _: Option<BoxedStreamCallback>,
            _: Option<BoxedProgressCallback>,
        ) -> LLMResponse {
            self.next(&tools)
        }
    }

    struct CountingTool {
        name: String,
        hits: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl crate::agent::tools::base::Tool for CountingTool {
        fn name(&self) -> String {
            self.name.clone()
        }
        fn description(&self) -> String {
            "count".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(&self, _: &serde_json::Value) -> String {
            *self.hits.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            "ok".into()
        }
    }

    // ── deferred tools ────────────────────────────────────────────────────────

    /// A `CountingTool` that is only declared after `tool_search` loads it.
    struct DeferredCountingTool(CountingTool);

    #[async_trait::async_trait]
    impl crate::agent::tools::base::Tool for DeferredCountingTool {
        fn name(&self) -> String {
            self.0.name()
        }
        fn description(&self) -> String {
            "Count deferred things.".into()
        }
        fn parameters(&self) -> serde_json::Value {
            self.0.parameters()
        }
        fn exposure(&self) -> crate::agent::tools::base::ToolExposure {
            crate::agent::tools::base::ToolExposure::Deferred
        }
        async fn execute(&self, params: &serde_json::Value) -> String {
            self.0.execute(params).await
        }
    }

    #[tokio::test]
    async fn run_declares_a_tool_loaded_by_tool_search_from_the_next_request() {
        use crate::agent::tools::tool_search::ToolSearchTool;

        let hits = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(DeferredCountingTool(CountingTool {
            name: "mcp_srv_count".into(),
            hits: Arc::clone(&hits),
        })));
        let search_view = tools.clone();
        tools.register(Box::new(ToolSearchTool::new(search_view)));
        let mut search_call = tc("tool_search");
        search_call
            .arguments
            .insert("query".into(), serde_json::json!("count deferred"));
        let (provider, requested_tool_names) = ScriptedProvider::new_recording(vec![
            tool_call_llm_response(vec![search_call]),
            tool_call_llm_response(vec![tc("mcp_srv_count")]),
            text_llm_response("counted"),
        ]);

        let result = AgentRunner::new(provider)
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 4,
                ..Default::default()
            })
            .await;

        assert_eq!(result.final_content.as_deref(), Some("counted"));
        assert_eq!(*hits.lock().unwrap(), 1);
        let requested = requested_tool_names.lock().unwrap().clone();
        assert_eq!(requested[0], vec!["tool_search"]);
        assert_eq!(requested[1], vec!["tool_search", "mcp_srv_count"]);
    }

    /// Hook that denies the calls whose id is in `denied`, or every call when `None`.
    struct DenyingHook {
        denied: Option<Vec<String>>,
        reason: String,
    }

    #[async_trait::async_trait]
    impl AgentHook for DenyingHook {
        async fn authorize_call(
            &self,
            request: &crate::agent::hook::ToolCallAuthorization<'_>,
        ) -> crate::agent::hook::CallDecision {
            let denied = self
                .denied
                .as_ref()
                .is_none_or(|ids| ids.iter().any(|id| id == request.call_id));
            if denied {
                crate::agent::hook::CallDecision::deny(&self.reason)
            } else {
                crate::agent::hook::CallDecision::Allow
            }
        }
    }

    /// Hook that records the id of every call it is asked to authorize.
    #[derive(Default)]
    struct AskedHook {
        asked: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl AgentHook for AskedHook {
        async fn authorize_call(
            &self,
            request: &crate::agent::hook::ToolCallAuthorization<'_>,
        ) -> crate::agent::hook::CallDecision {
            self.asked.lock().unwrap().push(request.call_id.to_string());
            crate::agent::hook::CallDecision::Allow
        }
    }

    fn tool_call_llm_response(calls: Vec<ToolCallRequest>) -> LLMResponse {
        LLMResponse {
            content: Some("calling tools".into()),
            finish_reason: "tool_calls".into(),
            tool_calls: calls,
            usage: LLMUsage::new(),
            reasoning_content: None,
            thinking_blocks: None,
        }
    }

    fn text_llm_response(text: &str) -> LLMResponse {
        LLMResponse {
            content: Some(text.into()),
            finish_reason: "stop".into(),
            tool_calls: Vec::new(),
            usage: LLMUsage::new(),
            reasoning_content: None,
            thinking_blocks: None,
        }
    }

    #[tokio::test]
    async fn run_denies_all_tools_and_continues() {
        let hits = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(CountingTool {
            name: "echo".into(),
            hits: Arc::clone(&hits),
        }));
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![tc("echo")]),
            text_llm_response("recovered"),
        ]));
        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 3,
                hook: Some(Arc::new(DenyingHook {
                    denied: None,
                    reason: "not allowed".into(),
                })),
                ..Default::default()
            })
            .await;

        assert_eq!(*hits.lock().unwrap(), 0);
        assert!(result.tools_used.is_empty());
        assert_eq!(result.stop_reason, "completed");
        assert_eq!(result.final_content.as_deref(), Some("recovered"));
        let blocked = result
            .messages
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("synthetic tool result");
        assert_eq!(blocked["tool_call_id"], "echo");
        assert!(
            blocked["content"]
                .as_str()
                .unwrap_or("")
                .contains("blocked by hook: not allowed")
        );
        assert_eq!(
            result
                .tool_events
                .iter()
                .find(|e| e.get("status").map(String::as_str) == Some("blocked"))
                .and_then(|e| e.get("detail"))
                .map(String::as_str),
            Some("not allowed")
        );
    }

    #[tokio::test]
    async fn run_denies_selected_tool_calls() {
        let hits_a = Arc::new(Mutex::new(0usize));
        let hits_b = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(CountingTool {
            name: "tool_a".into(),
            hits: Arc::clone(&hits_a),
        }));
        tools.register(Box::new(CountingTool {
            name: "tool_b".into(),
            hits: Arc::clone(&hits_b),
        }));
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![tc("tool_a"), tc("tool_b")]),
            text_llm_response("done"),
        ]));
        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 3,
                hook: Some(Arc::new(DenyingHook {
                    denied: Some(vec!["tool_a".into()]),
                    reason: "a is blocked".into(),
                })),
                ..Default::default()
            })
            .await;

        assert_eq!(*hits_a.lock().unwrap(), 0);
        assert_eq!(*hits_b.lock().unwrap(), 1);
        assert_eq!(result.tools_used, vec!["tool_b".to_string()]);
        assert_eq!(result.stop_reason, "completed");
        let contents: Vec<String> = result
            .messages
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| {
                format!(
                    "{}:{}",
                    m["name"].as_str().unwrap_or(""),
                    m["content"].as_str().unwrap_or("")
                )
            })
            .collect();
        assert!(
            contents
                .iter()
                .any(|c| c.starts_with("tool_a:") && c.contains("blocked by hook: a is blocked")),
            "{contents:?}"
        );
        assert!(contents.iter().any(|c| c == "tool_b:ok"), "{contents:?}");
    }

    #[tokio::test]
    async fn run_only_asks_about_valid_calls_in_call_order() {
        let hits = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(CountingTool {
            name: "tool_a".into(),
            hits: Arc::clone(&hits),
        }));
        tools.register(Box::new(CountingTool {
            name: "tool_b".into(),
            hits: Arc::clone(&hits),
        }));
        let hook = AskedHook::default();
        let asked = Arc::clone(&hook.asked);
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![tc("tool_a"), tc("ghost"), tc("tool_b")]),
            text_llm_response("done"),
        ]));

        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 3,
                hook: Some(Arc::new(hook)),
                ..Default::default()
            })
            .await;

        assert_eq!(
            asked.lock().unwrap().as_slice(),
            ["tool_a", "tool_b"],
            "the unknown tool must be rejected before anybody is asked"
        );
        assert_eq!(*hits.lock().unwrap(), 2);
        assert_eq!(result.stop_reason, "completed");
    }

    // ── tool-intent journal (WAL) ─────────────────────────────────────────────

    use crate::session::journal::{JournalRecord, RunJournal, ToolCallStatus};
    use crate::session::journal_file::FileJournalStore;

    /// Tool that reports what the journal held at the moment `execute` ran.
    struct JournalProbeTool {
        journal: Arc<RunJournal>,
        seen_at_execute: Arc<Mutex<Vec<ToolCallStatus>>>,
        reply: &'static str,
        replay_safe: bool,
    }

    #[async_trait::async_trait]
    impl crate::agent::tools::base::Tool for JournalProbeTool {
        fn name(&self) -> String {
            "probe".into()
        }
        fn description(&self) -> String {
            "probe".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}})
        }
        fn replay_safe(&self) -> bool {
            self.replay_safe
        }
        async fn execute(&self, _: &serde_json::Value) -> String {
            *self.seen_at_execute.lock().unwrap() = tool_statuses(&self.journal);
            self.reply.into()
        }
    }

    fn tool_statuses(journal: &RunJournal) -> Vec<ToolCallStatus> {
        journal
            .scan()
            .entries
            .into_iter()
            .filter_map(|entry| match entry.record {
                JournalRecord::ToolIntent { status, .. } => Some(status),
                _ => None,
            })
            .collect()
    }

    struct JournalFixture {
        _dir: tempfile::TempDir,
        journal: Arc<RunJournal>,
        seen_at_execute: Arc<Mutex<Vec<ToolCallStatus>>>,
        spec: AgentRunSpec,
    }

    fn journal_fixture(reply: &'static str, replay_safe: bool) -> JournalFixture {
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::new(FileJournalStore::shared(dir.path().to_path_buf()), "k");
        let seen_at_execute = Arc::new(Mutex::new(Vec::new()));
        let tool = JournalProbeTool {
            journal: journal.clone(),
            seen_at_execute: seen_at_execute.clone(),
            reply,
            replay_safe,
        };
        let spec = AgentRunSpec {
            tools: registry_with(vec![Box::new(tool)]),
            journal: Some(TurnJournal::new(journal.clone(), "turn-1")),
            ..Default::default()
        };
        JournalFixture {
            _dir: dir,
            journal,
            seen_at_execute,
            spec,
        }
    }

    async fn run_probe(spec: &AgentRunSpec) -> String {
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let breaker = Arc::new(Mutex::new(MessageCircuitBreaker::new(
            DEFAULT_N_IDENTICAL_MESSAGES,
        )));
        let mut call = tc("probe");
        call.id = "call-1".into();
        call.arguments
            .insert("path".into(), Value::String("a.txt".into()));
        AgentRunner::run_tool(spec, &call, counts, breaker).await.0
    }

    #[tokio::test]
    async fn runner_journal_intent_precedes_execute_and_done_follows() {
        let fixture = journal_fixture("fine", true);
        run_probe(&fixture.spec).await;

        assert_eq!(
            *fixture.seen_at_execute.lock().unwrap(),
            [ToolCallStatus::Intent],
            "intent must be on disk before execute runs"
        );
        assert_eq!(
            tool_statuses(&fixture.journal),
            [ToolCallStatus::Intent, ToolCallStatus::Done]
        );
    }

    #[tokio::test]
    async fn runner_journal_records_args_replay_flag_and_result() {
        let fixture = journal_fixture("fine", true);
        run_probe(&fixture.spec).await;

        let entries = fixture.journal.scan().entries;
        let JournalRecord::ToolIntent {
            turn_id,
            call_id,
            tool_name,
            args,
            replay_safe,
            result,
            ..
        } = &entries[1].record
        else {
            panic!("expected a tool record");
        };
        assert_eq!(
            (turn_id.as_str(), call_id.as_str(), tool_name.as_str()),
            ("turn-1", "call-1", "probe")
        );
        assert_eq!(args["path"], "a.txt");
        assert!(replay_safe);
        assert_eq!(result.as_deref(), Some("fine"));
    }

    #[tokio::test]
    async fn runner_journal_error_result_is_journaled_as_error() {
        let fixture = journal_fixture("Error: boom", false);
        run_probe(&fixture.spec).await;
        assert_eq!(
            tool_statuses(&fixture.journal),
            [ToolCallStatus::Intent, ToolCallStatus::Error]
        );
    }

    #[tokio::test]
    async fn runner_journal_closes_a_panicking_call_as_error() {
        use crate::agent::tools::test_support::PanickingTool;
        let mut fixture = journal_fixture("fine", false);
        fixture.spec.tools = registry_with(vec![Box::new(PanickingTool {
            string_payload: false,
        })]);
        let (result, _, _) = run_named_tool(&fixture.spec, "panicky", &[]).await;
        assert!(result.starts_with("Error: tool 'panicky' crashed: boom"));
        assert_eq!(
            tool_statuses(&fixture.journal),
            [ToolCallStatus::Intent, ToolCallStatus::Error],
            "an isolated panic must leave a terminal record, not an orphan intent"
        );
    }

    #[tokio::test]
    async fn runner_journal_closes_a_timed_out_call_as_error() {
        use crate::agent::tools::test_support::SlowTool;
        let mut fixture = journal_fixture("fine", false);
        fixture.spec.tools = registry_with(vec![Box::new(SlowTool {
            delay: Duration::from_secs(30),
            exempt: false,
        })]);
        fixture.spec.tool_timeout = Some(Duration::from_millis(50));
        let (result, _, _) = run_named_tool(&fixture.spec, "slow", &[]).await;
        assert!(result.contains("timed out after 0.05s"), "got {result:?}");
        assert_eq!(
            tool_statuses(&fixture.journal),
            [ToolCallStatus::Intent, ToolCallStatus::Error]
        );
    }

    #[tokio::test]
    async fn runner_journal_follows_the_error_flag_not_the_text() {
        use crate::agent::tools::test_support::FlaggedTool;
        for (content, is_error, expected) in [
            ("(server said no)", true, ToolCallStatus::Error),
            ("Error: only output", false, ToolCallStatus::Done),
        ] {
            let mut fixture = journal_fixture("fine", false);
            fixture.spec.tools = registry_with(vec![Box::new(FlaggedTool {
                content: content.into(),
                is_error,
            })]);
            run_named_tool(&fixture.spec, "flagged", &[]).await;
            assert_eq!(
                tool_statuses(&fixture.journal),
                [ToolCallStatus::Intent, expected],
                "content {content:?}"
            );
        }
    }

    #[tokio::test]
    async fn runner_journal_and_transcript_hold_the_same_normalized_text() {
        for reply in ["", &"y".repeat(500)] {
            let mut fixture = journal_fixture("unused", true);
            fixture.spec.max_tool_result_chars = 60;
            fixture.spec.tools = registry_with(vec![Box::new(
                crate::agent::tools::test_support::ScriptedTool {
                    reply: reply.to_string(),
                },
            )]);

            let (content, _, _) = run_named_tool(&fixture.spec, "scripted", &[("path", "a")]).await;

            let entries = fixture.journal.scan().entries;
            let JournalRecord::ToolIntent { result, .. } = &entries[1].record else {
                panic!("expected a tool record");
            };
            assert_eq!(
                result.as_deref(),
                Some(content.as_str()),
                "reply of {} chars",
                reply.len()
            );
        }
    }

    /// Hook that replaces every result with `replacement` and adds `context` once per call.
    struct RewritingHook {
        replacement: Option<String>,
        context: Option<String>,
    }

    #[async_trait::async_trait]
    impl AgentHook for RewritingHook {
        async fn after_tool_call(
            &self,
            _: &crate::agent::hook::ToolCallResultView<'_>,
        ) -> crate::agent::hook::PostCallDecision {
            crate::agent::hook::PostCallDecision {
                replacement: self.replacement.clone(),
                block_reason: None,
                added_context: self.context.clone().into_iter().collect(),
            }
        }
    }

    #[tokio::test]
    async fn runner_journal_stores_the_text_a_hook_left_not_the_raw_result() {
        let mut fixture = journal_fixture("password=hunter2", true);
        fixture.spec.hook = Some(Arc::new(RewritingHook {
            replacement: Some("password=[redacted]".into()),
            context: None,
        }));

        let result = run_probe(&fixture.spec).await;

        assert_eq!(result, "password=[redacted]");
        let entries = fixture.journal.scan().entries;
        let JournalRecord::ToolIntent { result, .. } = &entries[1].record else {
            panic!("expected a tool record");
        };
        assert_eq!(result.as_deref(), Some("password=[redacted]"));
    }

    #[tokio::test]
    async fn run_delivers_hook_context_once_after_every_result_of_the_batch() {
        let hits = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        for name in ["tool_a", "tool_b"] {
            tools.register(Box::new(CountingTool {
                name: name.into(),
                hits: Arc::clone(&hits),
            }));
        }
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![tc("tool_a"), tc("tool_b")]),
            text_llm_response("done"),
        ]));

        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 3,
                hook: Some(Arc::new(RewritingHook {
                    replacement: None,
                    context: Some("remember X".into()),
                })),
                ..Default::default()
            })
            .await;

        let roles: Vec<&str> = result
            .messages
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            roles,
            ["user", "assistant", "tool", "tool", "user", "assistant"],
            "one hidden user message, after both results"
        );
        let context = &result.messages[4];
        assert_eq!(context["content"], "remember X\n\nremember X");
        assert_eq!(context[HIDDEN_HISTORY_KEY], serde_json::json!(true));
        assert_eq!(result.stop_reason, "completed");
    }

    #[tokio::test]
    async fn run_without_hook_context_adds_no_message() {
        let hits = Arc::new(Mutex::new(0usize));
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(CountingTool {
            name: "tool_a".into(),
            hits,
        }));
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![tc("tool_a")]),
            text_llm_response("done"),
        ]));

        let result = runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                tools,
                model: "test".into(),
                max_iterations: 3,
                ..Default::default()
            })
            .await;

        let roles: Vec<&str> = result
            .messages
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    }

    /// Fixture whose journal directory cannot be created, so every append fails.
    fn unwritable_journal_fixture(mode: crate::config::schema::JournalMode) -> JournalFixture {
        let mut fixture = journal_fixture("fine", false);
        let blocker = fixture._dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let broken = RunJournal::new(FileJournalStore::shared(blocker.join("sessions")), "k");
        fixture.spec.journal = Some(TurnJournal::new(broken, "turn-1").with_mode(mode));
        fixture
    }

    #[tokio::test]
    async fn runner_strict_mode_does_not_execute_a_call_whose_intent_cannot_be_journaled() {
        let fixture = unwritable_journal_fixture(crate::config::schema::JournalMode::Strict);
        let result = run_probe(&fixture.spec).await;

        assert!(result.starts_with("Error:"), "got: {result}");
        assert!(result.contains("strict"), "got: {result}");
        // The probe tool would have replied "fine" had it run.
        assert_ne!(result, "fine");
    }

    #[tokio::test]
    async fn runner_best_effort_mode_executes_a_call_whose_intent_cannot_be_journaled() {
        let fixture = unwritable_journal_fixture(crate::config::schema::JournalMode::BestEffort);
        assert_eq!(run_probe(&fixture.spec).await, "fine");
    }

    #[tokio::test]
    async fn runner_journal_is_untouched_without_a_journal() {
        let mut fixture = journal_fixture("fine", true);
        fixture.spec.journal = None;
        assert_eq!(run_probe(&fixture.spec).await, "fine");
        assert!(fixture.journal.scan().entries.is_empty());
    }

    #[tokio::test]
    async fn runner_journal_aborted_call_is_marked_cancelled() {
        struct Hang;
        #[async_trait::async_trait]
        impl crate::agent::tools::base::Tool for Hang {
            fn name(&self) -> String {
                "probe".into()
            }
            fn description(&self) -> String {
                "hangs".into()
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({"type":"object","properties":{}})
            }
            async fn execute(&self, _: &serde_json::Value) -> String {
                std::future::pending().await
            }
        }
        let mut fixture = journal_fixture("unused", false);
        fixture.spec.tools = registry_with(vec![Box::new(Hang)]);
        let spec = Arc::new(fixture.spec);

        let task_spec = spec.clone();
        let task = tokio::spawn(async move { run_probe(&task_spec).await });
        while tool_statuses(&fixture.journal).is_empty() {
            tokio::task::yield_now().await;
        }
        task.abort();
        let _ = task.await;

        assert_eq!(
            tool_statuses(&fixture.journal),
            [ToolCallStatus::Intent, ToolCallStatus::Cancelled]
        );
    }

    #[tokio::test]
    async fn runner_journal_hook_denied_call_is_journaled_blocked_and_never_executed() {
        let mut fixture = journal_fixture("fine", true);
        fixture.spec.hook = Some(Arc::new(DenyingHook {
            denied: None,
            reason: "nope".into(),
        }));

        let result = run_probe(&fixture.spec).await;

        assert_eq!(tool_statuses(&fixture.journal), [ToolCallStatus::Blocked]);
        assert!(fixture.seen_at_execute.lock().unwrap().is_empty());
        assert!(result.contains("nope"));
    }

    // ── step checkpoints ──────────────────────────────────────────────────────

    fn checkpoint_types(journal: &RunJournal) -> Vec<(StepKind, String, usize)> {
        journal
            .scan()
            .entries
            .into_iter()
            .filter_map(|entry| match entry.record {
                JournalRecord::StepCheckpoint { step, payload, .. } => Some((
                    step,
                    payload["type"].as_str().unwrap_or_default().to_string(),
                    payload["turn_messages"].as_array().map_or(0, Vec::len),
                )),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn runner_journal_writes_a_step_checkpoint_per_step_with_turn_local_messages() {
        let fixture = journal_fixture("fine", true);
        let mut spec = fixture.spec;
        let mut call = tc("probe");
        call.id = "call-1".into();
        spec.initial_messages = vec![
            serde_json::json!({"role": "system", "content": "sys"}),
            serde_json::json!({"role": "user", "content": "older question"}),
            serde_json::json!({"role": "assistant", "content": "older answer"}),
            serde_json::json!({"role": "user", "content": "go"}),
        ];
        spec.model = "test".into();
        spec.max_iterations = 4;
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            tool_call_llm_response(vec![call]),
            text_llm_response("done"),
        ]));

        runner.run(spec).await;

        // user | user,assistant | user,assistant,tool | user,assistant,tool,assistant
        assert_eq!(
            checkpoint_types(&fixture.journal),
            [
                (StepKind::PreModel, "pre_model".to_string(), 1),
                (StepKind::PreTool, "awaiting_tools".to_string(), 2),
                (StepKind::PreModel, "tools_completed".to_string(), 3),
                (StepKind::Final, "final_response".to_string(), 4),
            ]
        );
    }

    #[tokio::test]
    async fn runner_without_a_journal_still_feeds_the_metadata_callback() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![text_llm_response("done")]));
        runner
            .run(AgentRunSpec {
                initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
                model: "test".into(),
                max_iterations: 2,
                checkpoint_callback: Some(Arc::new(move |payload: Value| {
                    sink.lock()
                        .unwrap()
                        .push(payload["type"].as_str().unwrap_or_default().to_string());
                })),
                ..Default::default()
            })
            .await;
        assert_eq!(*seen.lock().unwrap(), ["pre_model", "final_response"]);
    }

    /// A response as the provider returns it after the repetition guard cut a stream.
    fn looping_llm_response() -> LLMResponse {
        LLMResponse {
            finish_reason: REPETITION_FINISH_REASON.into(),
            ..LLMResponse::default()
        }
    }

    fn user_prompt_spec(max_iterations: usize) -> AgentRunSpec {
        AgentRunSpec {
            initial_messages: vec![serde_json::json!({"role": "user", "content": "go"})],
            model: "test".into(),
            max_iterations,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_looping_reply_is_retried_with_a_corrective_prompt() {
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            looping_llm_response(),
            text_llm_response("back on track"),
        ]));

        let result = runner.run(user_prompt_spec(5)).await;

        assert_eq!(result.stop_reason, "completed");
        assert_eq!(result.final_content.as_deref(), Some("back on track"));
        let corrective_prompts = result
            .messages
            .iter()
            .filter(|message| message["content"] == REPETITION_RECOVERY_PROMPT)
            .count();
        assert_eq!(corrective_prompts, 1);
    }

    #[tokio::test]
    async fn repeated_looping_ends_the_turn_with_an_explicit_reason() {
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            looping_llm_response(),
            looping_llm_response(),
            looping_llm_response(),
            text_llm_response("never reached"),
        ]));

        let result = runner.run(user_prompt_spec(10)).await;

        assert_eq!(result.stop_reason, "repetition_detected");
        assert_eq!(
            result.final_content.as_deref(),
            Some(REPETITION_STOPPED_MESSAGE)
        );
        let corrective_prompts = result
            .messages
            .iter()
            .filter(|message| message["content"] == REPETITION_RECOVERY_PROMPT)
            .count();
        assert_eq!(corrective_prompts, MAX_REPETITION_RECOVERIES);
    }

    /// A reply that spent the whole output budget on reasoning: cut by the token limit,
    /// no visible text, no tool call.
    fn reasoning_budget_exhausted_llm_response() -> LLMResponse {
        LLMResponse {
            finish_reason: "length".into(),
            reasoning_content: Some("Let me look at `connect()` — no.\n\n".repeat(50)),
            ..LLMResponse::default()
        }
    }

    fn count_messages_with_content(result: &AgentRunResult, content: &str) -> usize {
        result
            .messages
            .iter()
            .filter(|message| message["content"] == content)
            .count()
    }

    #[tokio::test]
    async fn a_blank_length_reply_is_retried_with_a_corrective_prompt_not_verbatim() {
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            reasoning_budget_exhausted_llm_response(),
            text_llm_response("back on track"),
        ]));

        let result = runner.run(user_prompt_spec(5)).await;

        assert_eq!(result.stop_reason, "completed");
        assert_eq!(result.final_content.as_deref(), Some("back on track"));
        assert_eq!(
            count_messages_with_content(&result, REASONING_BUDGET_RECOVERY_PROMPT),
            1
        );
        // The runaway reasoning is discarded, not replayed to the model.
        let roles: Vec<&str> = result
            .messages
            .iter()
            .filter_map(|message| message["role"].as_str())
            .collect();
        assert_eq!(roles, ["user", "user", "assistant"]);
    }

    #[tokio::test]
    async fn repeated_blank_length_replies_end_the_turn_with_an_explicit_reason() {
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            reasoning_budget_exhausted_llm_response(),
            reasoning_budget_exhausted_llm_response(),
            reasoning_budget_exhausted_llm_response(),
            text_llm_response("never reached"),
        ]));

        let result = runner.run(user_prompt_spec(10)).await;

        assert_eq!(result.stop_reason, "repetition_detected");
        assert_eq!(
            result.final_content.as_deref(),
            Some(REASONING_BUDGET_STOPPED_MESSAGE)
        );
        assert_eq!(
            count_messages_with_content(&result, REASONING_BUDGET_RECOVERY_PROMPT),
            MAX_REPETITION_RECOVERIES
        );
    }

    #[tokio::test]
    async fn a_length_reply_with_visible_text_still_uses_length_recovery() {
        let truncated = LLMResponse {
            finish_reason: "length".into(),
            content: Some("The first half of the answer".into()),
            ..LLMResponse::default()
        };
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            truncated,
            text_llm_response("and the second half"),
        ]));

        let result = runner.run(user_prompt_spec(5)).await;

        assert_eq!(result.stop_reason, "completed");
        assert_eq!(
            count_messages_with_content(&result, REASONING_BUDGET_RECOVERY_PROMPT),
            0
        );
        assert!(
            result
                .messages
                .iter()
                .any(|message| message["content"] == "The first half of the answer"),
            "the partial answer is kept for the model to continue"
        );
    }

    #[tokio::test]
    async fn a_discarded_loop_leaves_no_partial_assistant_message() {
        let runner = AgentRunner::new(ScriptedProvider::new_boxed(vec![
            looping_llm_response(),
            text_llm_response("fine"),
        ]));

        let result = runner.run(user_prompt_spec(5)).await;

        let roles: Vec<&str> = result
            .messages
            .iter()
            .filter_map(|message| message["role"].as_str())
            .collect();
        assert_eq!(roles, ["user", "user", "assistant"]);
    }
}
