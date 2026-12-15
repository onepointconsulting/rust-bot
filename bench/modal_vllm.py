"""Serve Qwen3.8-27B with vLLM on Modal as an OpenAI-compatible endpoint.

Used to run Terminal-Bench against rust-bot without a local GPU. rust-bot talks to
the endpoint through its ``providers.custom`` entry (``providerBackEnd: openai_compat``).

One-off setup::

    uv tool install modal
    modal setup                                   # browser login
    modal secret create rust-bot-vllm VLLM_API_KEY=<a long random string>
    modal deploy bench/modal_vllm.py              # prints the endpoint URL

Then point rust-bot at ``<printed url>/v1`` with the same key as ``apiKey``.

Cost controls built in: the container scales to zero after ``IDLE_MINUTES`` without
requests and ``max_containers=1`` caps the bill at a single GPU. Stop everything with
``modal app stop rust-bot-vllm``.

Settings are read from environment variables at deploy time (see ``ServerSettings``),
for example ``MODAL_GPU=H100 VLLM_QUANTIZATION= modal deploy bench/modal_vllm.py``.
"""

from __future__ import annotations

import os
import subprocess
from dataclasses import dataclass, field

import modal

APP_NAME = "rust-bot-vllm"
SECRET_NAME = "rust-bot-vllm"
VLLM_PORT = 8000
MINUTES = 60


def _env(name: str, default: str) -> str:
    """Return environment variable ``name``, or ``default`` when it is unset.

    An empty value is kept as empty, so ``VLLM_QUANTIZATION=`` can disable a default.
    """
    return os.environ.get(name, default)


@dataclass(frozen=True)
class ServerSettings:
    """Everything that shapes the vLLM server, taken from the environment.

    Defaults target one H100 (80 GB) with the 27B weights quantised to FP8 (~27 GB),
    which leaves a large KV cache for many concurrent agent runs. For a cheaper,
    slower setup use ``MODAL_GPU=L40S VLLM_MAX_NUM_SEQS=8 VLLM_MAX_MODEL_LEN=32768``.
    Set ``VLLM_QUANTIZATION=`` (empty) to serve BF16 on an H100 instead.

    The tool-call and reasoning parsers are the settings most likely to need changing:
    check the Qwen3.8 model card for the parser names your vLLM version expects.
    """

    model: str = field(default_factory=lambda: _env("VLLM_MODEL", "Qwen/Qwen3.8-27B"))
    served_name: str = field(
        default_factory=lambda: _env("VLLM_SERVED_NAME", "qwen3.8-27b")
    )
    gpu: str = field(default_factory=lambda: _env("MODAL_GPU", "H100"))
    quantization: str = field(
        default_factory=lambda: _env("VLLM_QUANTIZATION", "fp8")
    )
    max_model_len: int = field(
        default_factory=lambda: int(_env("VLLM_MAX_MODEL_LEN", "131072"))
    )
    max_num_seqs: int = field(
        default_factory=lambda: int(_env("VLLM_MAX_NUM_SEQS", "32"))
    )
    gpu_memory_utilization: float = field(
        default_factory=lambda: float(_env("VLLM_GPU_MEMORY_UTILIZATION", "0.92"))
    )
    tool_call_parser: str = field(
        default_factory=lambda: _env("VLLM_TOOL_CALL_PARSER", "qwen3_coder")
    )
    reasoning_parser: str = field(
        default_factory=lambda: _env("VLLM_REASONING_PARSER", "qwen3")
    )
    idle_minutes: int = field(
        default_factory=lambda: int(_env("IDLE_MINUTES", "5"))
    )


def build_vllm_command(settings: ServerSettings) -> list[str]:
    """Build the ``vllm serve`` argument list for ``settings``.

    The API key is deliberately not on the command line: vLLM reads ``VLLM_API_KEY``
    from the environment, which the Modal secret provides, so it never shows up in the
    process list or logs. Optional flags (quantisation, parsers) are omitted when their
    setting is empty.
    """
    command = [
        "vllm",
        "serve",
        settings.model,
        "--served-model-name",
        settings.served_name,
        "--host",
        "0.0.0.0",
        "--port",
        str(VLLM_PORT),
        "--max-model-len",
        str(settings.max_model_len),
        "--max-num-seqs",
        str(settings.max_num_seqs),
        "--gpu-memory-utilization",
        str(settings.gpu_memory_utilization),
        "--enable-auto-tool-choice",
    ]
    if settings.tool_call_parser:
        command += ["--tool-call-parser", settings.tool_call_parser]
    if settings.reasoning_parser:
        command += ["--reasoning-parser", settings.reasoning_parser]
    if settings.quantization:
        command += ["--quantization", settings.quantization]
    return command


SETTINGS = ServerSettings()

vllm_image = (
    modal.Image.from_registry("nvidia/cuda:12.8.0-devel-ubuntu22.04", add_python="3.12")
    .entrypoint([])
    # Unpinned so a new model architecture is supported. Pin a version here once a
    # run works, to keep benchmark runs reproducible.
    .uv_pip_install("vllm", "huggingface_hub[hf_transfer]")
    .env({"HF_HUB_ENABLE_HF_TRANSFER": "1"})
)

# Persist downloaded weights and compiled kernels so only the first start is slow.
hf_cache_volume = modal.Volume.from_name("huggingface-cache", create_if_missing=True)
vllm_cache_volume = modal.Volume.from_name("vllm-cache", create_if_missing=True)

app = modal.App(APP_NAME)


@app.function(
    image=vllm_image,
    gpu=SETTINGS.gpu,
    secrets=[modal.Secret.from_name(SECRET_NAME)],
    volumes={
        "/root/.cache/huggingface": hf_cache_volume,
        "/root/.cache/vllm": vllm_cache_volume,
    },
    scaledown_window=SETTINGS.idle_minutes * MINUTES,
    timeout=60 * MINUTES,
    max_containers=1,
)
@modal.concurrent(max_inputs=SETTINGS.max_num_seqs * 2)
@modal.web_server(port=VLLM_PORT, startup_timeout=20 * MINUTES)
def serve() -> None:
    """Start the vLLM OpenAI-compatible server inside the GPU container."""
    subprocess.Popen(build_vllm_command(ServerSettings()))
