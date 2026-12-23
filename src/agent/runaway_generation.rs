//! Recognises model replies that ran away without producing anything usable.
//!
//! Two shapes are handled the same way by the agent runner (discard the reply, add a
//! corrective prompt, give up after a few tries):
//!
//! - [`RunawayGeneration::Looping`]: the provider's repetition guard cut the stream because
//!   the model kept repeating the same text.
//! - [`RunawayGeneration::ReasoningBudgetExhausted`]: the reply hit the output-token cap
//!   (`finish_reason == "length"`) with no visible answer and no tool call, so all of the
//!   budget went on reasoning. Re-sending the identical request (as the blank-reply retry
//!   would) usually burns the whole budget again, especially at a low temperature.

use serde_json::Value;

use crate::providers::base::LLMResponse;
use crate::providers::generation_guard::REPETITION_FINISH_REASON;
use crate::utils::helpers::strip_think;
use crate::utils::runtime::{
    REASONING_BUDGET_STOPPED_MESSAGE, REPETITION_STOPPED_MESSAGE,
    build_reasoning_budget_recovery_message, build_repetition_recovery_message, is_blank_text,
};

/// `finish_reason` of a reply cut off by the output-token limit.
const LENGTH_FINISH_REASON: &str = "length";

/// Stop reason recorded when runaway replies could not be recovered.
pub const RUNAWAY_STOP_REASON: &str = "repetition_detected";

/// A reply that produced nothing usable and must not be retried verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunawayGeneration {
    /// The stream was interrupted because the model was looping.
    Looping,
    /// The output-token cap was reached with no answer and no tool call.
    ReasoningBudgetExhausted,
}

impl RunawayGeneration {
    /// Classify `response`, or `None` when it is an ordinary reply.
    pub fn classify(response: &LLMResponse) -> Option<Self> {
        if response.finish_reason == REPETITION_FINISH_REASON {
            return Some(Self::Looping);
        }
        let has_visible_answer = response
            .content
            .as_deref()
            .is_some_and(|content| !is_blank_text(Some(&strip_think(content))));
        let ran_out_with_nothing = response.finish_reason == LENGTH_FINISH_REASON
            && response.tool_calls.is_empty()
            && !has_visible_answer;
        ran_out_with_nothing.then_some(Self::ReasoningBudgetExhausted)
    }

    /// The hidden user message that steers the next attempt.
    pub fn recovery_message(self) -> Value {
        match self {
            Self::Looping => build_repetition_recovery_message(),
            Self::ReasoningBudgetExhausted => build_reasoning_budget_recovery_message(),
        }
    }

    /// The final message shown when recovery has been given up.
    pub fn stopped_message(self) -> &'static str {
        match self {
            Self::Looping => REPETITION_STOPPED_MESSAGE,
            Self::ReasoningBudgetExhausted => REASONING_BUDGET_STOPPED_MESSAGE,
        }
    }

    /// What happened, for logs.
    pub fn description(self) -> &'static str {
        match self {
            Self::Looping => "Looping generation interrupted",
            Self::ReasoningBudgetExhausted => {
                "Reply used the whole output budget on reasoning with no answer or tool call"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::base::ToolCallRequest;
    use crate::utils::runtime::{REASONING_BUDGET_RECOVERY_PROMPT, REPETITION_RECOVERY_PROMPT};

    fn response(finish_reason: &str, content: Option<&str>) -> LLMResponse {
        LLMResponse {
            finish_reason: finish_reason.into(),
            content: content.map(str::to_string),
            ..LLMResponse::default()
        }
    }

    #[test]
    fn a_guard_interrupted_stream_is_looping() {
        let classified = RunawayGeneration::classify(&response(REPETITION_FINISH_REASON, None));
        assert_eq!(classified, Some(RunawayGeneration::Looping));
    }

    #[test]
    fn a_blank_length_reply_exhausted_the_reasoning_budget() {
        for content in [None, Some(""), Some("  \n"), Some("<think>going round</think>")] {
            assert_eq!(
                RunawayGeneration::classify(&response("length", content)),
                Some(RunawayGeneration::ReasoningBudgetExhausted),
                "content {content:?}"
            );
        }
    }

    #[test]
    fn a_length_reply_with_visible_text_is_not_runaway() {
        // Ordinary truncation keeps the existing continue-where-you-left-off recovery.
        assert_eq!(
            RunawayGeneration::classify(&response("length", Some("Half an answer"))),
            None
        );
    }

    #[test]
    fn a_length_reply_with_a_tool_call_is_not_runaway() {
        let mut truncated_call = response("length", None);
        truncated_call.tool_calls = vec![ToolCallRequest {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: Default::default(),
            extra_content: None,
            provider_specific_fields: None,
            function_provider_specific_fields: None,
        }];
        assert_eq!(RunawayGeneration::classify(&truncated_call), None);
    }

    #[test]
    fn ordinary_replies_are_not_runaway() {
        assert_eq!(RunawayGeneration::classify(&response("stop", None)), None);
        assert_eq!(
            RunawayGeneration::classify(&response("stop", Some("done"))),
            None
        );
    }

    #[test]
    fn each_kind_has_its_own_recovery_prompt_and_stop_message() {
        let looping = RunawayGeneration::Looping;
        let budget = RunawayGeneration::ReasoningBudgetExhausted;
        assert_eq!(
            looping.recovery_message()["content"],
            REPETITION_RECOVERY_PROMPT
        );
        assert_eq!(
            budget.recovery_message()["content"],
            REASONING_BUDGET_RECOVERY_PROMPT
        );
        assert_eq!(looping.recovery_message()["role"], "user");
        assert_eq!(looping.stopped_message(), REPETITION_STOPPED_MESSAGE);
        assert_eq!(budget.stopped_message(), REASONING_BUDGET_STOPPED_MESSAGE);
    }
}
