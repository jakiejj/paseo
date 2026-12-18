# Phase 4.1 provider checks · 18 December 2026

## Live runs

Use disposable copies of the same jj repository. Its only tracked file, `seed`, contains
`AMBER73` and a newline. Use separate daemon homes, provider sessions and loopback ports.
Leave relay off. Use the real provider clients in `createTestPaseoDaemon` and launch RS
with the Claude SDK worker and native Codex adapter. Check the executable behind each
process. Run manually with provider access. Keep live traffic out of CI.

- Linux x86-64, Node 26.13.1. TS reference and original packaged RS at `eb5ce17d`.
  First local RS rebuild reported `2612181227-95b7ec99`. It includes the nested shell
  fix. The worker was built separately from the same checkout with the cancellation fix.
  Final live repeats used `2612181248-3b685b4a` and a worker built from the same
  working tree with the exact-command grant and Codex withdrawal changes.
- Claude Code 2.1.352, `haiku`, default mode. Codex 0.179.0, `gpt-6.1-sol`, auto mode.
  Leave effort unset. The initial Codex probe requested an unavailable model and used
  an RS-only read-only mode. Exclude that probe from the comparison.
- Compare fetched timelines, pending IDs, context counts and on-disk effects.
  Treat TS running with pending permissions and RS blocked as the same wait state.
  Provider instructions and token counts differ. Require positive usage within the
  window and increasing partial text lengths before completion.

### Results after the first rebuild

| Probe                                                            | TS                                                                            | RS                                                                                                                   |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| Read `seed` once and count to 150, Claude                        | Bash completed, AMBER73, text lengths 113 → 257 → 395 → 578, idle             | Bash completed, AMBER73, 156 → 348 → 581, idle                                                                       |
| Same, Codex                                                      | Shell completed, AMBER73, 166 → 187 → 208 → 725 total characters, idle        | Shell exit 0, AMBER73, final message 19 → 56 → 649 characters, idle                                                  |
| First completed read, context used / limit                       | Claude 33,985 / 1,000,000. Codex 14,570 / 475,000                             | Claude 35,839 / 1,000,000. Codex 15,342 / 475,000                                                                    |
| Cancel while `printf X >> tally` waits, both providers           | Running → one pending → idle, no X                                            | Running → blocked → idle, no X. One failed tool and one canceled permission before turn end                          |
| Execute `false` once, both providers                             | Failed tool, assistant response, idle                                         | Failed tool, assistant response, idle. Codex reported exit 1                                                         |
| Recall a token given before closing the provider, both providers | Reopened the persistent test home, closed → running → idle, returned COBALT82 | Archived, stopped the isolated daemon, reopened and unarchived. Both adapters reported resumed and returned COBALT82 |

The resume probe used a fresh TS agent pair with cleanup disabled so the harness kept
its home. The failure row tests a failed command. It does not measure a provider outage.

### Decisions and side effects

Request one Bash or escalated exec call per letter using `printf LETTER >> tally`.
Do not retry. Check the file after each turn. Reconnect after sending a decision and
inspect pending requests before repeating the same request ID.

- Claude offered C, then D, on both hosts. Denied C and allowed D while closing the
  answering socket. Both files held D once. RS rejected the repeated reply.
  Two calls in the same response yielded one pending approval at a time.
- Codex exposed two concurrent approvals on both hosts. Allowed the second before
  denying the first. TS appended H once, RS appended G once. The order of arrival
  differed. For a separate M, disconnected immediately after sending allow, reconnected
  and submitted the same ID. Each app-server received one accept and completed one M.
- Codex RS offered `acceptForSession`. Two identical S commands produced SS with one
  request. TS exposed no session action. A diagnostic reply carrying that action ID
  produced one S and another approval on the repeat. TS
  [maps command allows to accept](../../packages/server/src/server/agent/providers/codex-app-server-agent.ts).
  Treat session retention as RS coverage only.
- Claude initially offered allow once and deny on RS. TS returned suggestions without a session
  action. A TS-only explicit `addRules` session update for the exact redirected S
  command still prompted on repeat. Denied the repeat on both hosts. One S each.
  For a literal command, TS retained the SDK's exact Bash rule for `node -p 73`
  when the client set its destination to `session`. Two invocations returned 73
  after a single approval. `node -p 74` and a fresh agent running `node -p 73`
  both prompted. The original RS worker exposed no session option on this input.
  With the final worker, selected `allow_for_session` for the exact SDK suggestion.
  Both calls returned 73 with one permission row. The 74 command and the same
  73 command in a fresh agent prompted again. Denied 74 and canceled the fresh
  request. The latter left one failed tool row and one canceled permission.

### Concurrent Claude approvals in one session

Repeated on 18 December with Claude Code 2.1.353, SDK 0.3.326, `haiku`, default mode.
TS and the separately bundled Claude worker used `68cc45b8`. The isolated RS daemon
reported `2612181248-3b685b4a`. Each daemon used one parent agent in a separate copy
of the same jj fixture with only a tracked `seed` file.

Ask Claude to issue two built-in Agent calls in a single batch, each a foreground
general-purpose subagent sharing the parent directory. Assign one Bash command
to each child, `printf A >> tally` or `printf B >> tally`. Forbid retries, alternate
tools and worktree isolation. Wait for **two distinct pending Bash IDs** on the parent
before answering either one. Match commands to request IDs because arrival order varies.

| Daemon | Pending commands | Allow second                         | Deny first, then retry stale replies |
| ------ | ---------------- | ------------------------------------ | ------------------------------------ |
| TS     | A, B             | B completed, only A remained pending | Idle, zero pending, one byte B       |
| RS     | B, A             | A completed, only B remained pending | Idle, zero pending, one byte A       |

Both child tasks finished on each host. The rejected Bash call failed. RS rejected
stale replies with `not_found`. Neither host appended another byte. The earlier
single-agent Bash probe serialized requests. The two subagents exercised concurrent
approvals within the same parent session.

### Failures and reproductions

| Before                                                                                                                                                                                | Regression                                                                                                                      | Live repeat                                                                                             |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| Starting an isolated RS daemon inside a Paseo agent made the inner Bash wrapper source the outer wrapper recursively. Claude shell exited 1 and Codex exited 139 even for `cat seed`. | `provider_parity_bash_preserves_user_startup_and_restores_shims` checks two wrapper roots over a user profile.                  | Both read AMBER73 and appended authorized letters.                                                      |
| Canceling Claude during permission left a second failed row with the same tool ID after turn end.                                                                                     | `ignores a denied result after cancellation of the same tool for RS parity` expected three updates and got four before the fix. | The X cancellation produced one terminal tool row.                                                      |
| After denying a Codex command, both tools could finish declined while RS still showed the sibling approval. A stale allow was recorded as accepted.                                   | `codex_provider_parity_withdrawn_sibling` replays the provider withdrawal with a third approval keeping the turn open.          | After declining P, Codex withdrew Q. RS canceled Q and rejected a late accept. Neither letter appeared. |

A local stdio relay recorded only synthetic command suffixes, numeric request IDs,
decisions and completion states for the paired Codex requests. The two provider traces
explain why the daemon must honor withdrawals independently of approval order.

```text
TS     ask 0 J, ask 1 K, decline 1, K declined, accept 0, J completed
RS old ask 0 K, ask 1 J, decline 1, J declined, K declined, cancel 0
RS new ask 0 Q, ask 1 P, decline 1, P declined, Q declined, resolved 0, cancel 0
```

## Deterministic checks

SDK 0.3.326 documents `suppressAlwaysAllowRule` on `CanUseTool`. Its wire field
`suppress_always_allow_rule` covers plugin-initiated calls that cannot retain even
a session rule. In `offers only an exact session Bash grant for RS parity` the
worker previously offered three choices for a suppressed ask. After the fix
(`e2565eec`) it offered only allow once and deny, and rejected an unoffered
session choice. The same exact command without suppression still produced a
session-only SDK rule.

The [sync check](../../scripts/ci/provider-parity.sh) requires the named regressions.
The focused `codex_provider_parity_withdrawn_sibling` replay passed.
The worker events file passed 10 tests after the first fix. The focused shell run
passed on Bash. The zsh test returns early on this host because /bin/zsh is absent.
