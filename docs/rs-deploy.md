# Deploying the Rust daemon

Every host switches Paseo RS to a new build the same way: `paseo daemon upgrade <binary or .app>`. The daemon does the rest. A build that does not prove itself in a five-minute trial is dropped and the old one serves again. Agents keep working either way. The code is in `rust/crates/daemon/src/upgrade/`.

Builds from `fork/main` deploy automatically on a timer; see [rs-ci.md](rs-ci.md). This page covers one upgrade.

## Deploy

| Host           | Command                                                                                        |
| -------------- | ---------------------------------------------------------------------------------------------- |
| Linux, systemd | `paseo-rs-deploy [commit]` (`rust/scripts/paseo-rs-deploy-linux`, installed in `~/.local/bin`) |
| macOS, launchd | `paseo-rs-deploy-mac [commit \| path/to/Paseo RS.app]` (`rust/scripts/paseo-rs-deploy-mac`)    |
| Anything else  | `paseo daemon upgrade /path/to/new/paseo --label <YYMMDDHHMM-revision>`                        |

The wrappers build the commit (default `fork/main`), start the upgrade and return. A detached follower waits for the verdict and does what the daemon cannot do. On Linux it swaps the web app into `$PASEO_RS_HOME/web`. On macOS it restarts the Electron app so it runs the new bundle. Both log to `$PASEO_RS_HOME/deploy.log`.

Do not wait for the verdict from inside an agent's turn. The drain waits for running turns, so a turn blocked on `daemon upgrade --wait` holds the upgrade until the drain cap. The wrappers return right after the start for this reason.

Once the daemon accepts an upgrade, it owns the attempt. You can close the CLI or stop waiting while the trial continues. Follow an attempt with `paseo daemon upgrades [--wait <attempt>]` or `paseo daemon status`. `daemon.status` reports `build`, `previous_build` and `last_upgrade` for the app. Its agent and workspace counts are the last ones it saw, so status answers while those lists wait behind startup recovery on a loaded host. The CLI names the attempt it starts, so when its connection drops while the daemon stages a large candidate, it follows that attempt in the local history instead of failing.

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
- an `agent.error` event, which covers a turn ending in an error and a session that does not resume. Two are ignored: the canary's own agents, which the canary judges, and errors whose provider cannot run turns now (`provider_unavailable`; see below);
- an ERROR event or a panic anywhere in the candidate's log;
- the canary: a new agent of the first of `canary_providers` (Haiku for Claude) is told to run a `printf` of a product and reply with the output. Its answer must match. The command's output is not in the prompt, so an agent that echoes fails. The trial allows any permission the canary asks for. When the provider cannot run turns now, the next provider in the list gets the canary; see [Provider outages](#provider-outages);
- a cluster host that was reachable before the handover and is not reachable again at the end. Hosts already unreachable before the switch are skipped with reason `not_reachable_before_switch` and do not fail the trial.

A failed candidate's sha256 is skipped from then on. `--force` (`force` in the RPC) tries it again.

### Provider outages

A provider with no quota, a signed-out account or a rate limit says nothing about the build, so it does not fail the trial. The daemon recognises it only from the adapter's structured error codes, never from the message text:

| Adapter                         | Code                                                                                                                                                                    | `provider_unavailable`              |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------- |
| Any ACP agent                   | the `authRequired` error (-32000)                                                                                                                                       | `auth`                              |
| claude-agent-acp                | `data.errorKind`: `rate_limit`; `billing_error`; `authentication_failed`, `oauth_org_not_allowed`, `account_on_hold`, `verification_required`, `cloud_credential_error` | `rate_limit`; `usage_limit`; `auth` |
| codex-acp, native Codex adapter | `data.codexErrorInfo`: `usageLimitExceeded`; `unauthorized` or `httpStatusCode` 401; `httpStatusCode` 429                                                               | `usage_limit`; `auth`; `rate_limit` |

The turn's `error` timeline item and its `agent.error` event carry the kind as `provider_unavailable`. Anything else, `overloaded` and server errors included, still fails the trial.

When a canary provider is unavailable, the next one in `canary_providers` runs, each with up to `canary_timeout_secs`. When none can run a turn, the candidate hands back as for a fail, and the record has `inconclusive: true` with reason `canary inconclusive: no canary provider could run a turn (<provider>: <kind> …)`. That build's sha256 is not skipped, and `paseo daemon upgrades` shows `Fail (inconclusive)`. CI treats it as neither a pass nor a failure ([rs-ci.md](rs-ci.md)). The standby records the flag, so the first deploy of a build with this feature, over a standby without it, still records a plain `fail`.

With `[holder] enabled`, an upgrade of a home not yet cut over also moves its agents to the agent session holder, and every upgrade of a home already cut over checks that both binaries attach to the running holder, or replaces the holder when the candidate speaks another holder protocol. See [Turning on the agent session holder](#turning-on-the-agent-session-holder) and [Holder protocol bumps](#holder-protocol-bumps).

## Two daemons, one home

Two daemons cannot run side by side on one home. The pid file, SQLite's single writer, the local socket, the pty-holder sockets and ports 6866 and 2022 all belong to one daemon. So the old daemon does not keep serving during the trial. It stays alive as a standby that serves nothing. It has released the pid file and closed its database, and it holds only the listening sockets.

**Sockets.** `daemon run` binds the TCP listeners and `paseo.sock` once per process (`src/listeners.rs`), and every run serves on clones. The standby sends them to the candidate over the control socket (`SCM_RIGHTS`) and keeps its own copies. While neither process accepts, the kernel queues connections in the backlog. Clients see their connection close and reconnect, never a refused port. After a handback the standby serves on the same sockets. The ET listener (2022) belongs to the cluster crate's ET server, so it closes and the candidate binds it again; ET clients reconnect.

**Terminals.** Terminals live in the pty-holder, which outlives every daemon, so the candidate reattaches to them as after a restart.

**Database.** The candidate may migrate the database past what the old binary reads, and a newer schema is never opened by an older build. On a fail the standby checks `Db::check_readable` with its own migration lists. If the database is still readable it keeps it, with everything written during the trial. If not, it moves the database to `upgrade/<attempt>.failed.db` and restores the snapshot taken at the handover. Writes made during the trial are then lost from Paseo's database (`db_restored` in the record). The providers keep their own sessions.

## Service managers and the anchor

systemd and launchd watch the pid they started. The candidate is a child of the standby, so on a pass the standby cannot exit. systemd would count the service as stopped, and launchd would start a second daemon. The standby execs `paseo daemon anchor` from the newly installed binary instead, keeping its pid. The anchor follows whichever process holds the pid file and forwards SIGTERM to it. It exits when that process exits: status 0 after a clean stop (the daemon writes `daemon.exit`), 1 otherwise. `Restart=on-failure`, `KeepAlive`, `systemctl stop` and `launchctl kickstart -k` behave as before. A standby that was itself a candidate (`--child`) exits on a pass, and the anchor moves on to the new owner. The candidate then belongs to init, as the pty-holder does.

The unit and the plist keep pointing at the stable path, which only a pass replaces. A reboot or crash during the trial therefore starts the old binary. At a normal start, a daemon that finds an unfinished attempt in the history restores the snapshot if needed and marks the attempt `aborted` (`recover_interrupted`).

**Install.** Stage macOS bundles on the same volume as `/Applications` so the standby can atomically exchange the staged and installed directories. The Mac wrapper stages with APFS copy-on-write and uses `ditto` across volumes, on unsupported filesystems or for set-ID files. Check `deploy.log` for the staging method. Run `bash rust/scripts/test-mac-deploy-staging.sh` on an APFS volume to verify metadata and write isolation. Linux requests reflinks for the web cache and staged web tree. Bakery builds its daemon on a different Btrfs filesystem from the install path, so that binary crosses volumes by copy.

A bundle rollback exchanges the stable and `.previous` paths directly, retaining both builds. The standby verifies the SHA-256 of the binary at the stable path before recording a pass. Renaming a running Electron app's bundle leaves the app on the old code until it restarts, which is why the macOS follower restarts it.

## The sandbox

`daemon run --sandbox` is the preflight mode. macOS has no PID or network namespace like the `unshare` the old bakery preflight used, so the daemon itself turns off everything that reaches outside its home: agent resume and adapter reaping (a copied database names live pids), catalog probes, schedules, heartbeats, notifications, cluster dialing, ET, forge polling and agent hooks. The database copy also has its agents, terminals, schedules, heartbeats and cluster rows deleted.

## Turning on the agent session holder

The [agent session holder](agent-session-holder.md) runs a home's agents in a process that outlives daemon upgrades. A home moves to it once, during an ordinary upgrade, and never moves back. Turn it on in this order.

1. **Deploy a holder-capable build with the holder off.** Deploy as usual, with no `[holder]` section. The build runs the agents in process, as the one before it did. A holder-capable build answers `paseo daemon holder-capable`.
2. **Turn the canary off and let one deploy pass.** Add `canary = false` to `[upgrade]` in `$PASEO_RS_HOME/config.toml`, and nothing else yet. The canary creates an agent, which the trial cannot do through the holder. A daemon reads `[upgrade]` when it starts, so the running daemon keeps the canary on until a deploy replaces it. With the canary on, `paseo daemon upgrade` refuses to start on a home that cuts over or is cut over, before it records an attempt. This deploy also makes the rollback target `.previous` holder-capable. Every binary that may start on the host needs that before step 4: a build from before `[holder]` refuses the whole `config.toml` because of the unknown key, and that includes the installed CLI the deploy wrapper runs.
3. **Check the home.** Run `paseo daemon holder-cutover --check` while the daemon runs. It changes nothing. It prints `holder-cutover check: ok`, or fails with the first thing the holder cannot carry yet; see [If the check refuses](#if-the-check-refuses).
4. **Turn the holder on.** Add to `config.toml`:

   ```toml
   [holder]
   enabled = true
   ```

   Upgrades and daemon starts read `[holder]` from `config.toml` on disk, so leave the daemon running. Until the home is cut over, a daemon runs its agents in process whatever `enabled` says.

5. **Deploy the next build.** The next ordinary `paseo daemon upgrade`, such as the CI deploy, cuts the home over. Before the drain it runs the check again and runs `paseo daemon holder-capable` from the candidate, which must report the running build's holder protocol and `enabled true`. Either refusal ends the attempt as `preflight_failed` with reason `agent holder cutover: …`, and nothing changes. `skip_preflight` does not skip them. After the drain, the standby:
   - takes the pid lock and checks the home again, including provider processes the old daemon left running;
   - saves a copy of `paseo.db` to `agent-runtime/legacy-<ms>.db`, copies the agent tables into `agent-runtime/paseo.db` and verifies their row counts;
   - publishes the ownership marker `agent-store.owner`;
   - starts the holder from its own binary (`paseo daemon holder-run`, logging to `agent-runtime/holder.log`), then starts the candidate, which attaches to it.

   The trial record's reason reads `cut over to the agent session holder (legacy snapshot …)`. The trial and the verdict run as for any other upgrade.

### Rollback and handback

- **A cutover that fails before the marker** ends the attempt as `fail` with `agent holder cutover: …`. The standby serves the home in process, as before.
- **After the marker,** a failed trial hands back the binary, not the storage. The standby serves again attached to the same holder. A restored `paseo.db` (`db_restored`) leaves the agents alone: they live in the holder's store.
- **A holder that did not start** leaves the standby unable to serve. It exits with the `paseo daemon holder-status` diagnosis, and the service's next start starts the holder.
- **`paseo daemon upgrade --rollback`** never cuts a home over. On a home that is cut over, every candidate, a rollback included, must attach to the running holder or be a [holder protocol bump](#holder-protocol-bumps): before the drain, the running daemon and the candidate both probe it, and a build that can do neither fails with `preflight_failed` (`agent holder: the candidate cannot attach`).
- **There is no way back to in-process agents.** A cut-over home with `enabled` off refuses to start, because the agent rows in `paseo.db` are stale. Keep the marker.

A failed or refused attempt skips that build's sha256 from then on, as for any upgrade; retry it with `--force`. CI counts `preflight_failed` as a failed deploy, so three refusals in a row pause the host's deploys ([rs-ci.md](rs-ci.md)).

### Holder protocol bumps

A candidate that speaks another holder protocol than the running holder cannot attach to it, so the upgrade replaces the holder too.

Bump `PROTOCOL` in `rust/crates/agents/src/runtime/holder.rs` whenever a daemon of the new build cannot run beside a holder of the old one: a changed message, or a method or topic the daemon now needs the holder to serve (the agent interface, `agent_api::METHODS` and `TOPICS`, which a test pins to the protocol). A change to what the holder does, with the same interface, ships as a [refresh](#holder-refreshes) instead. Without the bump the candidate attaches to the old holder, refuses to start (`this daemon does not serve the agent interface: [...] missing`), and the attempt fails after its drain. Upgrade test `holder_upgrades_from_the_previous_build` deploys this build onto a holder home that the build in `$PASEO_UPGRADE_FROM` cut over; run it with the installed binary before a change to the holder lands. Before the drain, when the candidate's `holder-probe` fails, the running daemon runs the candidate's `paseo daemon holder-capable`. If it reports another protocol and `enabled true`, the attempt is a bump and its records carry `holder_bump: {from, to}`. Any other probe failure stays `preflight_failed`. After the drain, the standby:

- stops the holder with `holder-stop`, waiting up to `drain_secs` for active turns and retrying while an approval is pending. If the holder still refuses, the standby sends SIGTERM, the holder's clean stop, which interrupts what still runs;
- snapshots the agent store to `upgrade/<attempt>.agents.db`;
- starts the holder from the candidate binary on the same store, then starts the candidate. The new holder's startup recovers the agents as after a restart: an interrupted turn ends as interrupted (or resumes with `[agents] resume_on_startup`), and queued prompts run.

The trial record's reason reads `agent holder protocol <from> to <to>: the old holder …`. Nothing serves while the old holder stops, so a bump can add up to `drain_secs` of downtime.

On a pass the candidate's holder stays. On a fail or a stop, the standby stops the candidate's holder the same way, through the candidate's `holder-stop`. If its own build no longer reads the agent store, it moves the store to `upgrade/<attempt>.failed.agents.db` and restores the snapshot (`agent_store_restored`). It then starts its own holder and serves again. A daemon that starts after a standby died mid-bump stops a holder of another protocol with SIGTERM and restores the store the same way before it starts its holder. A `--rollback` across a protocol change is a bump the other way. A cutover still needs a candidate with the running build's protocol.

### Holder refreshes

A change to holder code alone needs no bump. The holder reports its build in `HelloAck.build`: the holder code id, `holder-` and 16 hex digits of a hash of the code the holder process runs (`rust/crates/daemon/src/holder_code.rs`, computed by the daemon's `build.rs`). The id covers the source of the crates `holder_owner.rs` calls into and their workspace dependencies (agents, core, protocol, jj, plugin, plugins, skills, speech-local and workspaces today, read from the `Cargo.toml` files, without each crate's `tests`), `holder_owner.rs`, the daemon's `Cargo.toml`, the workspace `Cargo.toml` and `Cargo.lock`, and the daemon's features. A deploy that changes none of them, such as a docs, CI-script or app change, keeps the holder at once without asking about busy agents (`agent holder kept: same holder code` in `daemon.log`). When the holder starts running code from a new crate, add it to `ROOTS` there; the unit test `covers_the_holder_crates` checks the resolved crates. Holders built before the id report the `--version` label (older ones nothing), so the first deploy onto one counts as another build.

When the candidate attaches but its `paseo daemon holder-build` names another build, preflight asks the holder every second about active turns, pending approvals, background tasks and running subagents. An idle parent can still have work in its provider process. Older holders report only agent status and task counts, so check for running subagents before the first refresh. Once none is, it sets `holder_refresh: {from, to}`. The old daemon serves while preflight waits, so turns finish and approvals get answered. After `[upgrade] refresh_wait_secs` (120) of busy agents it gives up, and the deploy goes on as a plain attach that keeps the holder (`agent holder kept: another build, but agents stayed busy` in `daemon.log`). After the drain the standby asks the holder to stop once, with no wait:

- an idle holder stops, and the standby snapshots the store and starts the candidate's holder as for a bump. The trial reason reads `agent holder build <from> to <to>: the old holder stopped idle; …`;
- a holder that refuses, because a turn started between preflight and drain, keeps serving. The standby clears `holder_refresh`, the candidate attaches to it, and the trial reason reads `agent holder build <from> kept, not <to>: …`.

Before it stops a holder for a refresh, and before the later replacement below, the daemon runs `quick_check` on the store while the old holder still serves. The new holder repeats the check with the daemon down, and an uncached read of a 500 MB store on a slow disk takes over a minute. A store that fails the check keeps its holder.

A refresh never interrupts a turn and never sends SIGTERM. A kept holder from a build that ran Claude in a TypeScript worker keeps its worker sessions and starts new Claude sessions on that worker until it is replaced. If the trial fails or stops, the standby switches back to its own holder only when the refreshed holder can stop gracefully. A turn or approval that started during the trial stays on the compatible holder. After an interrupted refresh the next daemon attaches to that same holder. Upgrade test `holder_fixture_refreshes_an_idle_holder` covers an idle holder, a wait that ends idle, the same holder code with a turn running, a wait that runs out, and a turn that starts after preflight. `holder_fixture_refresh_hands_back_busy` checks the approval and queued prompt after a failed trial.

When a deploy keeps a holder of another build, the new daemon replaces it later. Once the trial has its verdict and every agent has been idle for `refresh_idle_secs` (60), the daemon stops the holder with no wait and starts its own, as `daemon.holder.restart` does. Clients reconnect; terminals keep running. A holder that refuses, because a turn started, is tried again after the next idle minute. The daemon replaces the holder once per build: if the new holder still reports another build, such as after the binary on disk changed, it logs that and leaves it. It also leaves a holder whose store it cannot read. The `upgrade.stale_holder` row in the `kv` table keeps the holder's age across deploys.

To see a pending replacement, open the host's Daemon settings in the app. The Agent holder row shows when the wait began and which agents it waits for. It reads `update` from `daemon.holder.status`: `current`, `pending`, or `kept` when the daemon won't replace the holder on its own (a newer store, a failed store check, or a restart for this build that left another build running).

After `refresh_alert_secs` (4 hours) on the same old holder, the daemon alerts once, naming the provider and workspace of each busy agent. It never forces a restart. With the daemon's notifications off, it writes the alert to `upgrade/old-holder-alert`, and the next CI run posts it to the [CI topic](rs-ci.md#the-loop) and deletes the file. Upgrade test `holder_fixture_replaces_an_old_holder_once_idle` covers the switch, the single alert, the single try and the file.

### Recovering the holder

`paseo daemon holder-status` reads the home without changing it, also while the daemon is down. It prints a `holder-status {…}` JSON line, then the state, whether a daemon start can be tried now (`safe`, `wait` or `manual`), what it found and what to do next.

| State                              | What to do                                                                                                                                                                                       |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `serving`                          | Start the daemon; it attaches.                                                                                                                                                                   |
| `starting`                         | Check again in a few seconds. If it stays, stop the holder's pid with SIGTERM, wait for it to exit and check again.                                                                              |
| `stopped`                          | Start the daemon. It starts a holder on the same store, which first stops the adapters the last one recorded. While an upgrade is unfinished, let it finish.                                     |
| `unreachable`                      | Check again. If it still does not answer, stop its pid with SIGTERM (or SIGCONT a stopped one), wait for it to exit and check again.                                                             |
| `died`                             | The last holder exited without a clean stop and left `agent-holder/`. Start the daemon: the new holder takes the owner lock, clears the stale endpoint and stops the adapters the dead one left. |
| `conflict`                         | Find out what the named pid is before anything else.                                                                                                                                             |
| `marker_invalid`, `store_unusable` | Recover `agent-store.owner` or `agent-runtime/paseo.db`. No daemon starts until then.                                                                                                            |

No daemon starts a second holder beside one that may still run providers, and none removes the marker.

The holder outlives the service: the systemd unit `paseo daemon install` writes has `KillMode=process` and its launchd plist `AbandonProcessGroup`, so stopping the service stops only the daemon. To stop the holder, stop the service first, then run `paseo daemon holder-stop`. It talks to the holder's own endpoint without the daemon and without taking the controller lease, and refuses an endpoint that does not own the marked store. It stops only an idle holder: queued prompts stay in the store, providers stop, and it prints `agent holder stopped` once the holder has released its endpoint and owner lock. The holder refuses to stop and names the agents with active turns, pending approvals, background tasks or running subagents. `--wait <dur>` (`90`, `90s`, `2m`; up to 5 minutes) pauses new prompts and queued dispatch while active work finishes, then leaves the holder serving if they have not. It never answers an approval or kills a provider. The service's next start starts a holder from the installed binary. Until then, a holder keeps the binary it started from across upgrades, except for a [holder protocol bump](#holder-protocol-bumps), which replaces it.

For a running RS host, open **Settings → Hosts → [host] → Daemon → Danger Zone → Restart agent holder**. The action waits up to two minutes for busy agents using the same graceful stop. The daemon keeps its listeners, rebuilds its front with the replacement holder, and the app reconnects. To request the same operation from the CLI, run `paseo daemon holder-restart --wait 2m`. The command verifies the new holder before reporting success. Checking **Force** in the confirmation, or passing `--force` instead of `--wait`, sends SIGTERM to the verified holder process. This interrupts active turns, pending approvals and background work.

### If the check refuses

The check and the cutover refuse with the first fence the home fails. Fix it, run `paseo daemon holder-cutover --check` again, and deploy once it passes.

| Refusal                                                                                              | Fix                                                                                                                                                |
| ---------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `N live agent(s) use a provider other than Codex, Claude Code, Antigravity or a custom ACP provider` | Their provider is no longer in the config. Archive them. Archived agents do not count.                                                             |
| `N … row(s) need a build with <feature>`                                                             | Deploy a build with that feature. Default builds have them all.                                                                                    |
| `an agent holder owns or published an endpoint for this home`                                        | Run `paseo daemon holder-status`.                                                                                                                  |
| `… is already cut over`                                                                              | Nothing to do: upgrades attach to the running holder.                                                                                              |
| `the candidate cannot run this home with the agent session holder`                                   | The candidate lacks holder support, reads `enabled` as off, or speaks another holder protocol than the running build. Deploy a build that matches. |
| `provider processes [...] from the legacy daemon still run`                                          | The cutover found them after the drain, and the attempt failed. Stop those processes and deploy again (`--force` for the same build).              |

## Config

```toml
[upgrade]
trial_secs = 60             # how long the candidate serves before its verdict
drain_secs = 60             # cap on waiting for running turns
canary = true
canary_providers = ["claude", "codex"]  # in order; the next runs when one cannot run turns now
# canary_model = "haiku"    # the first provider's model; default haiku for claude, else the provider's default
canary_timeout_secs = 180
health_every_secs = 15
refresh_wait_secs = 120     # how long preflight waits for idle agents to replace a holder of another build
refresh_idle_secs = 60      # after a deploy kept the holder: idle time before the daemon replaces it
refresh_alert_secs = 14400  # alert once when the old holder still runs after this long
```

```toml
[holder]
enabled = false             # see "Turning on the agent session holder"
```

A build from before this feature rejects an `[upgrade]` or `[holder]` section as an unknown key. Add it only after every binary that may start on the host has the feature. The same holds for `canary_providers`: until every binary on the host, `.previous` included, reads it, keep the single `canary_provider = "claude"`, which builds with the list still read. Set a `refresh_*` key only once every binary on the host reads it; the defaults need no key.

## Testing

`cargo test -p paseo-daemon --test upgrade` runs real `paseo` processes on a temp home through a pass and a fail. The canary is the scripted ACP agent; `$FAKE_ACP_LIE` makes it answer wrong. `$FAKE_ACP_ERROR_KIND` and the fake Codex's `$FAKE_CODEX_USAGE_LIMIT` make a provider unavailable, for the canary fallback and the inconclusive trial. The unit tests in `src/upgrade/` cover the socket hand-off, install, history, handback and the post-reboot recovery.
