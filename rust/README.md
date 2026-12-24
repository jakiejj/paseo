# Paseo (Rust)

One binary, `paseo`, that is both the daemon and its CLI. It runs coding agents, manages projects, jj workspaces and terminals, and joins other hosts into a cluster. The API contract is [API.md](API.md); the design is [DESIGN.md](DESIGN.md).

## Build and install

```bash
cargo install --path crates/daemon     # installs `paseo` into ~/.cargo/bin
paseo daemon run                       # foreground; Ctrl-C, SIGTERM or `paseo daemon stop` stops it
```

State lives in `$PASEO_RS_HOME` (default `~/.paseo-rs`, also when the variable is blank): `config.toml`, the SQLite database, jj workspaces, the local socket `paseo.sock` and the CLI's cached token. The daemon listens on `127.0.0.1:6866` and on `paseo.sock` by default.

Upgrades keep the database: the daemon applies schema migrations at start. It refuses to start on a database written by a newer build and names the version; install that version again rather than downgrading. A database from before v3.0 is renamed to `paseo.db.<version>.bak` (with its `-wal` / `-shm`) and the daemon starts empty, logging the rename. Cluster membership and tokens live in that database, so after that one upgrade re-create or re-join the cluster and re-issue tokens.

Every build drives Claude and Codex with [native Rust clients](../docs/providers.md#paseo-rs-provider-transports). Put `claude` and `codex` on the runtime's `PATH` and sign in to the CLIs you use. To use an installed external adapter instead, set `adapter = "acp"` under `[agents.providers.claude]` or `[agents.providers.codex]`. Custom commands retain their configured transports.

Claude chats ignore `CLAUDE_CODE_EXECUTABLE`. To run another `claude`, set `command` to its path and `adapter = "native"` under `[agents.providers.claude]`. Side conversations ignore `command` and use `CLAUDE_CODE_EXECUTABLE`, or else `claude` on `PATH`; set the variable in that section's `env` to run the same binary there.

Antigravity (the built-in Antigravity plugin) runs the installed `agy acp` CLI directly and reads its model catalog over ACP. It starts disabled, as does any plugin's provider; turn it on in the app's provider settings.
Install `agy` 1.5.1 or later on the daemon host and sign in there; an older `agy` shows as unavailable with the reason in `provider.list`. agy reads a different sign-in under SSH (`SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` set), and the provider's report says which applies. If the daemon cannot find it on `PATH`,
set `command` to the absolute CLI path and `args = ["acp"]` in `[agents.providers.antigravity]`.

When a provider advertises `steer`, `agent.steer` and `agent.queue.promote` add text to the running turn instead of cancelling it. For background tasks, check the reported stop capability before calling `agent.task.stop`.

Projects are jj repos or plain directories. Workspaces can share a directory or use separate jj checkouts. Checkpoints are labelled jj operations ([docs/jj.md](../docs/jj.md)). The daemon host needs jj 0.48 or later on its `PATH`. A git repo without `.jj` is refused: run `jj git init --colocate` once in its root, and Paseo never does it for you. Colocation keeps `.git`, so `gh`, editors and build scripts still work. A plain directory opens without version control, and its `jj.*` calls answer `failed_precondition`. Colocated secondary workspaces and `jj git fetch` need git 2.42 or later.

Agents in a jj workspace run with `jj` and `git` shims first on their `PATH`: links in `$PASEO_RS_HOME/shims` to the `paseo` binary, refreshed at every `daemon run`. The `jj` shim serializes jj commands per working copy and records the agent as the author of its operations; the `git` shim allows read-only git only. They steer agents, they don't sandbox them (API.md, "Agents in jj workspaces").

Hosts in a cluster must run the same build. A link to a host on another build is refused, and the reason shows in `paseo hosts`.

### Smaller builds

Each optional crate is a Cargo feature of `paseo-daemon`, all on by default. Workspaces, terminals and agents are always built. A compiled-out feature's methods, topics and capabilities are absent: `rpc.list` and MCP don't list them, and calling one gets the unknown-method error.

| Feature   | Crate           | What goes                                                                |
| --------- | --------------- | ------------------------------------------------------------------------ |
| `cluster` | `paseo-cluster` | Clusters, links and routing to other hosts; `et://` addresses            |
| `et`      | (cluster)       | Dialing `et://` over Eternal Terminal (needs protoc, libsodium, OpenSSL) |
| `extras`  | `paseo-extras`  | Dictation, structured generation, the Groq key, ntfy notifications       |
| `forge`   | `paseo-forge`   | GitHub pull request status, create and merge, merge watches (`gh`)       |
| `mcp`     | `paseo-mcp`     | The `/mcp` endpoint agents use for Paseo tools                           |
| `skills`  | `paseo-skills`  | Installing Paseo's orchestration skills into agents' skill roots         |
| `threads` | `paseo-threads` | Shared threads that the user and several agents post into                |

`et` turns on `cluster`. `portable` is every feature except `et`, for builds without protoc, libsodium, OpenSSL or access to the private et-tunnel repo (CI builds this way). For example, a single host with no MCP tools and no extras:

```bash
cargo install --path crates/daemon --no-default-features --features threads,forge,skills
```

## CLI

```bash
paseo daemon run [--listen ADDR]...    # foreground; one daemon per $PASEO_RS_HOME; --listen (repeat or comma list) beats PASEO_LISTEN and [server] listen
paseo daemon run --allow-origin ORIGIN # also admit browsers from ORIGIN (repeat or comma list), on top of [server] allowed_origins
paseo daemon stop [--timeout SECS] [--kill-terminals]   # SIGTERM via $PASEO_RS_HOME/daemon.pid, waits for exit (default 30); Unix only
paseo daemon status                    # daemon.status: version, uptime, pid, paths, counts, providers on PATH; says so when no daemon runs or it does not answer
paseo daemon install [--print]         # systemd user unit / launchd agent (see "Running as a service")
paseo daemon upgrade <bin|.app> [--label C] [--wait]   # switch to a new build with a trial and a way back (docs/rs-deploy.md)
paseo daemon upgrades [--wait ATTEMPT] # the upgrade history of this home
paseo methods                          # every method and topic (--json adds the schemas)
paseo call agent.list '{"archived":false}'   # any method; prints its JSON result
paseo sub agents ['{…}'] [--from SEQ]  # a topic's events as JSON lines; exits 1 when the daemon ends it or it falls behind
paseo agent ls [-a] [--workspace ID]   # also `paseo ls [-a]`
paseo agent create ["fix the flaky test"] [--provider claude] [--cwd DIR | --workspace ID] [--model M] [--mode M] [--title T]   # also `paseo run`
paseo agent get|cancel|archive <id>
paseo agent prompt <id> "also update the docs"
paseo agent wait <id> [--timeout SECS] # until it stops running (default 10 min); exits 1 if it still runs
paseo agent logs <id> [-n 50]          # latest timeline items
paseo agent options <id>               # session config options (thinking level, …) and their choices
paseo agent set-option <id> <key> <value>   # e.g. `thought_level high`
paseo agent set-model|set-mode <id> <value>
paseo agent permissions [<id>]         # requests waiting for an answer
paseo agent respond <id> <request id> <option id>
paseo agent sessions [--cwd DIR | --workspace ID] [--provider P] [--limit N]   # Claude Code / Codex sessions started outside Paseo
paseo agent import <session id> [--provider claude] [--cwd DIR | --workspace ID]
rust/scripts/import-from-ts.py --rs-bin PATH [--dry-run]   # import every Node Paseo agent (Claude Code, Codex) with its title; see the script header
paseo project open [DIR]               # open a jj repo or plain directory as a project; a git repo needs `jj git init --colocate` once
paseo project ls
paseo project trust [DIR] [--status | --revoke]   # trust the repo's .paseo/config.toml commands as they are now (see "Trust")
paseo workspace ls [-a] [--project ID] # -a adds archived workspaces
paseo workspace create --isolation local --path DIR [--title T]   # share the project or existing jj workspace
paseo workspace create --project ID [--on BOOKMARK|REVSET] [--bookmark B] [--title T]   # a jj workspace
paseo workspace archive <id>           # agents and terminals stop; last reference removes a daemon-made checkout
paseo terminal ls [--workspace ID]
paseo terminal create [--cwd DIR | --workspace ID] [--title T] [-- cmd...]
paseo terminal kill <id>               # it stays listed as exited
paseo terminal rm <id>                 # kill it and everything it started, and forget it
paseo terminal capture <id> [--scrollback N]
paseo terminal attach <id>             # raw TTY to the terminal, sized to this window; Ctrl-] detaches
paseo attention [ls]                   # finished agents, pending permissions, waiting terminals
paseo attention clear <id> | --target <agent or terminal id>
paseo pair [--name phone] [--address HOST:PORT]   # token, QR code and link for the app (see "Pairing the app")
paseo pair --invite viewer [--label Guest]        # an invitation link instead of a token
paseo host add '<tcp://…?invite=… link>'          # redeem an invitation; --url then uses the saved token
paseo skill ls | add <git url> [--path P] [--name N]
paseo hosts                            # cluster members with reachability (host.list)
paseo cluster create|invite|join|link|unlink|remove|leave|get   # see "Clusters"
paseo debug dump [TABLE...]            # the SQLite state as JSON, {table: [rows]}; no daemon needed (see below)
```

`--url` (env `PASEO_URL`, e.g. `ws://127.0.0.1:6866/ws`), `--token` (env `PASEO_TOKEN`), `--host <id or name>` and `--json` work on every command. Without `--json`, lists print as tables and other results as text; `call` and `cluster` print JSON either way. Output piped into a reader that quits early (`paseo methods | head`) ends quietly. `--host` routes the call to another member of the cluster; commands that take a directory (`project open`, `--cwd`) then need an absolute path on that host, since the local directory is never sent. `--url et://[user@]host` reaches a daemon on another machine over Eternal Terminal without a token (see [Remote access over Eternal Terminal](#remote-access-over-eternal-terminal)). Without `--url` and `--token`, the CLI talks to this home's daemon over `$PASEO_RS_HOME/paseo.sock` (mode `0600`, so only you can connect) and needs no token. When the socket is missing or does not answer, it uses TCP: without `--token`, the CLI gets a token named `cli` from the running daemon and caches it in `$PASEO_RS_HOME/cli-token` (mode `0600`; the home dir is kept `0700`). To get it, the CLI writes a one-use `cli-bootstrap` token to the database, calls `token.issue` with it, then revokes and deletes it. It does this only when `--url` is this home's daemon (the `listen` address, or loopback on its port); any other `--url` needs `--token`. A cached token the daemon rejects is replaced once.

`paseo debug dump` opens `$PASEO_RS_HOME/paseo.db` read-only and prints every table (or the ones named) as an array of rows. Text holding JSON is inlined. Secrets print as `<redacted>`: token and invite hashes, any column or JSON field named `*_hash`, `*_key`, `*_token`, `*secret*` or `*password*`, and `kv` values under such keys (the cluster link secret, a stored Groq key). Transcripts are not secrets and print as stored.

## Tokens

Every client needs a client token. Issue one per device:

```bash
paseo token issue --name phone         # prints the token; works without a running daemon
paseo token issue --name laptop --web  # needs the daemon; prints a one-time /login?code=… URL (valid 5 minutes); loopback hosts print as localhost, like the app
paseo token list                       # also `token ls`; revoked tokens included
paseo token revoke <id or name>
```

Revoking a token closes every open connection that uses it. Names starting with `link:` are reserved for cluster links.

With a daemon running, `token issue` goes through it. Without one, the token is written to the database directly and replicates to the cluster when the daemon next starts.

Paste the token into the app's password field. In a browser, open the `--web` URL and press Sign in: that sets a `paseo_token` cookie (`__Host-paseo_token` with `[server] https = true`) and redirects to `/`. Opening the link alone does not use the code.

### Pairing the app

`paseo pair [--name phone] [--address HOST:PORT]` issues a token and prints it three ways: a QR code of `tcp://<host>:<port>?password=<token>` for the app's scanner, the same URI as an `https://app.paseo.sh/#connect=…` link, and the host, port and token for the app's Direct connection form. `--address` defaults to `[server] listen`. A loopback address only works from this machine, so pass the forwarded address (ET, `ssh -L`) or a LAN or Tailscale name the daemon listens on; `pair` warns when the address is loopback. The daemon serves plain `ws://`, so the URI never asks for TLS.

`paseo pair --invite owner|operator|viewer [--label NAME]` creates a single-use invitation valid 24 hours and prints `tcp://<host>:<port>?invite=paseo_inv_…` the same three ways. `owner` adds a device to the owner account; `operator` and `viewer` invite a new account with those presets expanded into permissions. No token exists until a device redeems it. `paseo host add <link>` on another machine chooses a token, redeems the invitation in its hello, and saves the token in `$PASEO_RS_HOME/remotes.json` (mode 0600), which later commands with `--url ws://<host>:<port>/ws` use when no `--token` is given. See `docs/rs-accounts.md`, "Invitations".

Agents get their own tokens, named `agent:<id>`. These are limited to methods marked `agent` in API.md and to the agent's workspace, plus workspaces it created and workspaces holding its descendants (see `Caller` in API.md). In a cluster, client tokens replicate to every member, so a token issued on one host works on all of them.

## config.toml

Every section is optional. An unknown section or key is an error: the daemon refuses to start and names it.

`PASEO_LISTEN` overrides `[server] listen`, and `paseo daemon run --listen` overrides both. The CLI reads `PASEO_LISTEN` too, but not another process's `--listen`; pass `--url` to reach a daemon started with one.

```toml
host_name = "workstation"              # default: the machine hostname

[server]
listen = "127.0.0.1:6866"              # keep it on loopback; reach it over ET (below)
# listen = ["127.0.0.1:6866", "100.64.0.5:6866"]   # several listeners (or "a,b"); local clients (CLI, pair, agents' MCP URL) use the first
web_root = "/path/to/web/dist"         # serve the web app at / (see "The existing Paseo app")
allowed_origins = ["https://example.com"]  # extra Origin values besides same-host ones
allowed_hosts = ["box.tail1234.ts.net"]    # extra Host names browsers may use (DNS-rebinding guard)
https = false                          # true behind a TLS proxy: the login cookie is Secure
et_listen = "0.0.0.0:2022"             # embedded Eternal Terminal server for et:// links; "off" turns it off

[agents]
resume_on_startup = false              # after a restart, prompt agents that were running
resume_prompt = "Resume working."      # the prompt sent then
# idle_runtime_cleanup = true          # release idle resumable sessions
# force_idle_runtime_cleanup = false   # skip provider vetoes and queued deliveries
# idle_stop_secs = 3600                # idle period for either mode
# idle_release_hook = "notify-idle"    # run in PASEO_RS_HOME when a sweep releases the final agent runtime
probe = true                           # start each installed provider once to learn its models and modes
# claude_transport, claude_runtime_safety, claude_task_details and claude_subagents are accepted for
# compatibility and ignored: Claude always uses the native client

[agents.providers.gemini]              # add an ACP agent (claude and codex are built in)
command = "gemini"
args = ["--experimental-acp"]
env = { GEMINI_MODEL = "gemini-2.5-pro" }
name = "Gemini"

[agents.providers.claude-work]         # another account of a provider; or use Duplicate in the app
extends = "claude"                     # starts from that provider's command, adapter and env
name = "Claude (Work)"
instance_settings = { configDir = { mode = "managed" } }  # its own sign-in, in $PASEO_RS_HOME/providers/claude-work

[workspaces]
clone_root = "/home/me/code"           # project.clone target; default ~/code
worktree_root = "/home/me/worktrees"   # default $PASEO_RS_HOME/worktrees
populate_exclude = ["*.log"]           # gitignore patterns a copy-on-write populate leaves out of new workspaces

[forge]
status_poll_secs = 60                  # forge.status topic poll while subscribed
watch_poll_secs = 300                  # change-request watch (auto_archive_on_merge)
change_request_poll_secs = 15          # agent change-request watches (change_request.subscribe)
gh_timeout_secs = 30                   # per gh run

[terminals]
idle_ms = 5000                         # quiet time after output before "waiting" attention
scrollback = 2000                      # lines kept per terminal
output_buffer = 4194304                # bytes queued per subscriber (4 MiB); a slower client gets a resync
agent_hooks = false                    # install hooks so Claude Code, Codex and OpenCode report their state

[relay]                                # reach this host from anywhere, end-to-end encrypted; `paseo relay enable` or `paseo relay pair` sets it
enabled = false
endpoint = "relay.paseo.sh:443"        # or your own paseo-relay, with use_tls = true for wss

[cluster]
address = "ws://10.0.0.5:6866"         # how other members reach this host, or "none"; default [server] listen
sync_timeout_ms = 30000                # how long a link waits for a sync reply (at least 100)
anti_entropy_ms = 300000               # how often a live link repeats the full exchange (at least 100)

[dictation]
url = "https://api.groq.com/openai/v1/audio/transcriptions"
model = "whisper-large-v3-turbo"
api_key_env = "GROQ_API_KEY"           # name of the env var that holds the key
# api_key = "gsk_…"                    # inline key; wins over api_key_env
# via_host = "workstation"             # without a key, forward clips to this host

[llm]
url = "https://api.groq.com/openai/v1/chat/completions"  # Groq; uses the Groq key
model = "openai/gpt-oss-20b"           # must support response_format json_schema
api_key_env = "GROQ_API_KEY"           # default only without base_url
# api_key = "gsk_…"
# base_url = "http://127.0.0.1:11434/v1"  # any OpenAI-compatible API instead of Groq; model required, key optional

[notify]
# enabled = true                       # unset: off until `notify.test` opts in; false forces off
server = "https://ntfy.sh"
# topic = "paseo-…"                    # default: the cluster's topic, else a random one kept in the DB
scheme = "paseo-rs"                    # deep link scheme in the notification's Click URL (the Paseo RS app's)

[secrets]                              # where groq.key.set keeps the key
store = "auto"                         # OS keychain if it answers at start, else the database; "sqlite" never asks the keychain

[skills]                               # where `skill.select` installs the bundled skills
targets = ["~/.agents/skills", "~/.claude/skills", "~/.gemini/config/skills"]  # the default
# source = "/home/me/my-skills"        # extra skills (default $PASEO_RS_HOME/skills); same name replaces a bundled one

[projects."/home/me/code/app"]         # per-host overrides of that project's .paseo/config.toml
scripts.dev = "npm run dev"
```

### Idle agents

Use **Host → Daemon** to change [idle cleanup](../docs/agent-lifecycle.md) on a running host. Saved settings override the corresponding `[agents]` defaults across restarts. Force release can interrupt provider background work. It keeps the same idle period.

The idle release hook runs with the daemon user's permissions in `PASEO_RS_HOME`. Disabling cleanup preserves the script. Save an empty script to clear it.

### Project config: `.paseo/config.toml`

Commit this in the repo. The host's `[projects."<path>"]` table merges over it key by key, and the host's values win.

```toml
[worktree]
setup = ["npm ci"]                     # run in a terminal named `setup` in each new jj workspace
teardown = ["docker compose down"]     # run before a daemon-created jj workspace is removed

[scripts]
dev = "npm run dev"
test = { command = "npm test", cwd = "packages/app", env = { CI = "1" } }

[mcp.github]                           # extra MCP servers passed to agents
command = "github-mcp"
args = ["stdio"]

[mcp.docs]
url = "https://docs.example.com/mcp"
headers = { Authorization = "Bearer …" }

[hooks]                                # one command or a list each
agent_finished = "scripts/notify.sh"   # an agent went idle (or stopped on an error)
turn_finished = "…"                    # every turn end
workspace_archived = "…"
agent_started = "…"                    # an agent was created in the workspace
permission_requested = "…"             # an agent asks for a permission
working_copy_changed = "…"             # the workspace's working copy (`@`) became another change
```

#### Lifecycle hooks

`[hooks]` commands run with `sh -c` in the workspace directory (the project directory once an archived jj workspace is gone), with these variables set:

| Variable           | Value                                                                                                                                                                                   |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `PASEO_HOOK`       | the hook's key under `[hooks]`                                                                                                                                                          |
| `PASEO_AGENT`      | the agent id; empty for `workspace_archived` and `working_copy_changed`                                                                                                                 |
| `PASEO_WORKSPACE`  | the workspace id                                                                                                                                                                        |
| `PASEO_STATUS`     | `idle` or `error` (`agent_finished`); the stop reason, e.g. `end_turn`, `cancelled`, or `error` (`turn_finished`); `archived`; `started`; `pending` (`permission_requested`); `changed` |
| `PASEO_PERMISSION` | `permission_requested` only: the request's title, prefixed with the agent's                                                                                                             |
| `PASEO_CHANGE`     | `working_copy_changed` only: the new `@` change id                                                                                                                                      |

A hook runs after the event and never holds it up or fails it. Each command gets 60 s, after which its process group is killed; its exit code and output go to the daemon log. A cancelled turn fires `turn_finished` but not `agent_finished`. `working_copy_changed` fires when a `jj.status` refresh finds a new `@` change: `jj new`, `jj edit`, a commit, from Paseo or from a jj in a terminal, noticed while a client subscribes to the workspace's `jj.status`. For anything bigger, connect as a client.

### Trust

A cloned repo's `.paseo/config.toml` can run any shell command, so its `worktree.setup`, `worktree.teardown`, `scripts`, `mcp` and `hooks` sections stay off until you trust the project. Read the sections, then trust the hash you reviewed:

```bash
paseo project trust /home/me/code/app --status   # what `project trust` would trust
paseo project trust /home/me/code/app            # status, then trust the hash it returned
# or by hand:
paseo call project.trust.status '{"path":"/home/me/code/app"}'   # {trusted, hash, sections}
paseo call project.trust '{"path":"/home/me/code/app","hash":"<hash from status>"}'
paseo call project.trust '{"path":"/home/me/code/app","revoke":true}'
```

If the gated sections change between review and approval, `project.trust` returns `conflict`. Review them again. A later change disables them together and raises `project_untrusted` for that directory.

Each added jj workspace uses its own file. It can use the main checkout's approval while both copies of the gated sections match the approved hash. Review and trust a divergent checkout at its own path. Revoking trust at that path blocks inheritance until you approve it again. A separate clone needs its own approval.

Host overrides always apply. The daemon applies the main path's `[projects."<path>"]` settings first, then the checkout's overrides.

## Running as a service

```bash
paseo daemon install                   # writes the unit below for this binary, PATH and $PASEO_RS_HOME
paseo daemon install --print           # print it instead of writing it
```

It prints the commands that enable the service. The unit is named `paseo-rs` (launchd label `sh.paseo.rs.daemon`) so it never replaces the TypeScript Paseo's `paseo.service`. On shutdown (SIGTERM or Ctrl-C) the daemon waits up to 10s for agent adapters to stop before it exits. Terminals keep running. Their processes belong to `paseo pty-holder`, a separate process the daemon starts on first terminal use (`setsid`, socket `$PASEO_RS_HOME/pty-<version>.sock`, log `pty-holder.log`). The next daemon reattaches to them and rebuilds each screen from the holder's last 1 MiB of output. After an upgrade the old holder keeps its terminals and exits when the last one is gone; new terminals go to the new holder. The units leave the holder running when the daemon stops (`KillMode=process`, launchd `AbandonProcessGroup`). To end every terminal with the daemon, stop it with `paseo daemon stop --kill-terminals`. `paseo daemon status` lists the holders.

To switch a running service to a new build, use `paseo daemon upgrade` rather than replacing the binary and restarting: see [docs/rs-deploy.md](../docs/rs-deploy.md).

One daemon runs per `$PASEO_RS_HOME`: `daemon run` holds a lock on `daemon.pid`, which holds its pid and listen address, and a second one exits with an error naming the running pid. Other commands connect to that listen address, so a daemon started with `--listen` needs no `--url`. `paseo daemon stop` sends that pid SIGTERM and waits for the lock to drop. The daemon logs to `$PASEO_RS_HOME/daemon.log` (mode `0600`), which rotates at 10 MiB and keeps `daemon.log.1` to `.3`. It also logs to stderr when stderr is a terminal or the systemd journal. `RUST_LOG` sets the level.

After a restart, the timeline marks interrupted turns and cancels approvals from the old
provider connection. The daemon reopens sessions with waiting prompts, four at a time, and delivers them in
order. With an empty queue, `agents.resume_on_startup` enables `agents.resume_prompt`.
Other sessions stay idle until the next prompt, which reopens the saved session. If recovery
cannot reopen a session with pending work, the agent keeps its session ID and waiting prompts
and asks for attention. Review the timeline before taking over.

### systemd (user unit)

`~/.config/systemd/user/paseo-rs.service`:

```ini
[Unit]
Description=Paseo daemon (Rust)
After=network-online.target

[Service]
ExecStart="/home/me/.cargo/bin/paseo" daemon run
Restart=on-failure
# Agents run in this environment; put keys such as GROQ_API_KEY in the env file.
Environment="RUST_LOG=info"
Environment="PATH=/home/me/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
EnvironmentFile=-%h/.config/paseo-rs/env

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now paseo-rs
loginctl enable-linger "$USER"         # keep it running after logout
journalctl --user -u paseo-rs -f         # or $PASEO_RS_HOME/daemon.log
```

Put `GROQ_API_KEY=…` in `~/.config/paseo-rs/env`.

### launchd (macOS)

`~/Library/LaunchAgents/sh.paseo.rs.daemon.plist` runs `paseo daemon run` with your `PATH` (and `PASEO_RS_HOME` when set), `RunAtLoad` and `KeepAlive`. The daemon writes its own `daemon.log`; launchd sends stdout and stderr to `$PASEO_RS_HOME/launchd.log`, which only catches early crashes. `KeepAlive` restarts the daemon after `paseo daemon stop`, so use `launchctl unload` to stop it for good. Add keys such as `GROQ_API_KEY` under `EnvironmentVariables`, then:

```bash
launchctl load -w ~/Library/LaunchAgents/sh.paseo.rs.daemon.plist
```

launchd does not expand `~`, so write absolute paths.

## Remote access over Eternal Terminal

Keep the daemon on loopback and reach it over [Eternal Terminal](https://eternalterminal.dev). ET reconnects after network changes and sleep, and the daemon has no public port. The CLI and cluster links speak ET themselves (the `et` feature, on by default), so you need no `et -t` forward:

```bash
paseo --url et://me@workstation ls
paseo --url et://me@workstation token issue --name phone   # runs `paseo token issue` on workstation over SSH
```

The address is `et://[user@]host[:et_port][?ssh=PORT&port=DAEMON_PORT]`. `user` defaults to `$USER`, the ET port to 2022, the SSH port to 22, and the daemon port to 6866. The remote host needs `paseo` on the `PATH` of a login shell, or in `~/.local/bin` or `~/.cargo/bin`. It needs no `etserver`: the daemon serves ET itself on `[server] et_listen` (default `0.0.0.0:2022`, `"off"` to turn it off). If that port is taken, for example by an `etserver` you keep for interactive `et`, the daemon logs a warning and serves no ET; set `et_listen` to another port, or dialing hosts fall back to that `etserver` on `et_port`.

How a connection is made:

- **SSH bootstrap.** Auth tries ssh-agent (`SSH_AUTH_SOCK`), then `$PASEO_SSH_IDENTITY`, then `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa` without a passphrase. `~/.ssh/config` is not read, so put the user and ports in the address.
- **Host keys.** The first connection pins the host key in `$PASEO_RS_HOME/et_known_hosts`, which uses OpenSSH `known_hosts` syntax. A changed key is refused with `does not match`; delete the line to trust the new key.
- **Session.** Over SSH, the dialer runs `paseo et session --json` on the host, which asks the daemon for a one-session ET credential and its ET port (`{"id", "passkey", "port"}`). The dialer uses that port unless the address names one, as it must for a host behind a port mapping. Unused, it expires after a minute. When that fails (an older daemon, ET off), the dialer registers one with the host's `etterminal` and uses `et_port`.
- **Tunnel.** The WebSocket runs through the ET tunnel to the remote `127.0.0.1:<port>`. The daemon's ET server forwards only to its own listen ports on loopback and refuses any other destination. The tunnel survives network changes: the CLI watches the local route and tells ET when the path changes. When the daemon stops, it ends every ET stream, so the other end sees the connection close at once instead of after its 30 s recovery budget. A session whose client stays away longer than the client asked for (at most 5 minutes) is dropped.
- **Token.** The ET session carries bytes only; the daemon still checks a token. Without `--token`, the CLI runs `paseo token issue --json --name cli-<hostname>` on the host over SSH and caches the result in `$PASEO_RS_HOME/et-tokens.json` (`0600`), keyed by the canonical address. A cached token the daemon refuses is reissued once.

The app follows the same flow. Over SSH it runs `sh -lc 'PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH" exec paseo token issue --json --name <name>'` and reads `{"token": …}` from the output, skipping any login-shell noise before the first `{`. It then opens the ET tunnel to `127.0.0.1:6866` and sends `hello` over it.

Without the `et` feature, `et://` addresses fail with an error. Any byte tunnel still works by hand:

```bash
et --tunnel 6866:6866 me@workstation   # local 6866 -> workstation's 127.0.0.1:6866; some ET builds read -t as a pty request
```

Then point the app or CLI at `ws://127.0.0.1:6866/ws` with a token from that host. `ssh -L` works the same way.

The daemon has no TLS: tokens cross the network in clear text. It logs a warning at startup when `listen` is not loopback, Tailscale (100.64.0.0/10) or a private LAN address.

### Phone over ET

The Paseo RS app on `rust-v1` has no ET or SSH transport of its own: it reaches the daemon with a Direct connection to a port that something else forwards. On Android, run ET in [Termux](https://termux.dev) and point the app at the phone's own loopback.

On the host, once:

```bash
paseo daemon run                                   # or the systemd unit; listens on 127.0.0.1:6866
paseo pair --name phone --address 127.0.0.1:6866   # QR code and link for the phone's loopback; ignore the loopback warning
```

On the phone:

1. Install the APK: `npm run build:apk:rs` writes `artifacts/paseo-rs-arm64.apk`.
2. In Termux, install OpenSSH (`pkg install openssh`) and Eternal Terminal, put your SSH key on the phone, then keep this running: `et --tunnel 6866:6866 jakie@136.117.111.85`. ET logs in over SSH (port 22), then talks to `etserver` on port 2022, so both ports must be open to the phone. The stock `et` client needs a real `etserver` on the host; the daemon's embedded one serves only Paseo's own clients, so set `et_listen` on that host to a port other than 2022. Without ET, `ssh -N -L 6866:127.0.0.1:6866 jakie@136.117.111.85` gives the same forward but drops when the network changes.
3. In Paseo RS, add a host with **Scan QR code** and scan the `pair` output, or use **Direct connection** with `127.0.0.1:6866` and the token from `pair` as the password.

If the app cannot connect, check the forward from Termux with `curl http://127.0.0.1:6866/health`, which answers `ok`.

## Clusters

A cluster is a set of hosts that share client tokens and route calls to each other. Hosts do not need a direct link to every other host: calls go hop by hop along the shortest path (at most 8 hops). Set `[cluster] address` on each host to an address its neighbours can dial. A host they cannot dial, such as a laptop behind NAT, sets `address = "none"` or joins with `--self-address none`: it dials its neighbours, and they send their calls, subscriptions and record updates back over that connection. One end of every link needs an address.

```bash
# on host A
paseo cluster create home [--address ws://10.0.0.5:6866]
paseo cluster invite                         # -> {"code":"…"}, single use

# on host B
paseo cluster join <code> [--address URL] [--self-address URL]   # links B to A and pulls the cluster record

# optional extra link, from any member to another member
paseo cluster link ws://10.0.0.7:6866

paseo hosts                                  # members, reachability, hops, errors
paseo --host B ls                            # any command, run on B
```

The host running `cluster link` remembers the verified address across restarts. Use an address reachable from that host, even if the peer advertises loopback to the cluster. Other members keep their own routes. Run `cluster link` again to change the address or unlink to forget it.

Remove a member with `paseo cluster remove <host id>`. Removal is permanent, so the host cannot rejoin with its old id. Drop a single link with `paseo cluster unlink <host id> [--peer <host id>]`. `paseo cluster join --address` reaches the inviting host by another route, and `--self-address` sets the address the cluster dials for this host (`none` for a host nobody can dial). `paseo cluster leave [--force]` asks a neighbour to remove this host, then forgets the cluster here; client tokens it already has keep working. The last member leaves without asking anyone, and `--force` leaves even when no member answers. A host that left is removed like any other, so it cannot rejoin that cluster with its old id.

**Linking over ET.** Advertise an `et://` address and members dial it over Eternal Terminal, as the CLI does. Each host advertises the address its neighbours SSH to:

```bash
# on A
paseo cluster create home --address et://me@hostA
paseo cluster invite
# on B
paseo cluster join <code> --self-address et://me@hostB
```

Or set `[cluster] address = "et://me@hostA"`. Each daemon SSHes with its own user's keys and pins host keys in its own `et_known_hosts`. Link tokens still come from the join handshake, which goes over the tunnel as well. Without the `et` feature, use one `et -t <local>:6866` forward per neighbour and advertise `ws://127.0.0.1:<local>`.

## Dictation and LLM

Both use Groq by default. Set the key from the app (`groq.key.set`, stored on this host and used without a restart), set `GROQ_API_KEY` in the daemon's environment, or add `api_key` under `[dictation]` and `[llm]`. A key in the config wins, and `groq.key.set` then answers `conflict`. Each host keeps its own key; hosts without one forward to a host that has one.

- **Dictation**: the app streams 16 kHz PCM to `dictation.start`, then `dictation.finish` returns the text. Settings > Voice picks the speech-to-text engine (`features.dictation.stt`: `groq`, `local` or `openai`, with the TS `PASEO_DICTATION_*` variables). Groq is the default, unlike TS, so one Groq key serves dictation and voice mode. `[dictation] url` and `model` set Groq's endpoint and win over the app. On Groq, a host without a key forwards the clip to `[dictation] via_host`, or else to the first reachable host with a Groq key. The `local` and `openai` engines run on this host and never forward.
- **LLM**: names agents and workspaces from their first prompt and writes summary seeds. `[llm] base_url` points it at any OpenAI-compatible server instead (Ollama, OpenAI, OpenRouter); its key comes only from `api_key` / `api_key_env`, so the Groq key never goes there, and a local server needs none. With neither `base_url` nor a Groq key, workspace names and summary seeds run on the agent's own provider: a hidden, tool-less session that never shows up as an agent. Otherwise a host asks a cluster host that has a key (`llm` capability). Agent titles use only `base_url` or a Groq key; without one they stay the prompt's first line.

## Notifications (ntfy)

When an agent finishes, needs a permission or fails, or a terminal is waiting for input, and no client is watching it, the daemon posts to [ntfy](https://ntfy.sh). The body names the provider and the workspace (`Claude Code finished in Login page`). It never carries the agent's title (without an LLM key that is the prompt's first line) or the agent's output. Tapping the notification opens the agent (or the workspace with that terminal) in the Paseo RS app through a `paseo-rs://h/<host>/…` link; `[notify] scheme` changes the scheme.

When a host upgrade finishes, the serving daemon posts the verdict and short build hashes. Tap it to open that host’s update details. The ntfy subscription is independent of Paseo’s foreground notices. It works with Paseo closed and can also alert while you’re looking at the host.

```bash
paseo call notify.test                       # sends a test and prints {topic, server, subscribe_url, enabled}
paseo call notify.config.get                 # this host's effective {enabled, topic, server, subscribe_url}
paseo call notify.config.set '{"enabled":true,"topic":"my-topic"}'   # applies to every reachable cluster host
paseo call notify.subscribe_url              # {url, app_url, topic, server}: a URL for a QR code and the ntfy app deep link
```

Nothing is posted until you opt in. `notify.test` opts in this host and every reachable cluster host once the test post succeeds, and the opt-in survives restarts. `[notify] enabled = true` turns notifications on without it; `enabled = false` turns them off. A value set with `notify.config.set` overrides `[notify] enabled`, `topic` and `server` from the config file; pass `""` as `topic` or `server` to clear that override. Hosts it could not reach are listed in `unreached` and keep their old settings. A topic must be 1–64 letters, digits, `-` or `_`, and a server an `http://` or `https://` URL without a query or fragment.

Subscribe to the topic in the ntfy app. Hosts in a cluster share one topic. Anyone who knows a topic on the public server can read it, so the default is a random one. Set `[notify] server` to a self-hosted ntfy if that matters to you.

## Agent profiles

In Paseo RS, open **Settings → Hosts**, select a host, then open **Agent profiles**.
Save a provider, model, mode, thinking setting, and provider options to reuse from
the composer. Profiles belong to the selected host. Add notes so agents can choose
a suitable profile through the `list_profiles` MCP tool.

Profile instructions are part of the new agent's configuration. ACP adapters receive
them as context with the first prompt on each adapter connection. Choosing a profile
for an existing agent applies its model, mode, and options.

## Schedules and heartbeats

A schedule runs on the host that owns its target. Use a cron expression with an optional
IANA time zone, or an interval in milliseconds. A schedule can queue a prompt for an
existing agent or start a fresh agent in an existing workspace.

```bash
paseo call schedule.create '{
  "name": "Daily review",
  "prompt": "Review the open work and report blockers.",
  "cadence": {"type": "cron", "expression": "0 9 * * 1-5", "timezone": "America/Los_Angeles"},
  "target": {"kind": "agent", "agent_id": "agt_example"}
}'
paseo call schedule.list
paseo call schedule.logs '{"id":"sch_example"}'
paseo call schedule.update '{"id":"sch_example","max_runs":10}'
paseo call schedule.run_once '{"id":"sch_example"}'
paseo call schedule.pause '{"id":"sch_example","paused":true}'
paseo call schedule.delete '{"id":"sch_example"}'
```

`schedule.run_once` runs now and counts toward `max_runs`; the cadence does not move.

Agents can create and stop their own heartbeat with the `heartbeat_create` and
`heartbeat_delete` MCP tools. Schedules skip slots missed while the daemon was down.
Run history keeps the latest 50 records per schedule.

## Skills

The daemon bundles skills that teach agents to drive Paseo over MCP (`paseo`, `paseo-advisor`, `paseo-committee`, `paseo-handoff`). Nothing is installed until you pick them:

```bash
paseo call skill.list
paseo call skill.select '{"mode":"all"}'     # or {"mode":"custom","skills":["paseo"]}
paseo call skill.uninstall
paseo call skill.add '{"url":"https://github.com/o/my-skill"}'   # optional "path" (a subdirectory), "name"
```

`skill.add` shallow-clones the repo into `[skills] source` (default `$PASEO_RS_HOME/skills`). Credentials in the URL never show up in errors, logs or the skill's default name. The skill needs a `SKILL.md`; a name that already exists is refused. With the `all` selection it is installed right away; otherwise add it to a custom `skill.select`.

Installed folders carry a `.paseo-rs-managed.json` manifest. Paseo only updates or removes files it wrote and leaves folders without a manifest alone. The selection is re-applied on every daemon start, which keeps installed skills current.

## Plugins

Plugins add usage sources (quota and balance reports) and agent providers. The built-in ones are on by default. Turn them all off with `[plugins] enabled = false`, or one with `[plugins.<id>] enabled = false`. An external plugin is a program that calls `paseo_plugin::serve`:

```toml
[plugins.my-quota]
command = "/opt/my-quota/bin/plugin"
args = []
env = { MY_QUOTA_REGION = "eu" }
```

```bash
paseo call plugin.list
paseo call plugin.disable '{"id":"my-quota"}'   # saved in the daemon's db, wins over config.toml
paseo call plugin.reload                         # after editing [plugins]
paseo call plugin.logs '{"id":"my-quota"}'       # its stderr, also in $PASEO_RS_HOME/logs/plugins/
paseo call usage.list '{"force":true}'
```

The daemon starts an external plugin on first use and stops it after 10 idle minutes. One that crashes or hangs is restarted with a growing delay; `plugin.list` shows why it failed.

## MCP

Agents reach the daemon at `/mcp` with their own token. The tools are the methods marked **mcp** in API.md, named with `_` for `.` (`agent_create`, `agent_get`, `agent_permissions`, `provider_list`, `agent_rename`, `agent_delete`, …); an agent sees only those its token may call. Every tool takes an optional `host` argument that routes the call to another cluster member; `host_list` lists them. `agent_wait` blocks at most 10 minutes per call.

## The existing Paseo app

The app in `packages/app` runs against this daemon with `APP_VARIANT=rust`. [app-adapter](app-adapter/README.md) stands in for `@getpaseo/client`: it owns the connection and maps the old client's calls. Every topic the app reads goes through the app's subscription store (`packages/app/src/subscriptions`), typed by `@paseo-rs/client`, and the v2 screens (fork, threads, checkpoints, pull requests, moving a workspace) live in `packages/app/src/rust-v2`. Connect with a token from `paseo token issue`. The adapter's README covers the setup and what is not supported.

To serve the web app from the daemon, export it with the adapter and point `[server] web_root` at the output:

```bash
npm ci && npm run build:app-deps             # repo root, once
cd packages/app
APP_VARIANT=rust EXPO_PUBLIC_LOCAL_DAEMON=localhost:6866 \
  npx expo export --platform web --output-dir /path/to/web/dist
paseo token issue --name browser --web       # open the URL with the host in EXPO_PUBLIC_LOCAL_DAEMON
```

`EXPO_PUBLIC_LOCAL_DAEMON` is baked into the bundle, so set it to the address the browser uses for the daemon. The login cookie belongs to the host in the URL, so open it with the same host as the bundle. `--web` prints `localhost` for a loopback listen address, which matches `localhost` in the bundle.

Files under `/_expo/static/` and hashed files under `/assets/` are served `immutable`; everything else is `no-cache`. Web files are gzipped for browsers that accept it, one compression at a time and only for plain paths (no `%` escapes, `//` or dot segments); content-hashed files up to 64 MB are compressed once and cached, others only up to 1 MB. A missing file under either directory is a 404. Any other unknown path gets `index.html`, for the app's routes.

### Desktop app (Paseo RS)

`npm run build:desktop:rs` (repo root) builds Paseo RS: the Electron app with this daemon in place of the TypeScript one. It builds `paseo` with `cargo build --release`, exports the renderer with the adapter, bundles the main process, and runs electron-builder with `packages/desktop/electron-builder.rs.yml`. Arguments go to electron-builder. On a Mac the default gives a dmg and zip in `packages/desktop/release-rs`; without a signing identity they are unsigned. `-- --linux dir` gives an unpacked Linux app. Release CI uses `PASEO_ET_TUNNEL_SDK_DIR` to patch the private SDK from a pinned checkout without changing `Cargo.lock`.

Paseo RS has the app ID `sh.paseo.rs` and its own Electron user data, so it installs next to Paseo. Signed release builds use Electron's updater feed from the `rs-update-feed` branch; local builds use the unsigned config and have no update feed. The Rust daemon has a separate signed self-update feed, enabled only when its release key and feed are configured. Paseo RS does not install a `paseo` CLI. The bundled binary is in `Paseo RS.app/Contents/Resources/bin/paseo`.

The app manages its daemon the way Paseo manages the TypeScript one, without launchd:

- It starts `paseo daemon run` detached, with state in `~/.paseo-rs` (`PASEO_RS_HOME` overrides it). The daemon's own log is `daemon.log`; output from before that log opens goes to `desktop-launch.log`.
- It issues a client token named `desktop` once and keeps it in `$PASEO_RS_HOME/desktop-token` (mode 0600). The renderer gets the token over IPC for the daemon's listen address and connects over TCP.
- It passes `--allow-origin paseo://app`, the renderer's origin. A daemon you start yourself rejects the app with 403 unless `[server] allowed_origins` lists `paseo://app`.
- It stops a daemon it started when you quit, unless Settings keeps the daemon running. Quitting runs `paseo daemon stop --kill-terminals`, so no shell outlives the app; an update or a version mismatch restarts the daemon and leaves terminals with the holder. A daemon it did not start (yours, or a service) is used as is and left running.

Local builds without an Apple Developer ID signing identity are unsigned, so Gatekeeper blocks the first launch. Open the app with right-click > Open, or run `xattr -dr com.apple.quarantine "/Applications/Paseo RS.app"`. The `Paseo RS Desktop Release` workflow signs and notarizes macOS artifacts when its Apple signing secrets are configured.

To run it from source, start the Expo dev server with `APP_VARIANT=rust`, then Electron from `packages/desktop` with `PASEO_DESKTOP_DAEMON=rust` and `PASEO_RS_BIN` set to a built `paseo`. The daemon also admits the dev server's origin (`EXPO_DEV_URL`, default `http://localhost:8081`) when the app is unpackaged.

## Development

```bash
cargo build --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p paseo-daemon                   # includes the end-to-end test (tests/e2e.rs)
```

While you edit, build only what you need. Name the test target, and check the crates in one command so that they share one build of `paseo-core`:

```bash
cargo check -p paseo-agents -p paseo-daemon             # one build of the shared crates, not two
cargo test -p paseo-daemon --lib <filter>               # skips linking the integration tests
cargo test -p paseo-agents --test lifecycle <filter>    # builds one integration test, not all three
```

Before you land, run every target your change affects.

Run tests one package at a time. Tests use temp homes and port 0, so they never touch a running daemon.

Cargo starts every test through `scripts/test-env.sh`, which takes out the jj and git guards and the shell startup files that Paseo adds to an agent's shell. A test binary you start by hand from an agent skips this and fails on `git` and `zsh`; run it as `scripts/test-env.sh <binary>`.

On macOS, tests that wait for a file change depend on `fseventsd`. When several of them report `deadline has elapsed`, check that process: with a backlog it delivers events many seconds late.

### Generated TypeScript client

`client-ts/` (`@paseo-rs/client`) is the typed TypeScript client. Its `src/generated/` is written by `paseo-codegen` from the method registry and its `schemars` schemas: `types.ts` holds every params, result, snapshot and delta type, and `api.ts` maps each method and topic name to them (`Methods`, `Topics`) plus their permission and doc. `src/client.ts` (hand-written) speaks the D1 protocol over a minimal `Transport` with typed `call()` and `subscribe()`. Internal methods are left out.

Regenerate after adding or changing a method, topic or any type they use, and commit the result:

```bash
cargo run -q -p paseo-codegen -- ts           # write client-ts/src/generated
cargo run -q -p paseo-codegen -- ts --check   # exit 1 if the checked-in files are stale
cargo test -p paseo-codegen                   # the same check, as a test
npx tsc --noEmit -p client-ts                 # type-check the package
```

To give a topic typed events, call `reg.topic_events::<Snapshot, Delta>("name")` right after `reg.topic(...)`; topics without it get `unknown` and are listed when you run the generator. Two different Rust types with the same name become `Name` and `Name2`; the generator warns, and renaming one in Rust fixes it.

### Benchmarks

`crates/bench` drives a real `paseo daemon run` (temp home, random port) over the WebSocket client and prints a JSON report per scenario. It uses `paseo-bench-acp`, a scripted ACP agent, so no provider or key is needed.

```bash
cargo build --release -p paseo-daemon -p paseo-bench
target/release/paseo-bench [--out report.json] all   # idle throughput echo fanout agent-stream resume churn
target/release/paseo-bench codec-mem                 # zstd encoder memory; not part of `all`
```

`--paseo` and `--acp` point at other binaries (default: next to `paseo-bench`). The `BENCH_*` env vars that scale each scenario are listed at the top of `crates/bench/src/bin/paseo-bench.rs`.
