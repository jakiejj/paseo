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
pending permissions, cancel, status, close. Grow it only when a scenario needs more.

## Run

```bash
npm run test:integration --workspace=@getpaseo/server   # TS always; RS when PASEO_PARITY_FAKE_ACP is set
```

Set `PASEO_PARITY_FAKE_ACP` to the built fake ACP binary, the e2e test executable from
`cargo test -p paseo-daemon --test e2e --no-run`. Set `PASEO_PARITY_RS_BIN` to a `paseo-rs` build.
Without the fake, RS scenarios skip.

## Gaps

- RS has no send that interrupts the running turn (one `agent.cancel` plus `agent.prompt` is two
  calls). The `interrupt` scenario fails on RS for that reason.
- Schedule scenarios are pending until the driver can fire a schedule.
