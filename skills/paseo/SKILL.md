---
name: paseo
description: Paseo reference for managing hosts, projects, workspaces, workspace scripts, agents, schedules, and heartbeats.
---

Use only Paseo MCP tools for management. The CLI uses device permissions and can lose agent ownership. If a tool is missing, report the limitation.

If your tools include `workspace_create`, you are using Paseo RS. Use the advertised tool schemas and skip the TypeScript reference below. Use `list_workspaces` to find the project, then `workspace_create` with its `project_id`. Default to your own project and host. Keep the returned ID. Once the work has landed and nobody needs the checkout, call `workspace_archive` with `id` from your original workspace. Leave blocked workspaces for review.

# TypeScript daemon reference

## Connected hosts

Call `list_hosts` to discover the calling daemon (`self`) and its registered destinations (`hosts`). Use a destination's `serverId` for tool calls; labels are display names.

`create_workspace`, `list_workspaces`, `inspect_workspace`, `update_workspace`, `create_agent`, `send_agent_prompt`, `subscribe_agent`, `unsubscribe_agent`, `get_agent_status`, `get_agent_activity`, and `list_agents` accept `serverId`. Omit it for the calling daemon. Other MCP tools operate on the calling daemon.

Keep an agent's `{ serverId, agentId }` together. For example, call `send_agent_prompt` with:

```json
{ "serverId": "srv_build", "agentId": "agent_123", "prompt": "Continue" }
```

Remote paths and workspace IDs belong to the destination. `list_agents` searches the whole target host unless you pass `cwd` or `workspaceId`.

## Workspaces

**`create_workspace`** — create a workspace independently of any agent. Required: `isolation` (`local`, `worktree`, or `managed`). `managed` creates a standalone directory without a project (`path` and `projectId` must be omitted). Worktree isolation supports `mode: "branch-off" | "checkout-branch" | "checkout-pr"`: use `branchName`/`baseBranch` for a new branch, `branch` for an existing branch, or `prNumber` plus optional `forge` for a change request. Use `path` for a local directory or source checkout and `projectId` for the owning project; when no path is supplied, a worktree may resolve its source from `projectId`. `worktreeSlug` controls the managed path, and `metadata` attaches initial structured JSON metadata. Returns the workspace descriptor centered on `workspaceId` (including `metadata`).

`background` hides the workspace from the UI. It inherits your visibility when omitted. Omit it unless the user asks for a specific value.

Choose `baseBranch` explicitly: `origin/main` selects the remote-tracking branch; `refs/heads/main` selects local main. Bare `main` prefers local main when it exists, otherwise origin/main. Paseo retains the resolved ref for workspace comparisons, even after rebasing the branch or changing its PR target.

**`list_workspaces`** — list active workspaces as compact rows without inline `metadata` (up to `limit`, default `20`, max `100`, with `totalCount` and `hasMore`). Filter by `query`, `projectId`, or `cwd` (expands `~`); set `includeBackground: true` to include background workspaces.

**`inspect_workspace`** — `{ workspaceId?, serverId? }`. Inspect one active workspace in full detail, including `metadata`, branches, labels, status, and timestamps. Omit `workspaceId` on the calling daemon to inspect your current workspace.

**`update_workspace`** — `{ workspaceId?, title?, metadata? }`. Update a workspace's user-visible title (`null` clears it back to the derived name) and/or patch its structured metadata. Omit `workspaceId` to update your current workspace on the calling daemon (pass `workspaceId` when targeting a remote `serverId`). `metadata` is a top-level JSON patch: keys replace their values, and `null` removes a key. Common keys include `issues` (array of issue URLs or refs) and `body`/`summary`/`notes`, alongside any custom JSON keys.

**`archive_workspace`** — `{ workspaceId, force? }`. Archives the workspace, its agents, and its terminals. Local directories remain; Paseo removes an owned worktree only after its final active workspace reference is archived. If archiving would delete or interrupt something (such as uncommitted changes or another running agent), the call fails and lists the warnings without changing anything — report them to the user and pass `force: true` only when the user agreed or the work is known to be disposable.

**`rename_workspace`** — `{ workspaceId?, title }`. Rename workspace (kept for backward compatibility; prefer `update_workspace` when also updating metadata).

## Workspace scripts

**`list_workspace_scripts`** — `{ workspaceId }`. Lists configured scripts with lifecycle, service port, proxy URLs, health, exit code, and terminal ID.

**`start_workspace_script`** — `{ workspaceId, scriptName }`. Starts one configured script through Paseo's managed workspace-script launcher and returns its status metadata.

**`stop_workspace_script`** — `{ workspaceId, scriptName }`. Stops a running script through its supervised terminal and returns the stopped status metadata.

## Agents

**`create_agent`** — required: `title`, `provider` (`<provider>/<model>`), `initialPrompt`. Optional: `workspaceId`, `detached`, `subscribe`, `settings`, `labels`. Returns `{ agentId, workspaceId, detached, subscribed, guidance, … }`.

Choose a model available in the target workspace. `list_profiles` reads the calling daemon’s profiles. `list_models` uses the calling agent’s working directory, even when you plan to pass a different `workspaceId` to `create_agent`. For workspace-specific models, call `list_models` from an agent in the target workspace.

Initial runtime settings live under `settings`: `modeId`, `thinkingOptionId`, and provider-specific `features`. Agent profiles are the preferred source for these values. For Codex fast mode, pass `settings: { features: { "fast_mode": true } }` when creating the agent.

Agent-scoped creation creates your subagent by default (`detached: false`). Pass `detached: true` to create an independent agent with no parent link, UI nesting, or archive cascade. On your own host, omit `workspaceId` to use your current workspace. On another host, first list or create a workspace with that `serverId`, then pass its `workspaceId` and the same `serverId` to `create_agent`. Placement never changes parentage.

Detach on an existing subagent is an explicit user action in the subagents track, not an agent tool; detaching also clears parent-bound subscriptions. A cross-workspace child remains your subagent even though it also appears as a normal tab in its workspace.

Agent-scoped `create_agent` defaults `subscribe` to `true` when attached (`detached: false`) and `false` when `detached: true`. Pass `subscribe` explicitly to override either default. Subscriptions are durable across turns and restarts.

**`subscribe_agent`** — `{ agentId, serverId? }`. Create a durable subscription to receive updates when an agent settles (idle with no active work or PR watches), errors, needs input, or closes while active.

**`unsubscribe_agent`** — `{ agentId, serverId? }`. Remove a durable subscription (idempotent).

**`list_agent_subscriptions`** — `{}`. List your active durable agent subscriptions.

**`update_agent`** — `{ agentId, name?, labels?, settings? }`. Use `settings` for runtime changes on an existing agent: `modeId`, `model`, `thinkingOptionId`, and provider-specific `features`. For Codex fast mode, pass `settings: { features: { "fast_mode": true } }`.

**`list_agents`** — list compact agent rows across the host (up to `limit`, default `20`, max `100`, with `totalCount` and `hasMore`). Filter by `query`, `workspaceId`, `cwd` (expands `~`), `statuses`, `labels`, `includeArchived`, or `includeBackground`. Omitting `cwd` searches the whole host, and `sinceHours` is removed.

**`archive_agent`** — `{ agentId }`. Interrupts if running, removes from active list.

### Agent delegation

- Create a managed child from its intended Paseo parent using agent-scoped `create_agent`. Use `workspaceId` to place the child in another workspace. If a provider-native child cannot confirm its Paseo caller scope, have the intended parent make the call.
- Read the created child on its host. Compare `get_agent_status` → `snapshot.labels["paseo.parent-agent-id"]` with the intended parent ID. If the relationship cannot be verified, report the child ID and observed state and pause creation retries until the existing child is accounted for.

## Sending prompts to agents

**`send_agent_prompt`** — `{ agentId, prompt, activeTurnBehavior? }`. Sends a follow-up to an existing agent and returns at once.

Leave `activeTurnBehavior` out unless you want non-default handling when the agent is mid-turn:

- `steer` (default): the agent reads the message at its next step and keeps working. If its provider cannot steer (or refuses steering mid-turn), the message waits until the turn ends instead of interrupting it.
- `queue`: wait until the running turn ends.
- `interrupt`: stop the running turn and start a new turn with the message.

Read `guidance` in the response. If your message is waiting for turn end and cannot wait, send a short `interrupt` follow-up instead of resending (agent follow-ups carry earlier agent-queued messages ahead of them).

A steer the agent has not read is lost if its turn stops or is interrupted, along with the messages it carried. For a message that must arrive, use `queue` or `interrupt`.

## Agent profiles and provider discovery

**`list_profiles`** — named launch bundles configured by the human. Before choosing how to launch a delegated agent, call this tool and read every profile's `notes`. When usage reporting is enabled, matching profiles reference the top-level `usage` map through `usageReportIds`; consider quota, balances, reset times, and staleness when choosing. Pick a named profile the user requested, or the profile whose notes best match the work.

There is no `profile` parameter on `create_agent`. Materialize the selected profile into the call:

- combine `provider` and `model` as the `provider/model` value for `create_agent.provider`
- copy `modeId` to `settings.modeId`
- copy `thinkingOptionId` to `settings.thinkingOptionId`
- copy `systemPrompt` to `settings.systemPrompt`
- copy `options` to `settings.features`

Omit absent values. Do not remember a selected profile or infer drift later; a profile is only launch configuration.

If no profile fits, or no profiles are configured, use the provider discovery tools below rather than guessing. Tell the user when you fall back because no configured profile fits.

**`list_providers`** — compact provider availability and modes.

**`list_models`** — full model list for one provider. Use only when you need model IDs or thinking options; the list can be large.

**`inspect_provider`** — compact provider capability and feature inspection. Required: `provider`; pass `cwd` when you are not in an agent-scoped session. Optional: `settings` with draft `model`, `modeId`, `thinkingOptionId`, and `features`.

Only set feature IDs returned by `inspect_provider`. For Codex fast mode, look for `fast_mode` and pass `settings: { features: { "fast_mode": true } }` to `create_agent` or `update_agent`.

## Schedules and heartbeats

**`create_schedule`** — starts a new agent on a cron cadence. Required: `prompt`, `cron`, `provider`. Optional: `timezone`, `name`, `cwd`, `archiveOnFinish`, `maxRuns`, `expiresIn`. Use when the recurring work should live in fresh agents. Runs archive their workspace when they end; pass `archiveOnFinish: false` when someone reads or answers the run afterward.

**`create_heartbeat`** — sends you a prompt on a cron cadence. Required: `prompt`, `cron`. Optional: `timezone`, `name`, `maxRuns`, `expiresIn`. Use for reminders, PR/build babysitting, and status checks that should return to this conversation.

**`delete_heartbeat`** stops it. MCP intentionally exposes no heartbeat update tool; delete and recreate when its task or cadence changes.

Schedules have the full list/inspect/update/pause/resume/run-once/log/delete surface. Heartbeats deliberately do not.

## Waiting

Attached subagents created with `create_agent` start with a durable subscription (`subscribe: true`) that notifies you when they settle (idle with no active work or PR watches), error, need input, or close while active — including across hosts.
`send_agent_prompt` never changes subscriptions and returns `subscribed: true | false`; call `subscribe_agent` if you want updates from an unsubscribed agent, and `unsubscribe_agent` to stop receiving them.
Finish your turn and wait for notifications instead of polling.

For product questions, setup, logs, version problems, or troubleshooting, use the **paseo-help** skill.
