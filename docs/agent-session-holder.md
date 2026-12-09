# Agent session holder

Keep the existing Paseo RS agent runtime alive across host daemon restarts and upgrades. A running turn keeps its provider connection, agent and session IDs, timeline, pending approvals, and queued prompts. The replacement daemon reconnects to that runtime. The first rollout targets native Codex during planned daemon upgrades.

The holder is the process that runs the agent runtime. First extract the runtime behind an in-process interface and preserve its behavior. Then run that same implementation in a long-lived process outside the daemon's process tree. Use the [terminal worker](terminal-worker.md) as the process isolation and lifecycle precedent.

## Ownership

| Owner         | State and responsibilities                                                                                                                                                                                            |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Agent runtime | Agent lifecycle, provider adapters and child processes, turns, prompt queues, pending provider requests, agent records, and the canonical timeline. Use the existing runtime and reducers for these responsibilities. |
| Host daemon   | Client API and subscriptions, authentication and authorization, workspace and project lifecycle, cluster routing, and host-owned services such as terminal and plugin access.                                         |
| Provider      | Provider-owned conversation history and external work it has already started.                                                                                                                                         |

Use one owner for each agent and its records. The agent process owns scheduling even when the daemon is absent. Provider-local work can continue. Host tool requests retain their original caller and scope. Approval and host tool requests wait for a connected, authorized controller or fail under the provider's existing cancellation and timeout behavior. An in-flight host tool call can lose its response when the daemon exits. Recover it through an existing durable result or an idempotent retry. Surface uncertainty for a call whose side effects cannot be verified.

The host daemon validates workspace placement, provider profile, and caller authority before authorizing a launch with scoped inputs. The agent runtime receives stable workspace and agent IDs and uses the approved provider credentials and environment for that launch. Keep secrets out of endpoint records, projections, and logs. The daemon retains authority over host plugins and workspace operations. Preserve actor attribution, permission checks, and archive and provider-switch semantics across the interface.

## Interface and reconnect

Define the boundary at existing agent operations such as start, submit, answer, cancel, and archive, plus reads and subscriptions for agent state and timeline. RPC handlers and in-process callers use the same interface. Keep the public client protocol and behavior compatible. [Protocol compatibility](protocol-compatibility.md) and [timeline sync](timeline-sync.md) govern the app-facing contract.

The daemon forwards every agent method and topic it has no route of its own for into the runtime's registry, for the caller it authenticated, on a connection tied to the controller lease. The in-process handlers then apply their own permission, scope, and lineage checks, and a wait or subscription never holds the command connection. The workspace scope rule spans both processes: the daemon asks the runtime whether an agent owns a workspace through a descendant, and the runtime reads which agent created a workspace from the host database. Handlers that call host methods, such as workspace autoname and rewind's file restore, have no route back to the daemon yet.

Use an authenticated local connection scoped to the Paseo home, with a private endpoint record and a single controller lease. A new lease fences stale daemon commands. Keep provider credentials out of the connection record. A lost lease releases the controller while leaving the runtime and any active provider connection running. If a known runtime cannot be reached, surface its status and keep its sessions fenced against a second provider launch.

On reconnect, read authoritative agent state at a cursor and subscribe to updates after that cursor. Include pending approvals and the agent timeline cursors. Keep subscriptions bounded. If a subscriber falls behind the retained updates, take a fresh snapshot and catch up on the timeline from the runtime. The daemon uses these updates to serve clients. The agent runtime applies provider events and commits their effects once.

Retry a mutation with the same operation ID after a lost response. Record acceptance and the relevant local state before forwarding a prompt or approval. Return the stored result for an accepted retry and reject reuse with different inputs. If the runtime cannot establish whether a provider accepted the operation, surface the interrupted or uncertain state and keep that session fenced until ownership is resolved.

## Storage and upgrades

Give the agent runtime sole write ownership of its agent records, queue, and timeline in storage outside the host daemon's rollback snapshot. Keep host or workspace references by stable ID. A workspace removal goes through the agent interface so the runtime can close or archive its agents under its existing rules. Host-side projections can be rebuilt from the agent runtime after rollback.

Introduce the storage boundary as an explicit per-home cutover. Drain the old in-process owner and quiesce its agent writes. Copy agent records, timeline cursors, and queued prompts, then verify the target store is complete, durable, and readable. Commit an ownership marker outside the host rollback snapshot before admitting writes to the new owner. Recovery follows that marker after an interrupted migration. If the marked store is missing or unreadable, refuse agent writes and report the recovery error. Keep the source copy for offline recovery. Older in-process builds must honor the marker and refuse writable startup after cutover. Establish that rollback baseline before enabling cutover. A restored host database can contain stale agent rows. Treat them as inert once the marker points to the agent runtime.

Give the agent runtime its own installed binary version, schema upgrades, and local protocol version. Pin the running runtime to a versioned binary path so replacing the daemon package cannot replace the executable it relies on. Before a daemon update, check that both candidate and standby can use the running runtime and its interface. Both reconnect to the same runtime on pass or rollback. Keep daemon drain and provider cleanup scoped to sessions it owns. An incompatible daemon candidate stops before handover. [Daemon upgrade mechanics](rs-deploy.md) cover the host side.

Upgrade the runtime separately. Drain its active turns, persist queued prompts, and transfer exclusive store and provider ownership before resuming dispatch. Permit runtime handback only to a build that can read the current agent store and continue from its durable queue. If a runtime upgrade cannot preserve a running turn, wait for it or surface an explicit interruption through existing recovery behavior. A host reboot, runtime crash, or provider exit uses provider recovery.

An operator stops the runtime with `paseo daemon holder-stop`. It talks to the runtime's own endpoint, so it works while the daemon is down, never takes the controller lease, and refuses an endpoint that does not own the marked store. It stops only an idle runtime: queued prompts stay in the store, providers stop, and the endpoint and owner lock are released before it reports success. An active turn or pending approval refuses the stop and names the agents. `--wait <dur>` pauses admission and queued dispatch while active turns finish, up to five minutes, then leaves the runtime serving if they have not. It never answers an approval or kills a provider.

## Turning it on

The holder is off by default. Turn it on for a home in its `config.toml`:

```toml
[holder]
enabled = true
```

Nothing changes until the next `paseo daemon upgrade`, which is the ordinary CI deploy. That upgrade cuts the home over; `--rollback` never does. Before the drain, it refuses with `preflight_failed` when the home has something the holder cannot carry yet, when the candidate does not answer `paseo daemon holder-capable` with this build's holder protocol and `enabled true`, or when `[upgrade] canary` is on. The canary creates agents, which the trial cannot do through the holder yet. After the drain, the standby takes the pid lock, checks everything again including leftover provider processes, cuts the store over, publishes the marker and starts the holder from its own binary. Then it starts the candidate, which attaches like any holder-attached candidate. The trial record says `cut over to the agent session holder`, and `agent-runtime/legacy-<ms>.db` keeps a copy of the host database from before.

A cutover that fails before the marker leaves the home as it was. The attempt fails, and the standby serves the in-process agents again. Once the marker exists, the holder may have written. A failed trial hands back the binary, not the storage: the standby serves again attached to the same holder. If the holder never started, the standby fails closed with the `paseo daemon holder-status` diagnosis, and the service's next start starts the holder. `daemon.upgrade.start` on a marked home probes the running holder from both binaries, as before.

A marked home with `enabled` off refuses to start, because the legacy rows in `paseo.db` are stale. Turning the key off never takes a home back. A build from before `[holder]` rejects it as an unknown key, and that includes the installed CLI the deploy wrapper runs. Set the key only after every binary that may start on the host knows it, and after `paseo daemon holder-cutover --check` passes on the running home: until it does, every deploy stops at `preflight_failed`, and CI pauses after three.

Code: `rust/crates/daemon/src/holder_cutover.rs` (fences), `upgrade/mod.rs` (`check_cutover`) and `upgrade/handover.rs` (`cutover`).

## Delivery and acceptance

1. Extract an in-process interface around the existing agent runtime. Run the existing lifecycle, queue, permission, timeline, and provider checks against it before adding IPC.
2. Put that implementation behind the local connection in an isolated home. Qualify migration, restart, and rollback with fixture providers. Reuse the prototype's process launcher, authentication and fencing concepts, and restart assertions where they still fit.
3. Qualify native Codex first. Through the normal prompt entry point, start a turn, observe a running tool and pending approval, and replace only the daemon. Verify the same runtime, provider session, and turn survive. Verify text continues in the same timeline item, the original approval can be answered once, the tool runs once, and queued prompts resume in order. Repeat through planned upgrade, failed trial handback, and abrupt daemon loss. Exercise retry after a lost response, slow subscribers, and an unreachable runtime.
4. Repeat with real native Codex and Claude Code before claiming support for each. Qualify Codex over ACP, Copilot, OpenCode, Pi, Antigravity, Muse Code, and custom adapters separately against their approval, cancellation, tool, and background-work behavior. Use the same runtime interface across routes. Start cutover on Codex-only homes and expand to homes whose provider routes have passed qualification.

The earlier split-process prototype verified an isolated replacement daemon with a fake native Codex provider, including normal prompt admission and preservation of a live turn. It kept the canonical runtime in the daemon and added a separate provider event replay path. That result validates the restart fixture and detached process model. The runtime extraction and its production rollout still need the checks above.

## Terminal recovery

If live runtime recovery is unavailable, offer provider CLI resume where you can verify the saved session ID, checkout, profile, and launch environment. Make the recovery information available locally when the daemon is down and keep it private. Confirm that the runtime has released the provider session before opening a terminal writer. Surface uncertain ownership and side effects. A terminal resume continues saved provider history and may omit work that had yet to reach that history.
