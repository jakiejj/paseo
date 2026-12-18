# Phase 5 provider controls and CLI updates

## Reference and scope

The [TS catalog tests](../../packages/server/src/server/session/provider/provider-catalog-session.test.ts)
expect controls, effective options and the request ID on success, and an inline
error on discovery failure. [AgentManager.listDraftControls](../../packages/server/src/server/agent/agent-manager.ts)
uses the provider's own controls or a probe session.
[ACP discovery](../../packages/server/src/server/agent/providers/acp-agent.ts)
gives explicit options precedence over probed defaults.

To compare the apps, open a new agent and then a profile for the same model.
Change a select option, switch models, switch back and create the agent. Check
the first live controls and saved profile. The call sites are
[useDraftProviderOptions](../../packages/app/src/hooks/use-draft-provider-options.ts)
and [useProfileFormInputs](../../packages/app/src/agent-profiles/internal/use-profile-form-inputs.ts).
The RS adapter previously returned an empty success to both.

The [RS API](../../rust/API.md) exposes `provider.controls.list` only when
the serving runtime registers the command. The destination's `provider_controls`
capability gates discovery. A missing capability returns an inline unsupported
error. A successful response can legitimately contain no controls.

## Checks

- Run `cargo test -p paseo-agents --test lifecycle draft_controls_follow_model_and_launch_without_changing_defaults`
  from `rust`. The isolated [fixture](../../rust/crates/agents/tests/fixtures/fake_acp.rs)
  offers Speed only on m2. The test verifies no agent exists after discovery,
  a missing provider fails, and a real launch uses m2, plan mode, high effort
  and fast speed. A second draft sees normal speed. Model m1 has no speed
  picker. The focused test passed.
- Run `npx vitest run --root rust/app-adapter test/adapter.test.ts --bail=1`
  at the root. The WebSocket fixture checks simultaneous drafts, explicit
  overrides, request IDs, the create payload, profile round trip, unsupported
  option shapes, missing capability and inline failure. The guard test changes
  the expected provider on all four single-control mutations and checks that
  none reach a new provider. A matching edit goes through `agent.config.apply`,
  where the [runtime](../../rust/crates/agents/src/runtime/control.rs) checks
  the provider under the configuration lock.
- The same adapter file exercises the provider diagnostic sheet with stale
  cached availability, fresh diagnostic data and a failed read. Compare
  [TS diagnostics](../../packages/server/src/server/agent/provider-snapshot-manager.ts).
  RS returns plugin status, model count and availability. The provider decides
  what diagnostic details it exposes.

## Remaining limits

The draft probe uses an empty temporary directory without MCP or project
files. This preserves the RS catalog's trust boundary. Project-dependent
defaults and a full TS provider config file are outside this check. The probe
reports selectors the installed transport exposes. It cannot supply provider
controls absent from the transport. For example, the Claude worker maps Fast
mode to an on/off selector. Verify the installed provider separately before
claiming parity for its full control set. These checks used scripted providers,
not paid sessions or physical-device UI.

## CLI updates

[Provider detail](../../packages/app/src/provider-settings/internal/provider-detail.tsx)
retains the native button for synchronous RS hosts. Hosts with
`provider_update_tracking` use the [shared installation view](../../packages/app/src/components/provider-installation.tsx)
for Codex and Claude. The [TS installation owner](../../packages/server/src/server/agent/provider-installation/provider-installations.ts)
and [release comparison](../../packages/server/src/server/agent/providers/release-check.ts)
define the reference. Follow [provider installation](../providers.md)
for the cache and vendor source rules.

- From `rust`, run `cargo test -p paseo-agents --lib runtime::control::updates::tests`.
  A fake release response exercises version changes, cache reuse, refresh,
  lookup failure and prereleases. A shell fixture writes to both streams and
  fails. Check the operation ID on a duplicate start, a new subscription's
  retained output, refresh after failure and a bounded successful snapshot.
  Both tests passed, including the second fake invocation that exits successfully.
- The adapter test above advertises an inspection-only host and a tracked
  host. Opening the view and refreshing send no update. An explicit request
  starts the fake operation. Check the running, failed and cleared snapshots.
  The legacy button stays hidden on the tracked host.
- These checks use no vendor network or live updater. RS resolves the
  built-in CLI on the host PATH. Antigravity reports its installed version
  only. Custom TS provider commands and updates for other CLIs remain
  outside the RS installation contract.
