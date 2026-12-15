"""Unit tests for the pure command-building logic in ``modal_vllm``.

Run with: ``uv run --with modal --with pytest pytest bench/test_modal_vllm.py``
"""

import modal_vllm
from modal_vllm import ServerSettings, build_vllm_command
from rust_bot_support import DEFAULT_CONTEXT_WINDOW_TOKENS, DEFAULT_MAX_TOKENS


def _flag_value(command: list[str], flag: str) -> str:
    """Return the argument that follows ``flag`` in ``command``."""
    return command[command.index(flag) + 1]


def test_defaults_serve_fp8_with_tool_calling_enabled():
    command = build_vllm_command(ServerSettings())
    assert command[:3] == ["vllm", "serve", "Qwen/Qwen3.8-27B"]
    assert _flag_value(command, "--quantization") == "fp8"
    assert "--enable-auto-tool-choice" in command
    assert _flag_value(command, "--served-model-name") == "qwen3.8-27b"
    assert _flag_value(command, "--port") == str(modal_vllm.VLLM_PORT)


def test_agent_context_window_leaves_headroom_below_the_server_limit():
    """rust-bot must never be told it may use the server's entire context length."""
    server_limit = ServerSettings().max_model_len
    assert DEFAULT_CONTEXT_WINDOW_TOKENS <= server_limit * 0.8
    assert DEFAULT_MAX_TOKENS < DEFAULT_CONTEXT_WINDOW_TOKENS // 2


def test_api_key_never_appears_on_the_command_line():
    command = build_vllm_command(ServerSettings())
    assert "--api-key" not in command


def test_empty_quantization_serves_unquantised_weights():
    command = build_vllm_command(ServerSettings(quantization=""))
    assert "--quantization" not in command


def test_empty_parsers_are_omitted():
    command = build_vllm_command(ServerSettings(tool_call_parser="", reasoning_parser=""))
    assert "--tool-call-parser" not in command
    assert "--reasoning-parser" not in command


def test_environment_overrides_are_read(monkeypatch):
    monkeypatch.setenv("MODAL_GPU", "H100")
    monkeypatch.setenv("VLLM_MAX_MODEL_LEN", "65536")
    monkeypatch.setenv("VLLM_QUANTIZATION", "")
    settings = ServerSettings()
    assert settings.gpu == "H100"
    assert settings.max_model_len == 65536
    assert settings.quantization == ""
