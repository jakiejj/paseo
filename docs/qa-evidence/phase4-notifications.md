# Phase 4.3 host update notifications

## Daemon delivery

On 2026-12-18 I ran the Linux daemon against an HTTP receiver bound to
`127.0.0.1` on an ephemeral port. The test starts a temporary home and
a copy of the binary with a private test topic. No request went to a
public notification service.

| Attempt                                        | Receiver                       |
| ---------------------------------------------- | ------------------------------ |
| Invalid executable with notifications disabled | No post                        |
| Retry with notifications enabled               | One failed preflight           |
| Launch the invalid candidate without preflight | One failure after handback     |
| Install a copy of the working binary           | One success after installation |

The receiver checked the order, title, topic path, two short hashes and
`Click: paseo-rs://settings/hosts/<host_id>/daemon` against the host's own
`daemon.status`. Neither the label nor the error or installation path
appeared in the body. The test stopped the temporary service and checked
for extra posts.

The CI rollback fixture intercepted curl. A separate operator topic still
received a report. CI skipped the daemon's enabled destination, respected
the disabled default and retained the old fallback on hosts without
`upgrade_verdicts`.

## Desktop

The Electron test used the registered IPC send handler and simulated the
OS notification and window. A final result closed the same host's progress
banner. Another host and an agent on the original host kept theirs. Clicking
the replacement restored and focused the minimized sender and forwarded
one `notification-click` with the destination server ID. The existing
`notification-open/model.test.ts` covers that payload's settings route.
The host page tests cover filtering by the local notification preference.

These checks cover a running Electron process. A process restart loses its
notification listeners. The HTTP receiver also stops short of delivery
through the ntfy phone app. See the [device checks](phase4-devices.md)
for platform versions, permissions and actual UI coverage.

## Focused checks

```sh
(cd rust && cargo test -p paseo-daemon --test upgrade -- update_verdict_push)
node --test --test-name-pattern='rs-ci keeps a separate operator|rs-ci reports a failed build' scripts/ci-workflow.test.mjs
(cd packages/desktop && npx vitest run src/features/notifications.test.ts --bail=1)
```
