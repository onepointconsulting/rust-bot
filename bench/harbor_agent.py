"""Harbor agent that runs rust-bot inside Terminal-Bench task containers.

Example (model served by ``bench/modal_vllm.py``)::

    harbor run -d terminal-bench/terminal-bench@4.1.0 -e modal \\
        -a harbor_agent:RustBotAgent \\
        --ak binary_path=C:/path/to/rust-bot-linux-x86_64 \\
        --ak api_base=https://<workspace>--rust-bot-vllm-serve.us-east.modal.run/v1 \\
        --ak served_model=qwen3.8-27b --ak context_window_tokens=98304 \\
        --ae RUST_BOT_API_KEY=<the VLLM_API_KEY value> \\
        -k 1 -n 4

Run it from the ``bench`` directory (or add it to ``PYTHONPATH``) so Harbor can import
``harbor_agent``. ``binary_path`` must be a Linux x86_64 build of ``rust-bot`` with a
low glibc requirement (the release workflow's glibc 2.17 build), because it runs in
arbitrary task images. Alternatively pass ``binary_url`` to download it in the container.

The Harbor API used here (``BaseInstalledAgent`` with ``install``/``run`` and
``populate_context_post_run``) matches Harbor's current docs but has changed between
versions; check ``harbor --version`` docs if an import or signature error appears.
"""

from __future__ import annotations

import shlex
import tempfile
from pathlib import Path

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from rust_bot_support import (
    DEFAULT_CONTEXT_WINDOW_TOKENS,
    DEFAULT_MAX_TOKENS,
    DEFAULT_MAX_TOOL_ITERATIONS,
    build_rust_bot_config,
    build_run_command,
    build_task_instruction,
    render_config_json,
    sum_session_usage,
)

INSTALL_DIR = "/installed-agent"
REMOTE_BINARY = f"{INSTALL_DIR}/rust-bot"
REMOTE_CONFIG = f"{INSTALL_DIR}/config.json"
RUST_BOT_WORKSPACE = "/tmp/rust-bot-workspace"
AGENT_LOG_DIR = "/logs/agent"
RUN_LOG_FILE = f"{AGENT_LOG_DIR}/rust-bot.txt"
SESSION_ID = "terminal-bench"


class RustBotAgent(BaseInstalledAgent):
    """Runs ``rust-bot agent -m <instruction>`` in the task container."""

    def __init__(
        self,
        *args,
        api_base: str,
        binary_path: str | None = None,
        binary_url: str | None = None,
        served_model: str = "qwen3.8-27b",
        task_dir: str = "/app",
        context_window_tokens: int = DEFAULT_CONTEXT_WINDOW_TOKENS,
        max_tokens: int = DEFAULT_MAX_TOKENS,
        exec_timeout_seconds: int = 600,
        max_tool_iterations: int = DEFAULT_MAX_TOOL_ITERATIONS,
        **kwargs,
    ) -> None:
        """Store the rust-bot settings; Harbor passes ``--ak`` values as keywords."""
        super().__init__(*args, **kwargs)
        if not binary_path and not binary_url:
            raise ValueError("Pass --ak binary_path=<local file> or --ak binary_url=<url>")
        self._api_base = api_base
        self._binary_path = binary_path
        self._binary_url = binary_url
        self._served_model = served_model
        self._task_dir = task_dir
        self._context_window_tokens = int(context_window_tokens)
        self._max_tokens = int(max_tokens)
        self._exec_timeout_seconds = int(exec_timeout_seconds)
        self._max_tool_iterations = int(max_tool_iterations)

    @staticmethod
    def name() -> str:
        return "rust-bot"

    async def install(self, environment: BaseEnvironment) -> None:
        """Put the rust-bot binary and its configuration into the container."""
        if self._binary_url:
            await self.exec_as_root(
                environment,
                command=f"curl -fsSL -o {REMOTE_BINARY} {shlex.quote(self._binary_url)}",
            )
        else:
            await environment.upload_file(Path(self._binary_path), REMOTE_BINARY)
        await self._upload_config(environment)
        await self.exec_as_root(
            environment,
            command=f"chmod 755 {REMOTE_BINARY} && chmod 644 {REMOTE_CONFIG}",
        )
        # Fails the setup early, with the loader's message, if a shared library is missing.
        await self.exec_as_agent(environment, command=f"{REMOTE_BINARY} --help > /dev/null")

    async def _upload_config(self, environment: BaseEnvironment) -> None:
        """Render the benchmark configuration and upload it to the container."""
        config = build_rust_bot_config(
            api_base=self._api_base,
            served_model=self._served_model,
            workspace=RUST_BOT_WORKSPACE,
            context_window_tokens=self._context_window_tokens,
            max_tokens=self._max_tokens,
            exec_timeout_seconds=self._exec_timeout_seconds,
            max_tool_iterations=self._max_tool_iterations,
        )
        with tempfile.TemporaryDirectory() as temporary_directory:
            local_config = Path(temporary_directory) / "config.json"
            local_config.write_text(render_config_json(config), encoding="utf-8")
            await environment.upload_file(local_config, REMOTE_CONFIG)

    @with_prompt_template
    async def run(
        self, instruction: str, environment: BaseEnvironment, context: AgentContext
    ) -> None:
        """Run one rust-bot turn for the task, then copy its session files for usage."""
        command = build_run_command(
            binary_path=REMOTE_BINARY,
            config_path=REMOTE_CONFIG,
            workspace=RUST_BOT_WORKSPACE,
            session_id=SESSION_ID,
            instruction=build_task_instruction(instruction, self._task_dir),
            log_path=RUN_LOG_FILE,
        )
        try:
            await self.exec_as_agent(
                environment, command=command, env=self.extra_env, cwd=self._task_dir
            )
        finally:
            # Also runs after a timeout so usage survives for cost accounting.
            await self.exec_as_agent(
                environment,
                command=(
                    f"cp -r {RUST_BOT_WORKSPACE}/sessions {AGENT_LOG_DIR}/sessions "
                    "2>/dev/null || true"
                ),
            )

    def populate_context_post_run(self, context: AgentContext) -> None:
        """Report the trial's token usage, read from the synced session files."""
        session_texts = [
            path.read_text(encoding="utf-8", errors="replace")
            for path in sorted((self.logs_dir / "sessions").glob("*.jsonl"))
        ]
        usage = sum_session_usage(session_texts)
        context.n_input_tokens = usage.input_tokens
        context.n_output_tokens = usage.output_tokens
        context.n_cache_tokens = usage.cache_tokens
        # cost_usd stays unset: the model is self-hosted, so cost is GPU time on Modal.
