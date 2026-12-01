# rust-bot Bot Mode: supervisor + web Bot switcher

## Context

The user wants a Hermes-style "Bot Mode" in rust-bot (`C:\development\onepoint\rust-bot`): several named Bots, each fully isolated (own config, workspace, sessions, memory, cron), with one web UI to list them and switch between them. A spike on 2026-11-29 proved that two `rust-bot gateway` processes with separate instance dirs and ports run side by side with no collisions and separate chat sessions. rust-bot's config/data paths are process-global (`OnceLock` in `src/config/loader.rs:17-30`), so Bots must be separate processes.

Two parts, agreed with the user:
1. **Supervisor** (`rust-bot bots serve`): one address that many clients use at once. It starts and stops one gateway child per Bot, serves the roster, and proxies each request to the Bot named in its path. It also exposes an admin-only lifecycle API (create, enable, disable, delete), mirrored by CLI commands.
2. **Web client** (websockets-chat): a roster page and a Bot switcher. It talks only to the supervisor.

Exploration findings that shape the design:
- The client uses root-absolute URLs (`/ws` at `websockets-chat/src/app.rs:74`, `/v1/login` and `/v1/auth/config` at `chat-ui/src/api/mod.rs:81,104`, server-sent `/v1/media/...` handled at `websockets-chat/src/state.rs:723-777`). There is no base-path support, and the saved chat id and transcript are origin-scoped. That collision caused the spike's `session_not_found`.
- A JWT is accepted by any gateway with the same public key, `iss` and `aud` (`/ws`) (`src/security/jwt.rs:272`, `src/channels/websocket/runtime.rs:277-305`). One shared key pair plus a shared `users.json` gives single sign-on with no new auth code.
- The gateway stops only on OS signals (`src/cli/shutdown.rs:36`). Windows has no SIGTERM, and a child with no console can't be sent Ctrl-Break.
- The WebUI's "restart gateway" spawns a new process and exits on Windows (`src/utils/restart.rs:59-63`). Under a supervisor that would orphan a gateway on the Bot's port.
- The gateway treats loopback client addresses as local (`runtime.rs:321`). Behind a loopback proxy, every visitor looks local.

## Design decisions

- **Routing: path prefix plus a client base path.** The supervisor proxies `/bots/<name>/ws` and `/bots/<name>/v1/*` to the Bot's gateway, stripping the prefix, so each gateway still sees `/ws` and `/v1/*`. The client derives its base from `location.pathname` and prefixes its own URLs, including server-sent `/v1/media/` URLs. With no `/bots/<name>/` prefix the base is empty, so a plain single gateway behaves exactly as today.
- **Switching Bots is a page navigation** to `/bots/<other>/`. That gives a clean reset of all client state with no 30-signal reset logic. The WASM bundle is cached, so it's quick.
- **Single sign-on:** the supervisor root holds `credentials/` (key pair) and `users.json`. Every Bot's config points its JWT keys and `api.usersFile` there. Login goes through any Bot's existing `/v1/login`. The token key in sessionStorage stays unscoped, so one login works for all Bots. Chat id and transcript keys get a per-Bot suffix.
- **Lifecycle over stdin:** a new hidden `gateway --supervised` flag makes the gateway (a) shut down gracefully when stdin closes, which works on every OS and also stops children if the supervisor dies, and (b) exit with a "restart requested" code instead of respawning itself. The supervisor then restarts it.
- **Loopback only in v1:** `bots serve` binds `127.0.0.1` and refuses a non-loopback `--host`. This avoids the "everyone looks local" problem. Remote exposure needs forwarded-address handling later.
- **Fixed port per Bot**, stored in its manifest and checked free at creation. This avoids the bind-to-0 race.
- **The supervisor keeps no per-client state.** Every request names its Bot in the path. The supervisor holds only shared operational state: which Bots exist and their process states.
- **Lifecycle (create, enable, disable, delete) through an HTTP API and the CLI.** Both call one `supervisor::lifecycle` module.
  - **Disk is the source of truth.** Each operation edits `bot.json` or the Bot folder under a bots-root lock.
  - **A reconcile loop** in the running supervisor compares disk with running processes and starts or stops processes to match. It runs after every API call and every 5 s, so CLI changes take effect without a restart.
- **Security boundary:**
  - **Proxied Bot traffic** (`/bots/<name>/…`): the supervisor checks no tokens. It forwards them unchanged, and each Bot's gateway enforces its own security, as today.
  - **The supervisor's own routes:** it checks tokens only on these. The roster takes a chat token; the lifecycle methods take a supervisor-admin token.
- **One supervisor-admin role, enforced by JWT.**
  - **The token:** signed with the shared key, `aud: "/supervisor"`, `role: "admin"`. The different audience means a supervisor token is rejected by every gateway (they require `aud: "/ws"`), and a chat token can't call lifecycle methods.
  - **Getting one:** v1 mints it locally with `rust-bot bots admin-token --email <e> [--months N]`. Access to the machine is the trust root, and the command reuses `generate_jwt_token`. A password login endpoint for supervisor admins can follow later.
- **Delete is soft and guarded.** Only a disabled Bot can be deleted. Its folder moves to `<bots_root>/.trash/<name>-<timestamp>/`, so it can be recovered and Windows file locks can't leave half-deleted folders.
- **HTTP create takes no arbitrary paths.** The template is a name from `<bots_root>/templates/<template>.json`, or `default`, which builds a fresh config. Arbitrary `--from <path>` stays CLI-only. A `maxBots` limit (default 10) applies to both.

## Layout on disk

```
<bots_root>/                 default ~/.rust-bot/bots
  supervisor.json                         {port, maxBots}
  .bots.lock                              held while a lifecycle operation edits the root
  .trash/<name>-<timestamp>/              soft-deleted Bots
  templates/<template>.json               approved templates for HTTP create
  credentials/{private,public}_key.pem   shared JWT key pair
  users.json                              shared login registry
  <name>/bot.json                         {name, title, description, port, enabled}
  <name>/.rust-bot/config.json            the Bot's own gateway config
  <name>/.rust-bot/workspace/...          sessions, memory, cron (as today)
  <name>/.rust-bot/logs/rust-bot.log
```

## Implementation

### 1. Gateway: `--supervised` (small change)
- `src/cli/command_specifications.rs`: add a hidden `supervised: bool` to `GatewayArgs` (:62), with a parse test.
- `src/cli/shutdown.rs`: add `wait_for_shutdown_or_stdin_eof(supervised)`. It reuses `first_signal` and appends a `"supervisor stdin closed"` entry built from `agent::acp::stdin_pump::spawn_pump(std::io::stdin()).eof`. Use it at `commands.rs:1718`.
- `src/utils/restart.rs`: in `restart_with_notice`, when supervised, exit with a new `exit_codes::RESTART_REQUESTED` and do not spawn. Pass the flag in, or read a process-level setting at the call sites `runtime.rs:3487` and `command/builtin.rs:142`.

### 2. Supervisor module `src/supervisor/` (new; facade `mod.rs` documents each module)
- `registry.rs`: `BotManifest` (serde camelCase) and `BotStore`, modelled on `ChildAgentStore` (`src/agent/acp/store.rs`: `new`, `list` skipping damaged entries, `get`, name validation like `validate_agent_name` :229, `write_atomic`). Also `allocate_port(start, taken)` using `host_port_free` (`src/cli/docker_runtime.rs:130`).
- `create.rs`: `create_bot(root, name, title, description, template_config)` copies a template config, rebases paths with `Config::rebase_default_paths_with` (`src/config/schema.rs:2221`), and sets the websocket port and the shared JWT key paths and `usersFile`. It keeps only the `websocket` channel enabled, because a copied email or WhatsApp channel would double-reply. It disables MCP servers that hold credentials only if `--minimal` is given, writes with `config/loader.rs:75` `save_config`, and seeds the workspace with `sync_workspace_templates` (`src/utils/helpers.rs:828`). The shared key pair is created once with `generate_jwt_keypair` (`src/security/jwt.rs:164`). The first user is registered by reusing `register_first_web_ui_user` (`src/cli/wizard.rs:769`), or with `--users-from <users.json>` to copy an existing registry.
- `process.rs`: `BotProcess` builds a `ChildSpec` (`src/agent/acp/transport.rs:47`) for `current_exe() gateway --config <abs> --port <p> --supervised`, with `current_dir = <bots_root>/<name>` and absolute `RUST_LOG_FILE`. The environment comes from `child_environment` (`src/config/child_env.rs:104`). It spawns with `RunningChild::spawn` (`transport.rs:168`), whose `shutdown()` closes stdin, waits the grace period, then calls `kill_process_tree_sync`. The supervisor's grace period must exceed the Bot's `gateway.shutdownGraceSecs` (default 8 s) plus a margin of about 5 s; otherwise in-flight turns are killed before the gateway saves them for resume. (Step 1 note: stdin-close counts only for the gateway's first shutdown wait; the "second signal forces exit" wait still listens to OS signals only.) A drain task reads stdout and stderr into the supervisor log with a `[bot]` prefix. A watcher awaits exit:
  - `RESTART_REQUESTED`: restart immediately.
  - Crash: restart with backoff (1, 2, 4… capped at 30 s), then mark `failed` after 5 crashes in 5 minutes.

  Readiness means polling `GET /v1/auth/config` until it returns 200, with a 30 s timeout. State is `starting | running | restarting | failed | stopped`.
- `lifecycle.rs`: the single implementation behind both the CLI and HTTP. Each function takes the bots-root lock, a `.bots.lock` file held as `workspace_lock::acquire` does (`src/agent/acp/workspace_lock.rs:116`). Functions:
  - `create(root, CreateBotRequest)`: validates the name, the template and `maxBots`, then calls `create_bot`.
  - `set_enabled(root, name, bool)`: rewrites `bot.json`.
  - `delete(root, name)`: refuses an enabled Bot with `LifecycleError::StillEnabled`, otherwise moves the folder to `.trash/`.

  Errors are a typed enum: `NotFound`, `AlreadyExists`, `InvalidName`, `StillEnabled`, `LimitReached`, `UnknownTemplate`, `Io`. Each maps to one HTTP status: 404, 409, 400, 409, 409, 400, 500.
- `reconcile.rs`: `plan_reconcile(manifests, running) -> Vec<Action{Start|Stop}>` is a pure function with tests. A loop applies its actions after every API call and every 5 s. Stopping a deleted Bot happens before its folder is moved, because `delete` requires the Bot to be disabled first.
- `auth.rs`: two token extractors over `validate_jwt_token` (`src/security/jwt.rs:272`):
  - `ChatUser` accepts `aud "/ws"` and is used for the roster.
  - `SupervisorAdmin` requires `aud "/supervisor"` and `role "admin"`, and is used for lifecycle calls.

  Tokens come from `Authorization: Bearer`. A missing or invalid token gets 401; a valid token without admin rights gets 403.
- `proxy.rs`:
  - The HTTP proxy is a hyper-util `client-legacy` streaming forward (new dependency, upper-bounded).
  - The WebSocket proxy is an axum `WebSocketUpgrade` plus a `tokio-tungstenite` client (add as a direct dependency at the version already in `Cargo.lock`, 0.29), pumping frames both ways and closing both sides together.
  - `strip_bot_prefix(path) -> Option<(name, rest)>` is a pure function with tests. Query strings (`?token=`) are forwarded unchanged.
- `server.rs`: an axum router:
  - `GET /supervisor/v1/bots` returns the roster with each Bot's state (`ChatUser`).
  - `POST /supervisor/v1/bots` with `{name, title, description, template?, port?}` creates a Bot (`SupervisorAdmin`). The response is 201 with the manifest.
  - `POST /supervisor/v1/bots/{name}/enable` and `/disable` (`SupervisorAdmin`) return the new state after reconcile.
  - `DELETE /supervisor/v1/bots/{name}` (`SupervisorAdmin`) returns 409 if the Bot is still enabled.
  - All of these are documented in OpenAPI with `utoipa`, as the gateway's routes are (`GatewayApiDoc`, `src/api/login.rs:223`).
  - `/bots/{name}/ws` and `/bots/{name}/v1/{*rest}` go to the proxy.
  - The UI fallback uses `embedded_static::fallback_router::<BundledGatewayUi>()` as the gateway does (`commands.rs:1108-1123`), so `/`, `/bots/<name>/` and the root-absolute assets all load from the supervisor.

  Shutdown uses `wait_for_shutdown_signal`, then stops all `BotProcess`es in parallel.

### 3. CLI: `rust-bot bots …`
- `command_specifications.rs`: `Bots(BotsArgs)` with subcommands:
  - `create <name> [--title --description --from <config.json> | --template <t>] [--port]`
  - `enable <name>`, `disable <name>`
  - `delete <name>`, which requires the Bot to be disabled
  - `list`, which uses the `listing.rs` row pattern (`src/agent/acp/listing.rs:24-78`)
  - `admin-token --email <e> [--months N]`, which prints a supervisor-admin JWT
  - `serve [--root --port 18790]`

  The lifecycle commands call `supervisor::lifecycle` directly on disk, and a running supervisor picks the change up on its next reconcile.

  Add parse tests.
- `commands.rs:278`: a dispatch arm. Thin handlers live in `src/cli/bots.rs` and call `supervisor::*`.

### 4. Web client (websockets-chat + chat-ui)
- New `websockets-chat/src/bot_base.rs` (pure, host-tested): `bot_base_from_pathname(&str) -> Option<BotBase{name, prefix}>`, `prefixed(base, path)`, and `scoped_storage_key(key, base)`.
- Prefix URLs:
  - `build_ws_url` (`state.rs:806-838`).
  - Login and auth-config in `chat-ui/src/api/mod.rs:81,104`: add a `base: &str` parameter.
  - Media URLs in `state.rs:723-777`: prefix `/v1/media/` before adding the token. `chat-ui/src/attachments.rs:31-43` receives already-prefixed URLs.
- Storage keys (`app.rs:48-57`, `storage_keys.rs`): scope `-chat-id` and `-entries` per Bot. Leave `-token`, `-email` and UI preferences shared.
- Roster:
  - At `/`, fetch `/supervisor/v1/bots`. A 200 response shows a `BotRoster` view: cards with title, description and state, where a click navigates to `/bots/<name>/`. A 404 means the app is a plain gateway, so it shows today's app unchanged.
  - Login at the roster posts to the first running Bot's `/bots/<name>/v1/login`. Any Bot works because users and keys are shared.
- Switcher: in `chat-ui/src/components/sessions_sidebar.rs:1328-1346`, replace the hard-coded `"rust-bot"` label with an optional `bot_switcher` prop. When it is set, it shows the current Bot's title and a dropdown of the others. When it is `None`, it renders exactly as today.

### 5. Docs
- New `docs/BOTS.md` covering the concept, layout, CLI, single sign-on, the loopback-only limit and Windows notes. Add a short README section and Project-layout entry.

## Verification

- **Unit tests** (`cargo test --lib`, run in CI on Ubuntu and Windows):
  - `BotStore` create, list and damaged-entry handling;
  - port allocation;
  - `create_bot` config rewrite (paths rebased, only websocket enabled, shared keys);
  - `strip_bot_prefix`;
  - lifecycle: create rejects a duplicate name, a bad name, an unknown template and going over `maxBots`; delete refuses an enabled Bot and moves the folder to `.trash/`; enable and disable rewrite `bot.json`;
  - `plan_reconcile`: an enabled Bot that isn't running is started; a disabled Bot that is running is stopped; a missing folder means stop;
  - auth extractors: a chat token on a lifecycle route gets 403; a supervisor token is refused by a gateway's `authorize` because of its audience; a missing token gets 401;
  - `first_signal` with the stdin-EOF entry;
  - the supervised restart exit code;
  - CLI parse tests.
- **Client tests:** `cargo test -p websockets-chat -p chat-ui` for `bot_base`, scoped storage keys, prefixed WS, login and media URLs, and the sidebar label fallback.
- **Integration test** `tests/supervisor_binary_test.rs`, modelled on `tests/acp_binary_test.rs:56`. It needs no LLM:
  1. Create two Bots in a tempdir.
  2. Run `bots serve` on a free port.
  3. Assert `GET /supervisor/v1/bots` lists both as `running`.
  4. Assert `GET /bots/a/v1/auth/config` returns 200 through the proxy.
  5. Kill Bot A's child and assert it comes back `running`.
  6. With an admin token from `bots admin-token`:
     - `POST /supervisor/v1/bots` creates `c`, which becomes `running`;
     - `disable` stops its process;
     - `DELETE` moves it to `.trash/`;
     - the same calls with a chat token get 403.
  7. Run `bots disable b` on the CLI while the supervisor is running, and assert b stops within one reconcile interval.
  8. Stop the supervisor and assert all child PIDs are gone.
- **Manual end-to-end check** (repeats the 2026-11-29 spike through one URL):
  1. `trunk build --release` in websockets-chat, then `cargo build`.
  2. Run `rust-bot bots create alpha --from C:\temp\rust-bot-temp-3\.rust-bot\config.json --users-from …\users.json`, and the same for `beta`.
  3. Run `rust-bot bots serve`.
  4. Open `http://127.0.0.1:18790/` and log in once. Both Bots should be listed.
  5. Chat in alpha, switch to beta from the sidebar, and chat there. Each Bot should show only its own session, with no `session_not_found` in the logs.
  6. Using Swagger or curl with a `bots admin-token`, create, disable and delete a third Bot. Confirm the roster updates in the browser after a reload.
  7. Press Ctrl-C on the supervisor and confirm no `rust-bot.exe` children remain.
- Run `trunk build` and both crates' tests before handing off.

## Progress notes

- **Step 1 (done):**
  - `gateway --supervised` (hidden flag).
  - A closed stdin triggers a graceful shutdown, on the first wait only.
  - A restart request exits with `RESTART_REQUESTED` (75).
- **Step 2 (done, `src/supervisor/`).** Differences from the plan:
  - **No `strip_bot_prefix`:** axum path parameters (`/bots/{name}/ws`, `/bots/{name}/v1/{*rest}`) do the stripping. `proxy::upstream_url` builds the target and is the tested pure function.
  - **Bot configs are built from the template as raw JSON**, through the typed `Config` with serde only and no `load_config`. `${VAR}` placeholders therefore stay placeholders instead of being expanded into the Bot's file.
  - **No workspace seeding at create time.** The gateway seeds its own workspace on first start.
  - **Users are untouched by `lifecycle::create`.** Copying or creating the shared `users.json` (`--users-from`, first-user registration) belongs to the step 3 CLI.
  - **Shutdown guards:**
    - A dropped `BotHandle` still stops its process.
    - After `BotManager::stop_all`, reconcile starts nothing, so the 5 s timer cannot restart Bots during shutdown.
  - **`RunningChild`** (`agent/acp/transport.rs`) gained `take_stdout` and a cancel-safe `wait`.
  - **`api::rest::SecurityAddon`** is now `pub(crate)` and reused for the supervisor's Swagger page (`/supervisor/swagger-ui`).
  - **`tests/supervisor_live_test.rs`** starts two real gateways behind the router. It covers the roster, HTTP and WebSocket forwarding, the gateway's own 401s (no token, or an admin token), disable and full stop. Step 3's binary test still needs to cover the CLI, `bots serve`, killing a child and the CLI-while-running reconcile.
- **Step 3 (done, `src/cli/bots.rs`):**
  - **Commands:** `rust-bot bots [--root] create | enable | disable | delete | list | add-user | admin-token | serve`. The default root is `~/.rust-bot/bots`.
  - **`create --users-from`** copies a `users.json` into the root once and never overwrites an existing one. Users keep their passwords; their old tokens are replaced at the next login.
  - **`add-user` is new** and replaces the plan's first-user registration. It is fully interactive, or scriptable with `--email`, `--role` and `--password-stdin`.
  - **`wizard.rs` refactor:** it now has `prompt_login_password` and `register_web_ui_user`, shared by onboarding and `add-user`.
  - **`tests/supervisor_binary_test.rs`** (real binary) covers:
    - CLI create, list and admin-token;
    - a WebUI restart through the proxy: the gateway exits 75 and the supervisor restarts it;
    - `bots disable` while serving, applied by the reconcile timer;
    - the HTTP lifecycle with the admin token, and 403 for a chat token;
    - killing the supervisor: its gateways see stdin close and stop.
  - **Not covered: killing a Bot's process from outside.** The test has no way to find that process's id. Crash handling is covered by `CrashHistory`'s unit tests.
- **Step 4 (done):**
  - **`websockets-chat/src/bot_base.rs`** reads the Bot from the page path (`/bots/<name>/`). It prefixes the WebSocket URL, login, auth config and `/v1/media/` URLs, and scopes the chat-id and transcript storage keys per Bot (`<key>-bot-<name>`). The token and email stay shared. Without a Bot in the path nothing changes, so a plain gateway behaves as before.
  - **`websockets-chat/src/bot_roster.rs`** has `Root` and the roster page. At `/` it asks `GET /supervisor/v1/bots`: a JSON roster shows the roster, a JSON 401 shows a centred sign-in, and anything else (a plain gateway's HTML fallback) shows the chat. The roster refreshes every 5 s, and a running Bot's card opens its page.
  - **New supervisor route `POST /supervisor/v1/login`:** forwards to the first enabled, running Bot's `/v1/login`. The roster page needs it to sign in before it knows any Bot's name. The supervisor still never checks a password itself.
  - **Supervisor errors** now use the gateway's shape, `{"error": {"message", "code"}}`, so the client shows them.
  - **chat-ui:**
    - `api::login` and `fetch_auth_config` take a base path; `api_url` builds the URLs.
    - New `models::BotChoice`.
    - New `components::bot_switcher`: the sidebar title becomes a drop-down (the Bots, then "All Bots…"), and switching is a page navigation.
    - `LoginForm` gained `show_minimize` and `centered`.
  - **Bug fixed from step 3:** `--password-stdin` kept the byte-order mark that Windows PowerShell puts in front of piped text, so the password never matched.
  - **Tests:**
    - `tests/supervisor_binary_test.rs` now adds a user with `add-user --password-stdin`, signs in through `/supervisor/v1/login` (wrong password gets 401), connects to both Bots with that one token, and loads the UI at `/` and `/bots/alpha/`.
    - Checked by hand in Chrome: the roster lists both Bots; a card opens alpha connected with no second sign-in; the switcher moves to beta; each Bot keeps its own chat id; "All Bots…" returns to the roster.
- **After step 4: a taken supervisor port.** `bots serve` now binds its address before starting any Bot. A taken port stops it with `ServeError::PortInUse`, whose message names the port, `--port` and `supervisor.json`. Covered by unit tests and by `a_taken_supervisor_port_is_reported_and_starts_no_bot` in the binary test.
- **Step 5 (done):**
  - New `docs/BOTS.md`: the idea, the folder layout and `supervisor.json`, every command, creating and deleting Bots, single sign-on, the browser, Bot states, the HTTP API, the limits, how the processes are run, and Windows notes.
  - README: a contents entry, a feature bullet, a "Bots" section and `src/supervisor/` in the project layout. `docs/COMMAND_LINE.md` points to `BOTS.md`.
- **Left for later, as planned:** serving to other machines (forwarded-address handling) and a password sign-in for supervisor admins.
