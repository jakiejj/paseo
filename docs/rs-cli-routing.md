# Routing the Paseo CLI during migration

**Proposed, implementation parked.** Keep `paseo` in scripts and skills while TypeScript (TS) and Rust (RS) daemons coexist. Ship the dispatcher with RS. Require no changes to TS, user shell profiles or existing TS installations.

## The failure to prevent

An RS agent can run the desktop TS CLI and see a stopped daemon while its own daemon is healthy. A direct link to RS fixes that lookup but reverses the risk when a TS daemon inherits an RS shell's PATH. Even an absolute path to the TS executable only selects that invocation. The TS daemon can pass the inherited PATH to its agents.

Treat CLI selection and daemon selection as separate decisions. Two RS daemons can use the same executable and different homes. A default port, current directory, executable name or successful connection cannot identify the owner.

## Command contract

Install the dispatcher in agent-only search paths for both jj and plain workspaces. Keep the system command unchanged during coexistence. The proposed selectors below work wherever the dispatcher owns `paseo`. Direct invocations of the original TS CLI retain its syntax.

| Invocation                                       | Destination                                                    |
| ------------------------------------------------ | -------------------------------------------------------------- |
| `paseo ls` in an RS agent                        | The RS instance that launched the provider                     |
| `paseo ls` in a TS agent with inherited RS shims | The original TS CLI with its TS home and target settings       |
| `paseo --daemon ts ls` in an RS agent            | The configured TS installation and its default instance        |
| `paseo --daemon rs ls`                           | The owning RS instance or the explicitly configured RS default |
| `paseo --daemon ts --host localhost:6767 ls`     | The TS CLI interpreting its own host selector                  |
| `paseo` in a regular terminal                    | The user's existing command until explicit migration           |

Consume only a leading global `--daemon ts|rs`. Reject duplicate or invalid selectors. Preserve arguments after the subcommand and after `--`, including prompts and child commands. Pass `--host` and home selectors to the selected CLI unchanged. RS uses host routing and TS can accept an endpoint. Never infer the implementation from a port or reinterpret one CLI's flags for the other.

## Resolve ownership

1. Honor an explicit implementation selector. Resolve the target using that implementation's settings. Reject incompatible or ambiguous instance selectors before sending a request.
2. For implicit selection, check the calling process against the live provider registry. Bind an RS launch to its home, instance identity, adapter PID and start time. Reuse the process tracking in [procs.rs](../rust/crates/provider/src/procs.rs). Verify ancestry and guard against PID reuse. Keep the mapping valid through holder handover.
3. Clear inherited TS agent identity when RS starts its own provider. A fresh TS identity inside an RS process tree can indicate a nested TS agent. Check the nearest identifiable provider boundary. TS sets `PASEO_AGENT_ID` and workspace metadata in [agent-manager.ts](../packages/server/src/server/agent/agent-manager.ts). Treat these as hints. A distant RS ancestor or inherited shell variables alone cannot establish ownership.
4. If the evidence conflicts, the provider detached or a managed session lost its identity, stop and show both explicit selectors. With no managed context, preserve the original user default. Never switch implementations on timeout, missing socket, authorization failure or unsupported command.

Ownership selects a destination. Each daemon still authenticates and authorizes the caller. Keep the routing data free of credentials. Before enabling implicit routing for a provider, prove its process boundaries on each supported platform. Where that fails, require explicit selection.

## Delegate without mixing installations

Resolve the original TS executable before injecting RS paths. Exclude all RS shim directories and detect links back to the dispatcher by file identity. Keep the original executable path so TS upgrades can replace its target. Fail with an actionable error if the requested CLI is missing or recursive.

For TS delegation, restore the pre-RS PATH and shell startup settings, including `ZDOTDIR` and `BASH_ENV`. Remove RS launch markers, credentials and home overrides. Preserve native TS targeting for a TS caller. For RS delegation, isolate TS credentials and select the verified RS home. Never copy a token between implementations or widen an agent's permissions. Keep working directory, streams, signals and exit status intact. Execute once, including for mutations.

Provide a local diagnostic that explains the chosen executable, implementation, home, selector source and any ambiguity without contacting a daemon or printing secrets. Keep each CLI's normal output machine-compatible.

## Rollout and rollback

1. Ship agent-only routing first. Keep both CLIs installed. Use the native TS CLI for TS operations during migration. Cross-daemon orchestration uses separate invocations with explicit targets. This proposal does not add protocol translation or shared storage.
2. Offer system-wide selection separately. Record the previous command and require explicit opt-in before changing the default. Preserve a direct TS invocation. On rollback, restore only entries still owned by RS.
3. Retire TS at the user's discretion. An explicit TS request must then report that TS is unavailable. Refresh RS links against the installed binary on upgrade, following [agent shim lifetime](jj.md#shims). Reconnect providers when launch settings change.

## Release checks

Use isolated homes and record which daemon received each request. Assert zero requests to the other daemon. Use disposable fixtures for mutations.

- Exercise TS alone, RS alone, both running, two RS homes, and each selected daemon stopped. Include a stale PID, an unavailable executable and a recursive link.
- Launch TS from RS and RS from TS, then run a child agent in each. Cover jj and plain workspaces, login and nested shells, detached providers and conflicting identity markers.
- Verify explicit selection in both directions, native host and home flags, quoted arguments, `--`, piped input, JSON output, interrupts and exit codes. Check that no foreign credentials reach either child.
- Repeat after daemon handover, CLI replacement, provider reconnect, opt-in migration and rollback. Confirm an ordinary terminal retains its original command during coexistence.
