# Parity scenarios

A parity scenario states one behaviour once and runs it on both daemons. The TS daemon is the
spec. RS must match it unless the scenario says otherwise. A failing RS run is a parity gap, and
the fix belongs to RS.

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
  never the RS daemon on 7767.
- Scenarios use only driver operations. A scenario that needs an operation the driver lacks is
  `pending` with the reason. It is not dropped.
- `only: "rs"` or `only: "ts"` marks a scenario that is intentionally one-sided; say why.
- Each scenario cites the TS test it mirrors. The citation is the spec.

## Driver operations

create agent, send with `queue | steer | interrupt`, started prompts, release the held turn,
pending permissions, answer permission (`allow | deny`, the oldest pending), reconnect (TS drops and
reopens its socket; RS opens a connection per call, so it is a no-op), timeline (ordered items as `kind` and `text`; RS `turn_end` is named `turn_completed`), info (status, title, mode, archived), archive, rename, switch mode (each adapter's second mode: TS `always-ask`, RS `plan`), cancel, status, close. Grow it only when a scenario needs more.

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
- A failed run keeps its message in `error` on TS and `detail` on RS. The adapter maps both to `error`.

## Provider recordings

When you port provider logic, record the TS result before changing RS. For a new unit use
`rust-anything record`, `diff`, `shadow` and `gate`. For existing daemon implementations,
record the original in its Vitest suite and replay those same cases in the Rust tests.
Include each intermediate state. A check of the final state alone misses a child marked
complete at launch. Strip private messages, paths and identifiers from the input.

Claude's `agent.sub-agent-replay.test.ts` records the parent, child and sidecar together.
`background-work.test.ts` pairs SDK task inventories with the corresponding transcript rows
because the readers consume different formats. `runtime-safety.test.ts` records shutdown,
wakeups and inventory changes from the same observer used in packaged Claude sessions.
The observer substitutes opaque labels for private values. Preserve equality and event
order when extending the recording. CI checks all three snapshots against TS.
To refresh them after an intentional TS change, run the affected test with `-u`, inspect
the diff in `rust/crates/agents/tests/fixtures/claude-*.jsonl`, then run
`cargo test -p paseo-agents --lib claude_provider_parity` from `rust/`.
Fix any drift in RS. Never hand-edit the recorded expectations.

For a transport change, build the worker with `npm run build:claude-worker -w @getpaseo/server`
at the repo root. From `rust/`, run
`PASEO_TEST_CLAUDE_WORKER="$PWD/../packages/server/dist/rs-claude-worker.mjs" cargo test -p paseo-agents --test lifecycle -- claude_sdk_worker --exact`.
The scripted CLI exercises the bundled SDK without a live account. On a live holder,
enable debug tracing for `paseo_agents::runtime::tasks::worker::safety` to verify comparisons
are running. Warnings flag invalid frames or disagreements without logging task content.

## CI

- The `rust` job runs the full suite after `cargo test`. It reuses the RS daemon (`paseo`) and the
  fake ACP agent (the `e2e` test target) that `cargo test` built, and sets `PASEO_PARITY_RS_BIN`
  and `PASEO_PARITY_FAKE_ACP`. It runs on every Rust change.
- The server job (`server-tests-ubuntu`) runs the TS half through `test:integration`. The RS
  scenarios skip there because the RS env vars are unset.

## What the scenarios leave open

A passing daemon scenario does not cover the app controls. Check the queue row with a
steer-capable provider and the interrupt preference enabled. RS selects the label from the
provider capability, so it can show **Steer** even when the action interrupts. The TS row
also offers editing for eligible prompts. The RS row only offers promotion and removal.

Use the pending cases in `scenarios.ts` to track missing driver coverage. For the next
lifecycle comparisons, exercise these boundaries with the same events on both sides.

- Interrupt dispatch between queue admission and provider acknowledgement. Check which
  prompt IDs survive cancellation, process exit and reconnect, and whether any run twice.
- Start a child turn or open a child tab between listing finished agents and archiving.
  Check which children remain visible and which keep their parent across workspaces.
- Delay a provider's last child notification until the parent is idle. Include a failed
  inventory read and a pending wakeup. Compare whether the session can stop at each step.
- For native Codex, include terminals in loaded child threads, interruption with a running
  terminal, plan approvals and compaction. Use the [provider transport rules](providers.md#paseo-rs-provider-transports)
  to distinguish a missing event from a different lifecycle decision.
