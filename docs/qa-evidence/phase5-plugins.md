# Phase 5 native plugin management

The RS adapter exposes `enablePlugin`, `disablePlugin`, `reloadPlugin`, and
`getPluginLogs` through `plugin.enable`, `plugin.disable`, `plugin.reload`, and
`plugin.logs`. Lifecycle calls return the subsequent `plugin.list` state, so the
app sees daemon-reported enabled and status values. The adapter retains the native
`ok`/`stopped` state in `nativeStatus` while preserving the shared status enum.
The RS log RPC returns plain lines; the adapter presents those as the legacy
client log entry shape.

The RS host advertises `nativePluginManagement` separately from
`pluginManagement`. Host settings show native plugin state and provide enable,
disable, reload for external plugins, and an expandable text log view. The native
log RPC exposes stderr lines without original timestamps.

`pluginManagement` continues to gate the JavaScript plugin gallery and catalog.
RS native management uses its separate capability and host settings section.

## Legacy app surfaces

`getPluginCatalog` returns an empty list on RS. The catalog sync consumer applies
that as an empty, ready catalog, so plugin screens do not stay in a loading state
and no client bundle is installed. The JavaScript gallery also remains gated by
`pluginManagement`, which the RS adapter does not advertise.

The desktop browser caller registers through `registerBrowserHost`, then listens
for execute requests and sends responses with `sendBrowserAutomationExecuteResponse`.
The RS adapter registration resolves with an empty owned snapshot and emits no
daemon request; `sendBrowserAutomationExecuteResponse` is an unsupported no-op.
The result is that RS browser-agent execution does not reach the desktop browser.
The TS handler's user-visible paths remain covered: it forwards an executable
request to the bridge, reports `browser_unsupported` when the bridge is absent or
its preload command is not implemented, and unregistering stops handling requests.

## Verification

On 2026-12-18, the Chrome browser test for the daemon section passed (2/2). It
covers external plugin actions and verifies built-ins and older payloads without
the optional `builtin` field hide external-only controls. The adapter mapping test
also verifies `plugin.list` transfers the daemon's builtin flag. These checks do
not establish daemon RPC behavior or native platform rendering.

The app checks for legacy surfaces passed: the empty catalog readiness case and
three browser handler cases (desktop response, missing bridge, and unimplemented
preload) passed, with 38 unrelated tests skipped by the filter. Adapter suite
coverage verifies the empty catalog and fulfilled no-event browser registration;
no browser automation request or daemon call is produced on the RS path.
