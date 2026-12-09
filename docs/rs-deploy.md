# Deploying the Rust daemon

Every host switches Paseo RS to a new build the same way: `paseo daemon upgrade <binary or .app>`. The daemon does the rest. A build that does not prove itself in a five-minute trial is dropped and the old one serves again. Agents keep working either way. The code is in `rust/crates/daemon/src/upgrade/`.

Builds from `fork/main` deploy automatically on a timer; see [rs-ci.md](rs-ci.md). This page covers one upgrade.

## Deploy

| Host           | Command                                                                                        |
| -------------- | ---------------------------------------------------------------------------------------------- |
| Linux, systemd | `paseo-rs-deploy [commit]` (`rust/scripts/paseo-rs-deploy-linux`, installed in `~/.local/bin`) |
| macOS, launchd | `paseo-rs-deploy-mac [commit \| path/to/Paseo RS.app]` (`rust/scripts/paseo-rs-deploy-mac`)    |
| Anything else  | `paseo daemon upgrade /path/to/new/paseo --label <0.1.0-revision>`                             |

The wrappers build the commit (default `fork/main`), start the upgrade and return. A detached follower waits for the verdict and does what the daemon cannot do. On Linux it swaps the web app into `$PASEO_RS_HOME/web`. On macOS it restarts the Electron app so it runs the new bundle. Both log to `$PASEO_RS_HOME/deploy.log`.

Do not wait for the verdict from inside an agent's turn. The drain waits for running turns, so a turn blocked on `daemon upgrade --wait` holds the upgrade until the drain cap. The wrappers return right after the start for this reason.

Once the daemon accepts an upgrade, it owns the attempt. You can close the CLI or stop waiting while the trial continues. Follow an attempt with `paseo daemon upgrades [--wait <attempt>]` or `paseo daemon status`. `daemon.status` reports `build`, `previous_build` and `last_upgrade` for the app.

The first deploy of a build that has `daemon upgrade` has to go through the old path, because the running daemon does not know the method. The Linux wrapper falls back to `paseo-rs-deploy.legacy` by itself.

## How an upgrade runs

| Step      | What happens                                                                                                                                                                                                                                                                                                                                                                                                                                | A failure                                    |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------- |
| Preflight | The candidate runs `daemon run --sandbox` on an empty home, then on a copy of the database, and must answer the app's list calls and run a terminal with a clean log.                                                                                                                                                                                                                                                                       | `preflight_failed`. Nothing changed.         |
| Drain     | No turn starts. Prompts queue, persisted. Running turns finish, up to `drain_secs` (60 s), after which they are interrupted and the next daemon resumes them.                                                                                                                                                                                                                                                                               | None; the drain always ends.                 |
| Handover  | The old daemon stops serving as on SIGTERM but keeps its process and sockets. It snapshots `paseo.db`, starts the candidate and passes it the listening sockets.                                                                                                                                                                                                                                                                            | `fail` if the candidate does not start.      |
| Trial     | The candidate owns the home and serves for `trial_secs` (60 s) while it checks itself. The standby records peer reachability before handover; only those peers must be reachable at trial end. Previously unreachable peers are logged and recorded as skipped. A verdict waits for the canary to answer, so it can come later than 60 s (up to `canary_timeout_secs`). The old process stands by and kills it if no verdict comes in time. | `fail`; the candidate drains and hands back. |
| Pass      | The standby installs the candidate at the stable path and goes away.                                                                                                                                                                                                                                                                                                                                                                        |                                              |

The trial fails at the first of:

- `daemon.status` failing over the local socket or the WebSocket (with a short-lived token), or `/health` failing over HTTP;
- an `agent.error` event, which covers a turn ending in an error and a session that does not resume;
- an ERROR event or a panic anywhere in the candidate's log;
- the canary: a new agent (`canary_provider`, Haiku by default) is told to run a `printf` of a product and reply with the output. Its answer must match. The command's output is not in the prompt, so an agent that echoes fails. The trial allows any permission the canary asks for;
- a cluster host that was reachable before the handover and is not reachable again at the end. Hosts already unreachable before the switch are skipped with reason `not_reachable_before_switch` and do not fail the trial.

A failed candidate's sha256 is skipped from then on. `--force` (`force` in the RPC) tries it again.

With `[holder] enabled` on a home not yet cut over, the upgrade also cuts the home over to the agent session holder: checks before the drain, the cutover between the drain and the candidate's start. On a home already cut over, both binaries must attach to the running holder before the drain. See [turning the holder on](agent-session-holder.md#turning-it-on).

## Two daemons, one home

Two daemons cannot run side by side on one home. The pid file, SQLite's single writer, the local socket, the pty-holder sockets and ports 7767 and 2022 all belong to one daemon. So the old daemon does not keep serving during the trial. It stays alive as a standby that serves nothing. It has released the pid file and closed its database, and it holds only the listening sockets.

**Sockets.** `daemon run` binds the TCP listeners and `paseo.sock` once per process (`src/listeners.rs`), and every run serves on clones. The standby sends them to the candidate over the control socket (`SCM_RIGHTS`) and keeps its own copies. While neither process accepts, the kernel queues connections in the backlog. Clients see their connection close and reconnect, never a refused port. After a handback the standby serves on the same sockets. The ET listener (2022) belongs to the cluster crate's ET server, so it closes and the candidate binds it again; ET clients reconnect.

**Terminals.** Terminals live in the pty-holder, which outlives every daemon, so the candidate reattaches to them as after a restart.

**Database.** The candidate may migrate the database past what the old binary reads, and a newer schema is never opened by an older build. On a fail the standby checks `Db::check_readable` with its own migration lists. If the database is still readable it keeps it, with everything written during the trial. If not, it moves the database to `upgrade/<attempt>.failed.db` and restores the snapshot taken at the handover. Writes made during the trial are then lost from Paseo's database (`db_restored` in the record). The providers keep their own sessions.

## Service managers and the anchor

systemd and launchd watch the pid they started. The candidate is a child of the standby, so on a pass the standby cannot exit. systemd would count the service as stopped, and launchd would start a second daemon. The standby execs `paseo daemon anchor` from the newly installed binary instead, keeping its pid. The anchor follows whichever process holds the pid file and forwards SIGTERM to it. It exits when that process exits: status 0 after a clean stop (the daemon writes `daemon.exit`), 1 otherwise. `Restart=on-failure`, `KeepAlive`, `systemctl stop` and `launchctl kickstart -k` behave as before. A standby that was itself a candidate (`--child`) exits on a pass, and the anchor moves on to the new owner. The candidate then belongs to init, as the pty-holder does.

The unit and the plist keep pointing at the stable path, which only a pass replaces. A reboot or crash during the trial therefore starts the old binary. At a normal start, a daemon that finds an unfinished attempt in the history restores the snapshot if needed and marks the attempt `aborted` (`recover_interrupted`).

**Install.** Stage macOS bundles on the same volume as `/Applications` so the standby can atomically exchange the staged and installed directories. A bundle rollback exchanges the stable and `.previous` paths directly, retaining both builds. The standby verifies the SHA-256 of the binary at the stable path before recording a pass. Renaming a running Electron app's bundle leaves the app on the old code until it restarts, which is why the macOS follower restarts it.

## The sandbox

`daemon run --sandbox` is the preflight mode. macOS has no PID or network namespace like the `unshare` the old bakery preflight used, so the daemon itself turns off everything that reaches outside its home: agent resume and adapter reaping (a copied database names live pids), catalog probes, schedules, heartbeats, notifications, cluster dialing, ET, forge polling and agent hooks. The database copy also has its agents, terminals, schedules, heartbeats and cluster rows deleted.

## Config

```toml
[upgrade]
trial_secs = 60             # how long the candidate serves before its verdict
drain_secs = 60             # cap on waiting for running turns
canary = true
canary_provider = "claude"
# canary_model = "haiku"    # default for claude; other providers use their default
canary_timeout_secs = 180
health_every_secs = 15
```

A build from before this feature rejects an `[upgrade]` section as an unknown key. Add it only after every binary that may start on the host has the feature.

## Testing

`cargo test -p paseo-daemon --test upgrade` runs real `paseo` processes on a temp home through a pass and a fail. The canary is the scripted ACP agent; `$FAKE_ACP_LIE` makes it answer wrong. The unit tests in `src/upgrade/` cover the socket hand-off, install, history, handback and the post-reboot recovery.
