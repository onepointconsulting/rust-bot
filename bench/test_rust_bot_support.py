"""Unit tests for ``rust_bot_support``.

Run with: ``uv run --with pytest python -m pytest bench/test_rust_bot_support.py``
"""

import json
import shlex

from rust_bot_support import (
    TokenUsage,
    build_run_command,
    build_rust_bot_config,
    build_task_instruction,
    parse_session_usage,
    render_config_json,
    sum_session_usage,
)


def _config() -> dict:
    return build_rust_bot_config(
        api_base="https://example.modal.run/v1",
        served_model="qwen3.8-27b",
        workspace="/tmp/ws",
        context_window_tokens=65536,
        max_tokens=8192,
        exec_timeout_seconds=600,
        max_tool_iterations=150,
    )


def test_config_runs_unattended_with_shell_enabled():
    tools = _config()["tools"]
    assert tools["confirmBeforeExecute"] is False
    assert tools["restrictToWorkspace"] is False
    assert tools["exec"] == {"enable": True, "timeout": 600, "sandbox": ""}
    assert tools["question"]["enabled"] is False


def test_config_enables_current_turn_compaction():
    assert _config()["agents"]["currentTurnCompaction"] == "clear"


def test_config_enables_the_repetition_guard_and_a_non_greedy_temperature():
    agents = _config()["agents"]
    assert agents["repetitionGuard"] is True
    assert agents["temperature"] == 0.6


def test_config_points_at_the_endpoint_and_keeps_the_key_out_of_the_file():
    config = _config()
    custom = config["providers"]["custom"]
    assert custom["apiBase"] == "https://example.modal.run/v1"
    assert custom["apiKey"] == "${RUST_BOT_API_KEY}"
    assert config["agents"]["model"] == "qwen3.8-27b"
    assert config["agents"]["contextWindowTokens"] == 65536


def test_rendered_config_is_valid_json():
    assert json.loads(render_config_json(_config()))["agents"]["provider"] == "custom"


def test_task_instruction_mentions_the_task_directory():
    text = build_task_instruction("Fix the bug.", "/app")
    assert "/app" in text
    assert text.endswith("Fix the bug.")


def test_run_command_quotes_hostile_instructions():
    instruction = "say 'hi'; rm -rf / $(whoami)"
    command = build_run_command(
        binary_path="/installed-agent/rust-bot",
        config_path="/installed-agent/config.json",
        workspace="/tmp/ws",
        session_id="s1",
        instruction=instruction,
        log_path="/logs/agent/rust-bot.txt",
    )
    assert shlex.quote(instruction) in command
    assert "--no-markdown" in command and "--no-logs" in command
    assert command.rstrip().endswith("}")  # always exits 0 after logging the exit code


METADATA_LINE = json.dumps(
    {
        "_type": "metadata",
        "metadata": {
            "token_usage": {
                "input_tokens": 44450,
                "output_tokens": 2132,
                "reasoning_tokens": 1068,
            }
        },
    }
)


def test_parses_usage_from_the_metadata_line():
    session = METADATA_LINE + '\n{"role":"user","content":"hi"}\n'
    assert parse_session_usage(session) == TokenUsage(44450, 2132, 1068, 0)


def test_missing_or_malformed_usage_gives_zeros():
    assert parse_session_usage("") == TokenUsage()
    assert parse_session_usage("not json\n{}") == TokenUsage()
    assert parse_session_usage('{"_type":"metadata","metadata":{}}') == TokenUsage()


def test_usage_is_summed_across_session_files():
    total = sum_session_usage([METADATA_LINE, METADATA_LINE])
    assert total.input_tokens == 88900
    assert total.output_tokens == 4264
