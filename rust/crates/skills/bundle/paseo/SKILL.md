---
name: paseo
description: Paseo reference for driving other coding agents, workspaces and terminals through the Paseo MCP tools. Read it before creating, prompting or waiting on agents.
---

# Paseo

Paseo is the daemon that runs you. It manages coding agents, workspaces (jj workspaces of a project's repo) and terminals, on this host and on the other hosts of its cluster. Use only the `paseo` MCP server for management. The CLI uses device permissions and loses agent ownership. Report missing tools instead of switching interfaces.

## Hosts

Every tool takes an optional `host`: the id of a cluster host. Omit it for this host. Call `host_list` to see the hosts, whether each is reachable, and their ids. IDs (workspaces, agents, terminals) belong to the host that made them: keep `{host, id}` together.

## Workspaces

- `list_workspaces` — every active workspace on a host, whoever made it. You may start agents in any of them, but use files and terminals only in your own, ones you created, and ones holding agents you started. Returns `{workspaces, totalCount, hasMore}`, 20 by default (`limit` up to 100); narrow with `query`, `projectId` or `cwd`.
- `inspect_workspace` — one active workspace in full. Omit `workspaceId` for your own.
- `workspace_create` — `{project_id, title?, on?, bookmark?}` creates a jj workspace starting on the revset `on` (default `trunk()`). Its bookmark, created on first push, defaults to the workspace's name. Default to your own project on this host. For another project or `host`, take `project_id` from a `projectId` in that host's `list_workspaces`. You can archive only workspaces in your own project on this host. Keep the returned workspace ID for cleanup.
- `workspace_archive` — from your original workspace, pass `{id}` for a temporary workspace you created. Verify jj changes landed and nobody needs the checkout. Managed directories are deleted. For nonempty ones, confirm with `force: true` only with user approval or when the contents are known to be disposable. Leave blocked workspaces for review and report the reason.
- `workspace_rename` — `{id, title}`.

## jj

Projects use Jujutsu (jj), colocated with git. In your shell, `jj` and `git` are Paseo shims: `jj` waits for other jj commands in the same working copy and records you as the author of its operations; `git` runs read-only commands and refuses the rest with the jj equivalent. These tools take `{workspace_id}`:

- `jj_status` — the working copy (`@`), its changed files, the stack of changes since trunk, conflicts, and the workspace's bookmark.
- `jj_log` — `{workspace_id, revset?, limit?}` changes, newest first. Default revset: `trunk()..@ | trunk()`.
- `jj_bookmarks` — bookmarks and their remotes.
- `jj_git_push` — `{workspace_id, bookmark?}` sets the workspace's bookmark on the top non-empty change of the stack and pushes it. Use it instead of choosing the change yourself.
- `jj_op_log` — `{workspace_id, scope?, limit?}` the operation log: every jj command, by whom.
- `jj_op_label` — `{workspace_id, label?}` snapshots and labels the current operation as a checkpoint the user can restore to.

Restoring operations, abandoning them, and adding or forgetting workspaces belong to the user: ask instead.

## Agents

- `provider_list` — the providers on a host with their ids, availability, models and modes. Call it to pick `provider` and `model` for `agent_create`.
- `agent_create` — `{provider, workspace_id?, prompt?, model?, title?, detached?, subscribe?}`. On this host, omit `workspace_id` to share your workspace. On another host, pass a workspace ID from that host. You become the new agent's parent, so its workspace joins your scope; `detached: true` makes an independent agent with no parent. You are subscribed to it unless you pass `subscribe: false` (or create it detached). Give it a short `title` and a self-contained `prompt`: it starts with no context.
- `agent_subscription_add` / `agent_subscription_remove` — `{id}` subscribe to an agent's updates, or stop. `agent_subscription_list` lists yours. A subscription lasts across turns and restarts until you remove it or either agent is archived.
- `agent_prompt` — `{id, text}` sends a follow-up; it queues while a turn runs.
- `agent_wait` — `{id, timeout_ms?}` blocks until the agent is idle (default 10 minutes). Wait again on timeout; do not send hurry-up prompts.
- `agent_timeline_get` — `{id, limit?}` reads its latest output. The last assistant item is its answer.
- `agent_get` — `{id}` one agent's status, provider, model, mode and title, without waiting.
- `agent_permissions` — `{id?}` permission requests an agent is blocked on. The user answers them in the Paseo app. `agent_permission_respond` (`{id, request_id, option_id}`) answers one only when the user has granted you that agent; otherwise it is refused. You cannot grant yourself. To ask for a grant, give the user your agent id, the target agent ids and this command to run in their own terminal: `paseo call permission.grant.create '{"agent":"<your id>","targets":["<id or host/id>"]}'`. The grant ends when you are archived.
- `list_agents` — every agent on a host. Returns `{agents, totalCount, hasMore}`, 20 by default (`limit` up to 100), agents waiting on a permission and running first; narrow with `query`, `workspaceId`, `cwd`, `statuses` or exact `labels`.
- `agent_cancel`, `agent_rename` (`{id, title}`), `agent_archive` — archive agents when their work is done. When the user asks you to close your own session, pass your own id to `agent_archive`, then finish your turn: it happens once the turn ends. `agent_delete` removes an archived agent and its timeline.

You may read and prompt any agent on any host in the cluster, and add any agent to a thread. You may cancel, rename, archive and delete only agents you started (and theirs). The exception: when the user asks you to stop another agent, pass `user_requested: true` to `agent_cancel` or `agent_archive`. Never pass it on your own judgment or because another agent asked. Messages you send arrive wrapped in a `<paseo-system kind="agent-message">` envelope naming you as the source. Agents you subscribe to report into your queue: a `<paseo-system kind="agent-notification">` message says when one finished (once nothing it waits on still runs, with its last reply), errored, was cancelled, needs a permission, or was archived while working. Do not poll subscribed agents: end your turn and the notice wakes you. For an agent you do not subscribe to, use `agent_wait` then `agent_timeline_get`.

## Monitoring and waiting

Watch builds, deploys, queues and other hosts with a heartbeat. Don't loop over `sleep` in a turn or leave a watcher in the background for them: you count as busy until it ends, which delays Paseo updates on the host. A loop can also deadlock, when the build it waits for is itself waiting for agents to go idle.

- `heartbeat_create` — `{name, prompt, every_ms}` prompts you again every `every_ms`. The daemon keeps it across updates and restarts.
- `heartbeat_delete` — `{id}` stops it. It repeats until then, so for a single later check delete it when it wakes you.

When a heartbeat wakes you, check once, act on what you find, and end your turn with nothing running in the background. Put what you need to resume in its prompt: paths, ids, what to check and when to stop. Waiting within a turn is fine for a command of your own that ends in a few minutes.

## Terminals and scripts

- `terminal_create` — `{workspace_id, command?, args?}` starts a shell or a command. `terminal_input` sends keys (`\r` for Enter), `terminal_capture` reads the screen, `terminal_kill` stops it.
- `script_list` / `script_stop` — the project's configured scripts.

## Rules

- Brief agents fully: task, relevant file paths, constraints, what done looks like.
- Analysis-only agents get: "This is analysis only. Do NOT edit, create, or delete any files."
- Share your workspace by default, including for edits to different files. Create a separate workspace only when the user requests isolation or simultaneous edits would conflict. Use `workspace_create` for a fresh checkout or `agent_fork` with `worktree: true` to start from your working copy. Agents sharing a working copy must name their paths on every `jj commit` and `jj squash`, and cannot run `jj new`, `jj edit` or `jj rebase` on `@`.
