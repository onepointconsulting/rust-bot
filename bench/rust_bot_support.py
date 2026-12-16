"""Pure helpers for running rust-bot inside a Terminal-Bench (Harbor) task container.

Kept free of any Harbor import so it can be unit tested without Harbor installed.
``harbor_agent.RustBotAgent`` wires these helpers to Harbor's container API.
"""

from __future__ import annotations

import json
import shlex
from dataclasses import dataclass
from typing import Iterable

#: Placeholder rust-bot expands from the environment, keeping the key out of the file.
API_KEY_ENV_VAR = "RUST_BOT_API_KEY"

#: Defaults for the benchmark agent. The context window must stay below the vLLM
#: server's ``--max-model-len`` (see ``modal_vllm.ServerSettings``) so rust-bot has
#: headroom for its token estimate being slightly low; a test enforces this.
DEFAULT_CONTEXT_WINDOW_TOKENS = 98304
#: Per-reply output cap. Too small and long reasoning or file-writing tool calls are
#: cut off, which wastes iterations and can end a task early.
DEFAULT_MAX_TOKENS = 16384
# Qwen's thinking models are documented to loop at near-greedy temperatures; 0.6 is the
# value their model card recommends for thinking mode.
DEFAULT_TEMPERATURE = 0.6
DEFAULT_MAX_TOOL_ITERATIONS = 250


@dataclass(frozen=True)
class TokenUsage:
    """Token counts accumulated by rust-bot for one or more sessions."""

    input_tokens: int = 0
    output_tokens: int = 0
    reasoning_tokens: int = 0
    cache_tokens: int = 0

    def __add__(self, other: "TokenUsage") -> "TokenUsage":
        return TokenUsage(
            self.input_tokens + other.input_tokens,
            self.output_tokens + other.output_tokens,
            self.reasoning_tokens + other.reasoning_tokens,
            self.cache_tokens + other.cache_tokens,
        )


def build_rust_bot_config(
    *,
    api_base: str,
    served_model: str,
    workspace: str,
    context_window_tokens: int,
    max_tokens: int,
    exec_timeout_seconds: int,
    max_tool_iterations: int,
) -> dict:
    """Build an unattended rust-bot configuration for a benchmark trial.

    Shell and file tools are enabled with no approval prompts and no workspace
    restriction (tasks use absolute paths such as ``/app``). Everything interactive or
    irrelevant to a one-shot run (question tool, web tools, skills, heartbeat, session
    resume) is switched off. ``currentTurnCompaction`` is ``clear`` because one benchmark
    task is a single long turn that would otherwise overflow the context window, and
    ``repetitionGuard`` stops and retries replies that loop on the same text.
    ``context_window_tokens`` must match the vLLM server's
    ``--max-model-len``, otherwise requests are rejected.
    """
    return {
        "agents": {
            "workspace": workspace,
            "model": served_model,
            "provider": "custom",
            "mode": "standard",
            "maxTokens": max_tokens,
            "contextWindowTokens": context_window_tokens,
            "temperature": DEFAULT_TEMPERATURE,
            "maxToolIterations": max_tool_iterations,
            "maxToolResultChars": 16000,
            "currentTurnCompaction": "clear",
            "repetitionGuard": True,
            "reasoningEffort": None,
            "timezone": "UTC",
            "sessionTtlMinutes": 0,
            "dream": {"learnSkills": False},
        },
        "providers": {
            "custom": {
                "apiKey": "${" + API_KEY_ENV_VAR + "}",
                "apiBase": api_base,
                "providerBackEnd": "openai_compat",
            }
        },
        "gateway": {"host": "127.0.0.1", "heartbeat": {"enabled": False}},
        "tools": {
            "restrictToWorkspace": False,
            "confirmBeforeExecute": False,
            "executeTimeoutSeconds": 0,
            "exec": {"enable": True, "timeout": exec_timeout_seconds, "sandbox": ""},
            "web": {"enable": False},
            "question": {"enabled": False},
            "skills": {"enabled": False},
            "acp": {"enabled": False},
            "gmail": {"enable": False},
            "imap": {"enable": False, "accounts": {}},
            "ocr": {"enable": False},
            "docx": {"enable": False},
            "imageGeneration": {"enable": False},
            "mcpServers": {},
        },
        "durability": {"autoResume": False},
    }


def render_config_json(config: dict) -> str:
    """Serialise ``config`` as pretty-printed JSON for upload to the container."""
    return json.dumps(config, indent=2)


def build_task_instruction(instruction: str, task_dir: str) -> str:
    """Prefix the task text with the directory the benchmark's checks inspect.

    rust-bot keeps its own memory and session files in a separate workspace so they
    never pollute the task directory, so the model must be told where the task lives.
    """
    return (
        f"The task environment's working directory is {task_dir}. "
        f"Use absolute paths under it and run commands from there.\n\n{instruction}"
    )


def build_run_command(
    *,
    binary_path: str,
    config_path: str,
    workspace: str,
    session_id: str,
    instruction: str,
    log_path: str,
) -> str:
    """Build the shell command that runs one rust-bot turn and records its output.

    Output goes to ``log_path`` and the exit code is appended to it, and the command
    itself always succeeds, so a failing agent still reaches the benchmark's verifier.
    """
    quoted_log = shlex.quote(log_path)
    agent_command = " ".join(
        [
            shlex.quote(binary_path),
            "agent",
            "-c",
            shlex.quote(config_path),
            "-w",
            shlex.quote(workspace),
            "-s",
            shlex.quote(session_id),
            "--no-markdown",
            "--no-logs",
            "-m",
            shlex.quote(instruction),
        ]
    )
    return (
        f"mkdir -p {shlex.quote(workspace)} && "
        f"{{ {agent_command} > {quoted_log} 2>&1; "
        f'echo "rust-bot exit code: $?" >> {quoted_log}; }}'
    )


def parse_session_usage(session_jsonl: str) -> TokenUsage:
    """Read the accumulated token usage from the metadata line of a session file.

    rust-bot writes ``{"_type":"metadata", ..., "metadata":{"token_usage":{...}}}`` as
    the first line. Returns zeros when the line or the usage is missing or malformed.
    """
    for line in session_jsonl.splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(record, dict) or record.get("_type") != "metadata":
            continue
        usage = (record.get("metadata") or {}).get("token_usage") or {}
        return TokenUsage(
            input_tokens=int(usage.get("input_tokens") or 0),
            output_tokens=int(usage.get("output_tokens") or 0),
            reasoning_tokens=int(usage.get("reasoning_tokens") or 0),
            cache_tokens=int(usage.get("cache_read_input_tokens") or 0),
        )
    return TokenUsage()


def sum_session_usage(session_files_text: Iterable[str]) -> TokenUsage:
    """Add up the usage of several session files (a trial normally has one)."""
    total = TokenUsage()
    for text in session_files_text:
        total = total + parse_session_usage(text)
    return total
