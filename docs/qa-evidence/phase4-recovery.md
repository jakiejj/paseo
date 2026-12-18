# Recovery and sync regressions

Linux 6.12.121 x86_64, Node 26.13.1, Vitest 4.1.6, base `eb5ce17d0063ed7194b23905f7500b2d03148732`.
The TS reference, RS daemon, clients and fixtures come from this checkout. These checks
use temporary homes and scripted providers. They require no provider account or paired device.

## History catch-up

The [shared case](../../packages/server/src/server/parity/scenarios.ts) reads two rows at a time.
It closes the reader after page one, completes two additional turns elsewhere, then resumes
the original backward walk. It fills the gap from the new tail to the last saved position
before comparing every row to a fresh read. Expect all five user turns in order, an idle
agent and no outstanding permissions. TS broadcasts completion. RS also stores five turn ends.
Each RS CLI operation connects afresh. The persistent RS socket case is below.

After removal of the mismatch, the sync run at `7ec699ab` passed all 38 shared cases,
including both paging destinations. Both recovered the expected prompts, row positions
and terminal state. The same candidate also repeated the restart with pending work.

```text
build pool: provider-parity 7ec699abb64f402ed0f78a71cee24d5ac53bcb01
Tests  38 passed (38)
destination hst_5368fa5eb287c785: restart 1.13848651s, backup 623.529025ms, return 1.387835591s, PTY 7/13/43, 18 rows
test holder_fixture_routed_failover ... ok
```

## Routed recovery

On snapshot `6bc2935c`, the [holder fixture](../../rust/crates/daemon/tests/upgrade/holder_failover.rs)
ran three real RS daemons over loopback with an isolated scripted Codex process and a PTY.
The destination restarted with a pending command approval and queued turn. The replacement
returned the original request and queue, and the provider PID stayed the same. The test
queued a third turn, killed the entry daemon and answered the approval on the destination
while the reader was offline. It switched to the second entry, then restarted the first
and returned to it. The harness made both route selections without user action. The times
include reconnect and assertions. They do not measure app detection latency.

```text
cd rust
paseo-build exec -- cargo test -p paseo-daemon --features holder-fixture --test upgrade -- holder_fixture_routed_failover
destination hst_89785797c0001da0: restart 1.712277473s, backup 1.252205763s, return 1.71811389s, PTY 7/13/43, 18 rows
test holder_fixture_routed_failover ... ok
```

All 18 rows recovered by revision matched the direct fetch including IDs, order and
completion data. Three turns ended normally. Retrying the same prompt operation and
approval left one provider acceptance, one append to the tool marker and no outstanding
requests or queued work. Each route returned the destination host ID and the direct
`rpc.list` result. Neither entry served the agent locally. The PTY delivered exactly
`away` plus CRLF on the backup and the SGR press, motion and release bytes plus CRLF
on return after a resize to 50×10. Neither resume needed a replacement snapshot.

## Negative control

On the paging change based on `eb5ce17d`, I copied the server sources and Vitest config
to a temporary candidate. After the gap merge in that copy I changed only the text of
recovered row 2 to `deliberate mismatch`. I expected the candidate's shared scenario to
exit 1 and identify the case, destination and first differing row. The command exited 1.
The other 37 cases were excluded by the filter. I removed the temporary candidate.

```text
npm run test:parity --workspace=@getpaseo/server -- --bail=1 -t 'ts: paged catch-up' --reporter=default --reporter=json --outputFile.json="$report"
FAIL  src/server/parity/parity.e2e.test.ts > daemon parity > ts: paged catch-up returns the whole timeline across pages
AssertionError: destination ts/51c23632-671b-416e-b6a2-7724578dc4a5 first divergent timeline row 2
+ actual - expected

  {
    kind: 'user_message',
    position: 4,
+   text: 'deliberate mismatch'
-   text: 'second hang'
  }
```

## Sync coverage

`jj team verify provider-parity` passed on Linux at
`4649160cd421a1071581eee0abf35bcfa45ac13c`. The subsequent rebase onto `f587f0e0`
changed the agent directory feed and its test. Only documentation changed in the
Phase 4 patch after this run. The parity inputs stayed the same.

| Suite                                  | Passed | Excluded by filter |
| -------------------------------------- | -----: | -----------------: |
| TS provider recordings and regressions |     17 |                413 |
| TS Codex runtime and terminal checks   |      4 |                309 |
| Rust provider library                  |     11 |                179 |
| Native Codex                           |      4 |                 22 |
| Packaged Claude worker                 |      1 |                145 |
| Shared TS and RS scenarios             |     38 |                  0 |
| Routed TS PTY                          |      1 |                 52 |
| App host updates                       |      5 |                 12 |
| Linux Chromium mouse cases             |      2 |                 50 |

The separate Rust upgrade harness selected one case by name and reported no
filter count. It again matched all 18 rows and resumed the exact PTY offsets.

```text
destination hst_53785291982ffe7c: restart 1.098176312s, backup 646.407419ms, return 1.260622657s, PTY 7/13/43, 18 rows
test holder_fixture_routed_failover ... ok
```

The [sync script](../../scripts/ci/provider-parity.sh) requires passed titles for both
daemon destinations, the Rust holder case and the selected app cases. A skip or a filter
matching no cases cannot satisfy a required title.

| Incoming behavior                     | Unattended check                                                                                                            | Outside the check                 |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- | --------------------------------- |
| Provider cancellation and permissions | Nested Bash startup, Claude cancellation and exact grants, Codex sibling withdrawal, simultaneous requests and late replies | Live account grant persistence    |
| Recovery                              | Shared history catch-up and RS holder failover                                                                              | Client UI reconnection policy     |
| Host updates                          | Offline reconciliation, entry switch and external trial completion on older hosts                                           | Device notification delivery      |
| Terminal mouse input                  | Linux xterm tracking, selection and scrolling, routed TS and RS SGR after resize                                            | Raw mouse RPC remains unsupported |
