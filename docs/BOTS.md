# Bots (several bots behind one address)

A **Bot** is a fully separate rust-bot: its own config, workspace, sessions,
memory, skills, cron jobs and logs. `rust-bot bots serve` runs a **supervisor**
that starts one `rust-bot gateway` process per Bot and serves all of them on a
single address, with a roster page to pick a Bot and a switcher to move
between them. One sign-in works for every Bot.

```
browser ──► supervisor  http://127.0.0.1:18790
              ├─ /                     roster page (the embedded chat UI)
              ├─ /supervisor/v1/...    roster, sign-in, lifecycle API
              ├─ /bots/alpha/...  ──►  gateway "alpha" on 127.0.0.1:18800
              └─ /bots/beta/...   ──►  gateway "beta"  on 127.0.0.1:18801
```

Each Bot is its own process because rust-bot's config and data paths are
process-wide. The supervisor keeps no state about clients: every request names
its Bot in the path, and the supervisor only knows which Bots exist and whether
their processes are running.

## Quick start

```bash
# Build the chat UI first: it is embedded into the binary
cd websockets-chat && trunk build --release && cd ..
cargo build --release

# Two Bots, both copied from an existing instance's config,
# with that instance's web UI logins
rust-bot bots create alpha --title "Research Buddy" --description "Digs into topics" \
  --from ~/.rust-bot/config.json --users-from ~/.rust-bot/users.json
rust-bot bots create beta --title "Code Helper" --from ~/.rust-bot/config.json

rust-bot bots serve
```

Open `http://127.0.0.1:18790/`, sign in once, and pick a Bot. Without
`--users-from`, add a login first with `rust-bot bots add-user`.

## Folder layout

Everything lives under the **bots root**, `~/.rust-bot/bots` by default (change
it with `--root` on any `bots` command):

```
<root>/
├── supervisor.json                  optional settings (see below)
├── users.json                       web UI logins, shared by every Bot
├── credentials/
│   ├── private_key.pem              JWT key pair, shared by every Bot
│   └── public_key.pem
├── templates/<template>.json        configs the HTTP API may create Bots from
├── .bots.lock                       held while a command changes the root
├── .trash/<name>-<timestamp>/       deleted Bots
└── <name>/
    ├── bot.json                     {name, title, description, port, enabled, createdAt}
    └── .rust-bot/
        ├── config.json              the Bot's own gateway config
        ├── workspace/               sessions, memory, skills, cron (as for any instance)
        └── logs/rust-bot.log
```

`supervisor.json` (every field optional):

| Key            | Default | Meaning                                         |
| -------------- | ------- | ----------------------------------------------- |
| `port`         | `18790` | Port the supervisor listens on                  |
| `maxBots`      | `10`    | Most Bots the root may hold                     |
| `firstBotPort` | `18800` | First port tried when a new Bot gets one itself |

Disk is the source of truth. Every command edits `bot.json` or a Bot's folder,
and a running supervisor compares the disk with its processes after every API
call and every 5 seconds, starting and stopping Bots to match. So a change made
with the CLI takes effect within a few seconds, without a restart.

## Commands

All are `rust-bot bots [--root <dir>] <command>`.

| Command | What it does |
| ------- | ------------ |
| `create <name> [--title] [--description] [--from <config.json> \| --template <t>] [--port <p>] [--minimal] [--users-from <users.json>]` | Create an enabled Bot. |
| `enable <name>` / `disable <name>` | Mark a Bot to run or not; a running supervisor starts or stops it. |
| `delete <name>` | Move a **disabled** Bot to `.trash/`. |
| `list` | The Bots on disk, with title, port and whether they are enabled. |
| `add-user [--email] [--role admin\|user] [--password-stdin]` | Add a web UI login shared by every Bot. Asks for anything not given. |
| `admin-token --email <e> [--months <n>]` | Print a supervisor-admin token for the lifecycle API (6 months by default). |
| `serve [--host 127.0.0.1] [--port <p>]` | Run the supervisor until Ctrl-C. |

### Creating a Bot

- **Name:** lowercase letters, digits, `-` and `_`. It is the folder name and
  the URL name (`/bots/<name>/`). `templates` and `credentials` are reserved.
- **Template:** `--from` copies any `config.json` on this machine; `--template t`
  uses `<root>/templates/t.json`; with neither, the Bot gets a fresh default
  config, which still needs a provider and model before it can answer.
- **What is changed in the copy:**
  - every instance path (workspace, sessions, logs, …) points into the Bot's
    folder; paths that pointed into the template's own folder are moved along;
  - only the `websocket` channel stays on, bound to `127.0.0.1` on the Bot's
    port with login required (a copied email or WhatsApp channel would answer
    every message twice);
  - JWT uses the shared key pair and `users.json` in the bots root;
  - `--minimal` also switches off the template's MCP servers.
- **Secrets stay placeholders.** `${VAR}` values are copied as they are, not
  expanded. Set those variables where `bots serve` runs; each Bot receives only
  the variables its own config refers to. A Bot whose variables are missing
  does not start and shows as `failed`.
- **Port:** `--port` fixes it (it must be free); otherwise the next free port
  from `firstBotPort` upwards. It is stored in `bot.json`; to move a Bot, edit
  `port` there and the supervisor restarts it on the new port.
- **Workspace:** seeded with the standard files the first time the Bot starts.

To change a Bot later, edit `<root>/<name>/.rust-bot/config.json`, or sign in as
an admin and use the Bot's **Settings**; restarting from the web UI restarts just
that Bot.

### Deleting a Bot

Disable it first, then delete it once it has stopped:

```bash
rust-bot bots disable gamma
rust-bot bots delete gamma
```

The folder is moved, not erased, to `<root>/.trash/<name>-<timestamp>/`. Move it
back to restore the Bot, or remove it to free the space.

## Signing in

All Bots share `users.json` and one JWT key pair in the bots root, so a token
from one Bot is accepted by all of them:

- Add logins with `rust-bot bots add-user`, or copy an existing instance's with
  `create --users-from` (only when the root has no `users.json` yet; an existing
  one is never overwritten). Admins may change a Bot's settings and restart it
  from the web UI; users may only chat.
- The roster page signs in through `POST /supervisor/v1/login`, which passes the
  request to the first running Bot's `/v1/login`. The supervisor never checks a
  password itself, so at least one Bot must be running to sign in.
- The browser keeps the token for the tab. The open chat is remembered per Bot,
  so switching Bots never mixes conversations.

## In the browser

- **`/`** shows a sign-in form, then the roster: a card per Bot with its title,
  description and state, refreshed every 5 seconds. Only a running Bot's card
  opens.
- **`/bots/<name>/`** is that Bot's chat. In the sidebar, the title is a
  drop-down of all Bots (a Bot that is not running shows its state) ending with
  **All Bots…**, which goes back to the roster. Switching loads the other Bot's
  page.
- A plain `rust-bot gateway` serves the same UI and behaves as it always has:
  there is no roster or switcher without a supervisor.

Bot states:

| State        | Meaning |
| ------------ | ------- |
| `starting`   | The process is up; its gateway is not answering yet. |
| `running`    | The gateway answers; the Bot can be opened. |
| `restarting` | It asked for a restart, or crashed and is waiting to start again. |
| `failed`     | It crashed 5 times within 5 minutes, or cannot be started (e.g. a missing variable). Disable and enable it to try again. |
| `stopped`    | Disabled, or not started yet. |

A crashed Bot is restarted after 1, 2, 4, … seconds, at most 30.

## HTTP API

Swagger UI: `http://127.0.0.1:18790/supervisor/swagger-ui`.

| Route | Token | Answer |
| ----- | ----- | ------ |
| `POST /supervisor/v1/login` | none | A chat token, as a Bot's `/v1/login` gives; `503` if no Bot is running. |
| `GET /supervisor/v1/bots` | chat | The roster: `name`, `title`, `description`, `enabled`, `state`. |
| `POST /supervisor/v1/bots` | admin | Create from `{name, title?, description?, template?, port?}`; `201`. |
| `POST /supervisor/v1/bots/{name}/enable` | admin | Enable and start it. |
| `POST /supervisor/v1/bots/{name}/disable` | admin | Disable and stop it (waits for the stop). |
| `DELETE /supervisor/v1/bots/{name}` | admin | Move it to `.trash/`; `409` while it is enabled or still stopping. |
| `/bots/{name}/ws`, `/bots/{name}/v1/...` | the Bot's own | Forwarded to the Bot's gateway; `503` if it is disabled or not running. |

- **Two kinds of token.** A chat token is what signing in returns. A
  supervisor-admin token comes from `rust-bot bots admin-token`: having access to
  the machine is what lets you create one. It is meant only for the supervisor,
  so every Bot refuses it, and a chat token cannot call the lifecycle routes
  (`403`).
- **The supervisor never checks forwarded traffic.** Requests under
  `/bots/<name>/` go to the Bot unchanged, and each Bot's gateway applies its own
  login rules, as it does when run alone.
- **Templates only over HTTP.** `POST /supervisor/v1/bots` accepts a template
  name from `<root>/templates/` or `default` (a fresh config), never a file path.
- Errors have the gateway's shape: `{"error": {"message": "...", "code": 409}}`.

Example with curl:

```bash
TOKEN=$(rust-bot bots admin-token --email me@example.com)
curl -X POST http://127.0.0.1:18790/supervisor/v1/bots \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "gamma", "title": "Gamma", "template": "helper"}'
curl -X POST http://127.0.0.1:18790/supervisor/v1/bots/gamma/disable -H "Authorization: Bearer $TOKEN"
curl -X DELETE http://127.0.0.1:18790/supervisor/v1/bots/gamma -H "Authorization: Bearer $TOKEN"
```

## Limits

- **This machine only.** `bots serve` listens on loopback addresses only and
  refuses any other `--host`. The Bots see every forwarded request as coming
  from `127.0.0.1` and would treat every visitor as local. Serving to other
  machines needs forwarded-address handling, which is not there yet.
- **No password sign-in for supervisor admins** yet: get a token with
  `bots admin-token` on the machine.
- **A taken supervisor port** stops `bots serve` before any Bot starts, with a
  message naming the port. Pick another with `--port`, or set `port` in
  `supervisor.json`.

## How the processes are run

- The supervisor starts `rust-bot gateway --config <root>/<name>/.rust-bot/config.json
  --port <port> --supervised` with the Bot's folder as working directory. The
  Bot's output appears in the supervisor's log prefixed with `[<name>]`; its own
  log is `<root>/<name>/.rust-bot/logs/rust-bot.log`.
- `--supervised` (hidden) changes two things in the gateway:
  - it shuts down gracefully when its standard input closes. That is how the
    supervisor stops a Bot on every OS, and Bots also stop if the supervisor
    dies;
  - a restart from the web UI exits with code `75` (`RESTART_REQUESTED`)
    instead of starting a new process itself, and the supervisor starts it again
    on the same port.
- A Bot that does not stop within its `gateway.shutdownGraceSecs` plus 5 seconds
  is killed, with its child processes.
- Ctrl-C on the supervisor stops every Bot in parallel and waits for them.

## Windows notes

- Windows has no SIGTERM, and a process without a console cannot be sent
  Ctrl-Break, which is why Bots are stopped by closing their standard input.
- Deleting moves the folder instead of erasing it, so a file still held open
  cannot leave a half-deleted Bot behind.
- Windows PowerShell puts an invisible byte-order mark in front of piped text;
  `add-user --password-stdin` drops it, so this works:

  ```powershell
  'my password' | rust-bot bots add-user --email me@example.com --role admin --password-stdin
  ```

- If port 18790 is taken (Docker Desktop, for example, may publish it), use
  `bots serve --port <other>`.
