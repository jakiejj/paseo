# Phase 5 MCP injection preference

The TS daemon persists `mcp.injectIntoAgents` in its daemon config. RS stores
the preference in its SQLite database, defaults it to enabled for existing
hosts, and advertises `mcp_injection_preference` when it can read and write it.
The RS app adapter maps the capability into a host feature and exposes the
setting through the shared Settings and onboarding controls.

The preference controls only Paseo's own injected MCP server. Project and
provider MCP servers remain available when it is off. The caller identity and
permission checks for Paseo tools do not change when it is on. A capable RS
host reads and writes the setting with `daemon.mcp_injection.get` and
`daemon.mcp_injection.set`; unsupported fields are rejected before any writes.
Older RS hosts omit the capability, so the UI disables the toggle with an
update hint and the adapter rejects the mutation.

The runtime reads the preference when starting or resuming a provider session.
Changing it applies to future session launches. `adapter.test.ts` checks the
old-host capability gate, refuses a mixed provider/MCP patch before writes,
and verifies an isolated disable round trip.

## Evidence

- The in-process lifecycle test
  `disabling_host_mcp_injection_omits_only_the_paseo_server_from_new_sessions`
  passed (1/1). It checks the default, stored value and ACP `session/new`
  payload. The trusted-project lifecycle check passed (1/1) with injection
  disabled.
- The [holder profile upgrade case](../../rust/crates/daemon/tests/upgrade/holder_profiles.rs)
  passed (1/1). Creating an idle agent never started the fixture provider.
  The revised test sends a prompt with a model the fixture offers and waits
  for a completed turn. On three fresh Codex launches, `thread/start` carried
  Paseo MCP by default, omitted it after disabling and restored it after
  re-enabling. The trusted project's stdio server appeared in all three.
- Settings browser coverage passed (2/2), as did
  `messages.wire-compat.test.ts` (32/32).

To repeat the holder case from `rust/`, run
`paseo-build exec -- cargo test -p paseo-daemon --features holder-fixture --test upgrade -- holder_fixture_keeps_provider_profiles`.
