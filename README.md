# Rust Bot

A bot implementation initially based on [Nanobot](https://github.com/HKUDS/nanobot), written in Rust. It ships as a CLI binary (`rust-bot`) that can run the agent in one-shot mode or as an interactive console, plus an optional `gmail-auth` helper for Gmail OAuth setup.

## Table of contents

- [Features](#features)
- [Quick start](#quick-start)
- [Pre-requisites](#pre-requisites)
- [Testing](#testing)
- [Build](#build)
- [Command line](#command-line) (see [docs/COMMAND_LINE.md](docs/COMMAND_LINE.md))
- [Interactive console](#interactive-console) (including chat commands; see [docs/INTERACTIVE_CONSOLE.md](docs/INTERACTIVE_CONSOLE.md))
- [Gmail support](#gmail-support) (see [docs/GMAIL_SUPPORT.md](docs/GMAIL_SUPPORT.md))
- [IMAP tools](#imap-tools) (see [docs/IMAP_TOOLS.md](docs/IMAP_TOOLS.md))
- [Configuration](#configuration)
- [Deferred tools](#deferred-tools) (loading MCP tools on demand; see [docs/DEFERRED_TOOLS.md](docs/DEFERRED_TOOLS.md))
- [Durability](#durability) (crash recovery; see [docs/DURABILITY.md](docs/DURABILITY.md))
- [Bots](#bots) (several bots behind one address; see [docs/BOTS.md](docs/BOTS.md))
- [Project layout](#project-layout)

---

## Features

- **Small footprint.** One native binary written in Rust: no Node.js or Python runtime to install, and the
  browser UI is embedded in the executable. Install it with one command, or unpack an archive and run it.
- **Many model providers.** Anthropic, OpenAI, Azure OpenAI, OpenRouter, Gemini, Together AI and any
  OpenAI-compatible endpoint (local servers included), with named model presets you can switch per chat.
  Prompt caching is used where the provider supports it.
- **Several ways to talk to it.** A one-shot command and an interactive console, a WebSocket gateway with a
  browser chat UI (streaming replies, live tool activity, reasoning panels), email, WhatsApp and a REST API. See
  [Command line](#command-line), [Interactive console](#interactive-console) and
  [docs/WEBSOCKETS_CHAT.md](docs/WEBSOCKETS_CHAT.md).
- **Deferred tools.** MCP servers with many tools no longer bloat every request: mark a server as deferred and
  the model finds and loads only the tools it needs through a built-in `tool_search`. In one test, a server with
  more than 100 tools went from about 474,000 prompt tokens per request to about 14,000. See
  [Deferred tools](#deferred-tools).
- **MCP and tool control.** Connect any MCP server (stdio, SSE or streamable HTTP), pick which of its tools are
  enabled, enable ready-made presets from the web UI, add a server or edit a configured server's settings
  (command, arguments, environment, URL, headers, timeout, tools, exposure) under **Settings → MCP Servers**,
  and switch built-in
  tools on or off. Agent modes such as
  `minimal` and `no_mcp` change what a chat can use.
- **Built-in tools.** Files, shell, web search and fetch, Gmail, OCR, document conversion, image generation,
  scheduled reminders (cron), clarifying questions and sustained goals.
- **Delegation.** Background subagents for long tasks, and external coding agents (such as Claude Code or Codex)
  driven over the Agent Client Protocol.
- **Skills and memory.** Reusable skills loaded into the prompt, long-term memory, and history consolidation so
  long conversations stay within the context window.
- **Auto skills.** The agent learns reusable skills on its own: it can create and refine them during chats, and
  the Dream memory pass can propose skill changes too. With approval required, review them using
  `/skills-review`. See [Dream skill learning](docs/INTERACTIVE_CONSOLE.md#dream-skill-learning).
- **Crash recovery.** Interrupted turns are resumed, unsafe tool calls are never repeated and queued messages
  are not lost. See [Durability](#durability).
- **Supervisor mode.** `rust-bot bots serve` runs one gateway process per Bot and supervises them all behind
  one address, picking up created, enabled, disabled and deleted Bots within seconds. See [Bots](#bots).
- **Several Bots.** Run separate bots, each with its own config, workspace, sessions and memory, behind one
  address with one sign-in: a roster page to pick one and a switcher to move between them. See [Bots](#bots).
- **Access control.** Optional login for the web UI with admin and user roles (only admins change the
  configuration), JWT tokens, and workspace limits for file and shell access.
- **Easy to run.** A guided `onboard` setup with a per-user or per-project install, `check-config` validation, and
  Docker support ([docs/DOCKER.md](docs/DOCKER.md)).

---

## Quick start

### One-line install

Installs the latest release for your user, puts `rust-bot` on your `PATH` and starts `rust-bot onboard`. Config and workspace are created under `~/.rust-bot/`, and `rust-bot` finds them from any directory.

```bash
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/onepointconsulting/rust-bot/main/scripts/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/onepointconsulting/rust-bot/main/scripts/install.ps1 | iex
```

Set `RUST_BOT_VERSION` (for example `0.4.1`) to pin a version.

### Update and uninstall

**Update:** run the install command again. An existing install is updated in place (your config in `~/.rust-bot/` is not touched and onboarding is skipped); if the requested version is already installed nothing happens. Set `RUST_BOT_FORCE=1` to reinstall anyway. Stop a running `rust-bot` first on Windows, which locks the files of a running program.

**Uninstall:** the installer leaves an uninstall script in the install folder, so you can run it straight away: `sh ~/.local/share/rust-bot/uninstall.sh` (Linux / macOS) or `%LOCALAPPDATA%\rust-bot\uninstall.cmd` (Windows; the `.cmd` wrapper avoids PowerShell's script execution policy). The download one-liners below work too, for example on installs that predate this change. The script removes the program and its `PATH` entry, then asks whether to also delete your config, API keys and workspace in `~/.rust-bot/` (the default is to keep them). Set `RUST_BOT_PURGE=yes` or `no` to answer without being asked.

```bash
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/onepointconsulting/rust-bot/main/scripts/uninstall.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/onepointconsulting/rust-bot/main/scripts/uninstall.ps1 | iex
```

### Installation modes

`rust-bot onboard` supports three modes, chosen with `--mode`:

- **`--mode user`**: one bot per user account. Config and workspace live in `~/.rust-bot/` and work from any directory. The one-line installers use this mode.
- **`--mode local`**: one bot per project. Config and workspace live in `./.rust-bot/` in the current directory, so several instances can coexist on one machine. Manual installs from an archive default to this.
- **`--mode docker`**: the bot runs in a container (image [`gilf/rust-bot`](https://hub.docker.com/r/gilf/rust-bot)). Onboard writes `./rust-bot-docker/` (compose file, secrets, `data/`), then pulls and starts the container. The web UI and its login are always on. See [docs/DOCKER.md](docs/DOCKER.md).

Without `--mode`, onboard reuses an existing `./.rust-bot/`, then an existing `~/.rust-bot/`, and otherwise creates `./.rust-bot/`. See [INSTALL.md](packaging/INSTALL.md) for details.

### Manual install

Pre-built packages are on [GitHub Releases](https://github.com/onepointconsulting/rust-bot/releases). Linux example:

```bash
# Download the binary distribution with wget
VERSION=0.3.0
wget "https://github.com/onepointconsulting/rust-bot/releases/download/v${VERSION}/rust-bot-${VERSION}-linux-x86_64.tar.gz"

# Unpack
tar xzf "rust-bot-${VERSION}-linux-x86_64.tar.gz"
cd "rust-bot-${VERSION}-linux-x86_64"

# Run onboard and follow prompted instructions
./rust-bot onboard

# Run on the command line
./rust-bot agent -c ./.rust-bot/config.json -m "Hello!"
```

Omit `-m` to enter the [interactive console](docs/INTERACTIVE_CONSOLE.md). Windows, Linux ARM64, and macOS archives are `rust-bot-<version>-windows-x86_64.zip`, `rust-bot-<version>-linux-aarch64.tar.gz`, and `rust-bot-<version>-macos-aarch64.tar.gz`; after unpacking, run `.\rust-bot.exe onboard` or `./rust-bot onboard`. Onboard writes config and workspace under `./.rust-bot/` next to the binary. See `INSTALL.md` in the archive for the full first-run walkthrough.


## Pre-requisites

- Install [Rust](https://www.rust-lang.org/tools/install) (stable toolchain).
- A working terminal. On Windows use Windows Terminal, PowerShell 7, or `cmd`; on macOS / Linux any modern terminal emulator works.



## Testing

Some tests require a `.env` file with the parameters listed in `.env_local`.

```
cargo test
```

Integration tests:

```
cargo test --tests
```

Quick tests:

```
cargo test --lib
```



## Build

In order to build the whole project you can use the build script:

```
cargo build -r
```

This produces `target/release/rust-bot` (or `.\target\release\rust-bot.exe` on Windows).

A separate legacy helper binary for Gmail OAuth is built alongside the main CLI (prefer the built-in `rust-bot gmail-auth`):

```
cargo build -r --bin gmail-auth
```

This produces `target/release/gmail-auth` (or `.\target\release\gmail-auth.exe` on Windows).

To build both the CLI and the web-chat UI in one step (requires [Trunk](https://trunkrs.dev); see [Web chat UI](#web-chat-ui)):

Linux:
```bash
./scripts/build_all.sh
```

Windows:
```ps1
.\scripts\build_all.bat [--release]
```

---



## Command line

The full command-line reference (the `agent` subcommand and its flags, JWT keypair and token generation, exit codes, and examples) lives in [docs/COMMAND_LINE.md](docs/COMMAND_LINE.md).


---



## Interactive console

Rust Bot ships with a REPL-style interactive console (Emacs-style keybindings, history, image and text paste, multi-line prompts). Key bindings, history, paste behaviour, how to leave the console, and the chat commands (such as `/mcp-preset`) are documented in [docs/INTERACTIVE_CONSOLE.md](docs/INTERACTIVE_CONSOLE.md).

**PuTTY and other limited terminals:** if the progress icons show as boxes or garbled glyphs, switch to ASCII icons (`* -> ~ >`) with `channels.asciiIcons: true` in the config or `RUST_BOT_ASCII_ICONS=1`. A non-UTF-8 locale (for example `LANG=C`) selects them automatically, but PuTTY running with a UTF-8 locale cannot be detected, so it needs the flag.

---



## Gmail support

The agent can read and send email through Gmail. Install the downloaded OAuth client and sign in with `rust-bot gmail-auth --client-secret <file>` (or the config wizard), then enable `tools.gmail`. When credentials are missing the agent starts without the Gmail tools and shows a warning instead of exiting. Google Cloud setup, sign-in, and the tool parameters are documented in [docs/GMAIL_SUPPORT.md](docs/GMAIL_SUPPORT.md).

---



## IMAP tools

Read-only email tools for any IMAP provider, with several named accounts (for example `work` and `personal`) and no Google Cloud app: `imap_accounts`, `imap_email_list`, `imap_email_search`, `imap_email_read` and `imap_email_download`. Reading never marks a message as read. Define the accounts under `tools.imap.accounts` in the config file (use an app password, or `${VAR}` for the password) and set `tools.imap.enable`. Microsoft 365 is not supported yet because it needs OAuth. See [docs/IMAP_TOOLS.md](docs/IMAP_TOOLS.md).

---

## Configuration

The agent reads its configuration from a JSON file passed via `--config`. Sample configs live in `configs/`:

- `configs/openai-compat/` — OpenAI-compatible providers (e.g. local servers, OpenRouter, etc.)
- `configs/openai-compat/config_current_folder.json` — same provider, scoped to the current directory

Typical keys: provider, model, API key / base URL (read from env), and channel settings. See `src/config/schema.rs` for the full schema.

`RUST_BOT_CONFIG` names the config file when `--config` is omitted, `RUST_BOT_DATA_DIR` moves runtime state away from the config's directory, and `rust-bot check-config` validates a config (including unset `${VAR}` placeholders). To run in a container, see [docs/DOCKER.md](docs/DOCKER.md).

The first run will seed the workspace directory with `AGENTS.md`, `SOUL.md`, `TOOLS.md`, and `USER.md`, plus the standard folder layout. These come from the compiled-in template bundle by default; drop a `templates/` directory next to the binary (or set `RUST_BOT_TEMPLATES_DIR`) if you want to override them with your own copies.

---

## Deferred tools

MCP servers with many tools can make every model request very large. Set `"exposure": "deferred"` on such a
server (or switch **Load tools on demand** in the web UI's MCP server settings) and its tools are only sent to
the model after it finds them with the built-in `tool_search` tool. Give the server a one-line `description` so
the model knows what it offers. Configuration, ranking and how to see what is loaded are described in
[docs/DEFERRED_TOOLS.md](docs/DEFERRED_TOOLS.md).

---

## Durability

The agent survives a process kill mid-turn: interrupted turns are resumed
(gateway), tools that are not safe to repeat are never re-run, queued messages
are not lost and redelivered messages do not start a second turn. See
[docs/DURABILITY.md](docs/DURABILITY.md) for the guarantees, the recovery policy
and the `durability` config keys.

---

## Bots

Run several fully separate bots (each with its own config, workspace, sessions,
memory and logs) behind one address. `rust-bot bots serve` starts one gateway
process per Bot and serves them all on `http://127.0.0.1:18790`: sign in once,
pick a Bot from the roster, and switch between Bots from the chat's sidebar.

```bash
rust-bot bots create alpha --title "Research Buddy" --from ~/.rust-bot/config.json --users-from ~/.rust-bot/users.json
rust-bot bots create beta --title "Code Helper" --from ~/.rust-bot/config.json
rust-bot bots serve
```

Bots are created, enabled, disabled and deleted with `rust-bot bots …` or an
admin-only HTTP API, and a running supervisor picks up changes within a few
seconds. It serves this machine only for now. The folder layout, every command,
single sign-on, the API and Windows notes are in [docs/BOTS.md](docs/BOTS.md).

---

## Project layout

```
rust-bot/
├── src/
│   ├── bin/
│   │   └── gmail-auth.rs   # OAuth helper for Gmail token setup
│   ├── agent/        # Agent loop, runner, tools, skills, subagents, ACP client
│   ├── api/          # REST API server (login, SSO, media, user registry)
│   ├── bus/          # Internal event bus
│   ├── channels/     # Chat channels and gateway (WebSocket, WhatsApp, email)
│   ├── cli/          # CLI commands, stream rendering, interactive console
│   ├── command/      # Slash-style command router and builtins
│   ├── config/       # Config schema, loader, paths
│   ├── cron/         # Scheduled reminder service
│   ├── heartbeat/    # Periodic heartbeat task service
│   ├── integrations/ # External integrations (Herdr)
│   ├── providers/    # Model providers (Anthropic, OpenAI-compat, …)
│   ├── security/     # JWT, sandboxing, ingress and workspace access policy
│   ├── session/      # Session manager
│   ├── supervisor/   # `bots serve`: runs one gateway per Bot, roster, lifecycle API, proxy
│   ├── utils/        # Helpers (clipboard, restart, prompts, embedded UI/templates, …)
│   ├── pairing.rs          # DM sender pairing store
│   └── runtime_context.rs  # Persistent context appended to the user prompt
├── configs/          # Sample provider configs
├── templates/        # Workspace seed files (also embedded into the binary at build time)
├── tests/            # Unit and integration tests
├── chat-ui/          # Shared Leptos components (login form, composer, markdown, message bubbles) used by both chat UIs
├── websockets-chat/  # Leptos (Rust + WASM) chat UI for the WebSocket gateway, streaming replies — see websockets-chat/README.md
├── web-chat/         # Leptos (Rust + WASM) chat UI for the REST API (superseded by websockets-chat) — see web-chat/README.md
├── docs/             # Detailed documentation (command line, interactive console, Gmail support, Bots, …)
└── README.md
```



### Chat UIs

The Cargo workspace contains three browser-side crates (all Leptos + WASM, built with [Trunk](https://trunkrs.dev)):

| Crate             | Talks to                                      | Status                                         |
| ----------------- | --------------------------------------------- | ---------------------------------------------- |
| `websockets-chat` | WebSocket gateway (`rust-bot gateway`)        | Current UI: token streaming, tool chips, reasoning panels |
| `web-chat`        | REST API (`rust-bot api`)                     | Superseded by `websockets-chat`                |
| `chat-ui`         | — (library, no transport)                     | Shared components used by the two UIs above    |

See [docs/WEBSOCKETS_CHAT.md](docs/WEBSOCKETS_CHAT.md) for how `websockets-chat` is built, embedded into the `rust-bot` binary and run, and [websockets-chat/README.md](websockets-chat/README.md) for the app's own details. The rest of this section covers the older `web-chat` UI.

#### Web chat UI (`web-chat`)

`web-chat/` is a small Leptos + Tailwind chat UI (login + chat) that talks
to the REST API over HTTP only — it shares no code with the main
`rust-bot` crate (only the `chat-ui` components). Build it with [Trunk](https://trunkrs.dev) and serve the output
alongside the API. This chat interface has been superseded by the Websockets Chat UI.

Install the WASM target and [Trunk](https://trunkrs.dev) once:

```bash
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
```

Ensure `~/.cargo/bin` is on your `PATH` (it usually is if `cargo` works). Then build and run:

```bash
cd web-chat && trunk build --release && cd ..
cargo run -- api --config ./configs/simple1/config.json --web-root ./web-chat/dist
```

Or use `./scripts/build_all.sh` to build the release CLI and web-chat together.

Then open `http://127.0.0.1:8900/`. See `[web-chat/README.md](web-chat/README.md)`
for local development (`trunk serve`) instructions.

## License

[MIT](LICENSE) — anyone is free to use, modify, and distribute this code, with attribution.

rust-bot is based on [nanobot](https://github.com/HKUDS/nanobot) (also MIT, © Xubin Ren and the nanobot contributors), which is gratefully acknowledged.
