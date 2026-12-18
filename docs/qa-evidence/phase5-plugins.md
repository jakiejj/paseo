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

## Verification

On 2026-12-18, the Chrome browser test for the daemon section passed (2/2). It
covers external plugin actions and verifies built-ins and older payloads without
the optional `builtin` field hide external-only controls. The adapter mapping test
also verifies `plugin.list` transfers the daemon's builtin flag. These checks do
not establish daemon RPC behavior or native platform rendering.
