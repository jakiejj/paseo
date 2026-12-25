# Parity scenarios

A parity scenario states one behavior once and runs it on both daemons. Follow the
[daemon ground rules](../rust/DAEMON-SPEC.md#ground-rules). Start with the upstream TS
expectation. Investigate a failing RS run before changing the expectation or the driver.

## Where it lives

- Scenarios: `packages/server/src/server/parity/scenarios.ts`.
- Neutral driver interface: `packages/server/src/server/parity/driver.ts`. One adapter per daemon:
  `ts-driver.ts` (in-process daemon, `DaemonClient`, the scripted fake from
  `test-utils/fake-agent-client.ts`) and `rs-driver.ts` (an isolated `paseo-rs daemon run`, the CLI,
  and the scripted fake ACP agent from `rust/crates/agents/tests/fixtures/fake_acp.rs`).
- Runner: `parity.e2e.test.ts`, in the server's `test:integration` list, so the server CI job runs it.

## Rules

- Scripted provider only. No real Claude, Codex, or auth. A turn is held open by a marker the
  adapter understands: the prompt text contains `hang`, and the driver releases the turn.
- Each daemon runs isolated: its own temp home and a free port. Never the dev daemon on 6767,
  never the RS daemon on 6866.
- Scenarios use only driver operations. A scenario that needs an operation the driver lacks is
  `pending` with the reason. It is not dropped.
- `only: "rs"` or `only: "ts"` marks a scenario that is intentionally one-sided; say why.
- Cite the TS test a shared scenario mirrors. For an intentional difference, link the feature
  decision and test the expected outcome on each side. Keep the difference visible in the scenario
  instead of normalizing it away in the driver.

## Driver operations

Use the [driver](../packages/server/src/server/parity/driver.ts) for agent, schedule and
voice operations. The following differences affect what a scenario proves.

- Read permission IDs and actions from the host. Answer a specific request with
  `allow`, `deny` or `allow_always`. A late answer needs an explicit refusal for the
  original ID. A timeout or disconnect fails the check.
- Compare pages within each daemon. Walk backwards from the tail via the TS start
  cursor or RS first index, then compare positions, kinds and text in chronological
  order. Positions identify otherwise identical entries and differ across daemons.
- The catch-up case closes the TS reader with its timeline subscription active. A second
  client appends turns before the reader reconnects. Each RS CLI call connects afresh.
  Exercise a persistent RS stream with the [routed fixture](../rust/crates/daemon/tests/upgrade/holder_failover.rs).
- Switch to the scripted provider's second mode (`always-ask` on TS, `plan` on RS).

## Run

```bash
npm run test:parity --workspace=@getpaseo/server   # TS always; RS when PASEO_PARITY_FAKE_ACP is set
```

Set `PASEO_PARITY_FAKE_ACP` to the built fake ACP binary, the e2e test executable from
`cargo test -p paseo-daemon --test e2e --no-run`. Set `PASEO_PARITY_RS_BIN` to a `paseo-rs` build.
Without the fake, RS scenarios skip.

## Adapter rules

- RS prefixes each prompt with a `<paseo-system>` instructions block. The RS adapter strips it, so
  scenarios compare what the user sent.
- Exercise queued sends through `agent.prompt` and `agent.queue.promote`, the same calls the
  RS app uses. Pass `behavior: "interrupt"` to cancel the running turn. A separate cancel and
  send would bypass queue promotion and could hide a regression.
- RS has no run-now call for a schedule. The RS adapter creates a one-second cadence and waits for
  the first run. TS uses `schedule/run-once`.
- Intentional difference: a heartbeat that came due while the daemon was off runs once at startup on
  RS, however many times it was due. TS skips it. Both skip the missed runs of other schedules. A
  heartbeat is an agent's own check-in, and a host that is often off would otherwise never run it.
  `startup_runs_a_missed_heartbeat_once_and_skips_missed_schedules` in the
  [extras tests](../rust/crates/extras/tests/extras.rs) covers the RS side.
- A failed run keeps its message in `error` on TS and `detail` on RS. The adapter maps both to `error`.

### Project clone and terminal commands

Compare the shared request and response payloads on the destination host. On RS a clone
failure retains its RPC code and the adapter reads the shared result from `err.data.cloneFailure`.
The RS `clone` progress topic and the optional `createdTerminal` directory row have no TS
equivalent. Verify the checkout and tab once even if the live change arrives before the reply.

The shared app closes a terminal by removing it. The RS CLI can also kill a process and
keep its tab. Both PTY owners ignore raw mouse messages. RS warns once per client and
advertises no mouse capability. Send terminal escape sequences through normal input.
See [native commands](../rust/app-adapter/INVENTORY.md#native-commands) for capability gates.

### Host updates

On both daemons, confirm an update against the same destination, a replacement worker and the
requested version. RS can exec in place, keeping the PID. See
`packages/app/src/screens/settings/daemon-lifecycle.test.ts`.

For RS, replay a trial, handback and offline pass through two entry hosts. Verify one result per
destination and attempt even when builds repeat. A peer version mismatch gives no trial verdict.
The app cases live in `runtime/host-updates.test.ts` and `runtime/host-discovery.rust.test.ts`.
The cluster case in `rust/crates/cluster/tests/cluster.rs` follows changes across three hops.

## Provider recordings

When you port provider logic, record the TS result before changing RS. For a new unit use
`rust-anything record`, `diff`, `shadow` and `gate`. For existing daemon implementations,
record the original in its Vitest suite and replay those same cases in the Rust tests.
Include each intermediate state. A check of the final state alone misses a child marked
complete at launch. Strip private messages, paths and identifiers from the input.

Claude's `agent.sub-agent-replay.test.ts` records the parent, child and sidecar together.
`background-work.test.ts` pairs SDK task inventories with the corresponding transcript rows
because the readers consume different formats. CI checks these snapshots and the
[Codex recordings](providers.md#paseo-rs-provider-transports) against TS. To refresh them after
an intentional TS change, run the affected test with `-u` and inspect the diff in
`rust/crates/agents/tests/fixtures/`.

The other Claude recordings there are frozen: `claude-runtime-safety.jsonl`,
`claude-task-details.jsonl`, `claude-subagent-decisions.jsonl`, `claude-permissions.jsonl`,
`claude-resume.jsonl` and `claude-native/`. `claude-recovery.jsonl` and
`claude-recovery-live.jsonl` are kept for reference; no Rust test replays them. No TS test regenerates them, so CI cannot tell you when upstream moves away from
them. Review upstream Claude changes against
[`agent.ts`](../packages/server/src/server/agent/providers/claude/agent.ts) and cover new
behavior with a Rust test.

Run the replays from `rust/`:

- `cargo test -p paseo-agents -p paseo-claude -p paseo-codex --lib provider_parity` for provider decisions.
- `cargo test -p paseo-agents --test codex_native -- codex_provider_parity` for the Codex
  app-server.

Fix any drift in RS. Never hand-edit the recorded expectations. Private values in them are opaque
labels, so preserve equality and event order when you extend a recording.

For a Claude transport change, run `bash scripts/ci/provider-parity.sh sync` from the repo root,
then the native client's own tests from `rust/`:

- `cargo test -p paseo-claude --lib claude_native`
- `cargo test -p paseo-agents --test lifecycle claude_native`

They play a scripted `claude` CLI, so they need no live account. Put `node` on `PATH`: the
lifecycle test skips without it.

## CI

The [sync candidate](upstream-sync.md#continuous-parity) also checks routed recovery and
host update reconciliation. On Linux it runs the xterm pointer cases in headless Chromium.
Set `PASEO_TEST_CHROMIUM` to an installed browser if the host lacks both Google Chrome and
Playwright Chromium. Keep live provider and paired device evidence separate.

- The `rust` job runs the full suite after `cargo test`. It reuses the RS daemon (`paseo`) and the
  fake ACP agent (the `e2e` test target) that `cargo test` built, and sets `PASEO_PARITY_RS_BIN`
  and `PASEO_PARITY_FAKE_ACP`. It runs on every Rust change.
- The server job (`server-tests-ubuntu`) runs the TS half through `test:integration`. The RS
  scenarios skip there because the RS env vars are unset.

## Lifecycle coverage

Use this inventory when changing [agent lifecycle](agent-lifecycle.md). **Shared** means
both drivers exercise the same assertion in [scenarios.ts](../packages/server/src/server/parity/scenarios.ts).
**Separate** means there is implementation-specific evidence, usually in the
[RS lifecycle tests](../rust/crates/agents/tests/lifecycle/). **Different** identifies
a behavior to account for even when every shared assertion passes. Provider-specific
coverage belongs in the [transport inventory](providers.md#paseo-rs-provider-transports).

| Boundary                            | Evidence                                                                                                                                                                                                   | Limits and next comparison                                                                                                                                                                               |
| ----------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Create, rename, mode, preferences   | Shared for first turn, rename, mode after reconnect and voice refusal                                                                                                                                      | Separate tests cover delayed startup, model discovery and options after restart. Compare a second send during startup.                                                                                   |
| Active turn and queue               | Shared for waiting, interrupt and steering into a running turn                                                                                                                                             | Interrupt between admission and provider acknowledgement. Check for missing or repeated prompt IDs after reconnect.                                                                                      |
| Queue controls                      | Shared `QueueTrackView` and send preference. Separate RS tests for full text, images, provider settings and failed saves. Read `agent.queue.draft` before withdrawal because subscriptions carry previews. | Older RS rows omit the edit flag. Separate tests cover FIFO promotion through the selected row, including steering, interrupt, attachments and commands. Compare a crash while awaiting acknowledgement. |
| Stop and failed dispatch            | Shared for Stop followed by a direct prompt. Separate RS tests cover restart, commands and releasing a prefix of a paused queue.                                                                           | Compare Stop racing with an admitted prompt before provider acknowledgement, and withdrawal while dispatch starts.                                                                                       |
| Approvals                           | Shared for allow, deny, two simultaneous requests answered out of order, session choice reaching the provider, cancellation and a late reply                                                               | A scripted provider acknowledging a session choice does not prove a live provider will retain the grant. Compare duplicate replies and disconnects during resolution.                                    |
| Timeline and reconnect              | Shared for item order, backward pagination across disconnect and concurrent appends, and reconciliation with a fresh read                                                                                  | The RS holder case covers approval replay, queue and timeline identity, and PTY offsets on entry failover and return.                                                                                    |
| Schedule delivery                   | Shared for a firing during an active turn                                                                                                                                                                  | Compare queued inter-agent messages, awaited agents, notifications and heartbeats across restart.                                                                                                        |
| Child ownership and tabs            | Separate tests for inherited mode, same-project restrictions, recursive archive and detaching open or cross-workspace children. Recheck parentage and tabs under the child lifecycle lock.                 | Open a child tab or start a turn after listing finished agents and before archiving. Verify the parent relationship and runtime again.                                                                   |
| Archive and recovery                | Shared for stopping and marking a running agent archived                                                                                                                                                   | Separate tests cover unarchive after directory removal, recursive archive, delete and archive during startup. Compare simultaneous workspace and child changes.                                          |
| Restart, reload and runtime release | Separate RS tests cover interrupted turns, saved prompts, cancelled approvals, failed resume and idle release. Provider recordings cover selected stop decisions.                                          | Compare a delayed completion, an unreadable inventory and a waiting wakeup through holder handover.                                                                                                      |
| Provider switch, fork and rewind    | Separate tests cover failed queued switches and prompt recovery. TS can fork with curated context. RS uses a timeline seed.                                                                                | Compare replay cutoffs and restore the same session after target launch failure or rewind cancellation.                                                                                                  |
