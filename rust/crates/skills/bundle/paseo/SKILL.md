---
name: paseo
description: Paseo reference for driving other coding agents, workspaces and terminals through the Paseo MCP tools. Read it before creating, prompting or waiting on agents.
---

# Paseo

Paseo is the daemon that runs you. It manages coding agents, workspaces (git checkouts and worktrees) and terminals, on this host and on the other hosts of its cluster. You reach it through the `paseo` MCP server.

## Hosts

Every tool takes an optional `host`: the id of a cluster host. Omit it for this host. Call `host_list` to see the hosts, whether each is reachable, and their ids. IDs (workspaces, agents, terminals) belong to the host that made them: keep `{host, id}` together.

## Workspaces

- `workspace_list` — the workspaces you may use: your own, ones you created, and ones holding agents you started.
- `workspace_create` — `{project_id, branch?, base?, title?}` makes a git worktree on a new branch. Use it to isolate work you hand to another agent. You may only target your own project.
- `workspace_rename` — `{id, title}`.

## Agents

- `provider_list` — the providers on a host with their ids, availability, models and modes. Call it to pick `provider` and `model` for `agent_create`.
- `agent_create` — `{workspace_id, provider, prompt?, model?, title?}`. You become the new agent's parent, so its workspace joins your scope. Give it a short `title` and a self-contained `prompt`: it starts with no context.
- `agent_prompt` — `{id, text}` sends a follow-up; it queues while a turn runs.
- `agent_wait` — `{id, timeout_ms?}` blocks until the agent is idle (default 10 minutes). Wait again on timeout; do not send hurry-up prompts.
- `agent_timeline_get` — `{id, limit?}` reads its latest output. The last assistant item is its answer.
- `agent_get` — `{id}` one agent's status, provider, model, mode and title, without waiting.
- `agent_permissions` — `{id?}` permission requests your agents are blocked on. You cannot answer them: the user does, in the Paseo app.
- `agent_list`, `agent_cancel`, `agent_rename` (`{id, title}`), `agent_archive` — archive agents when their work is done. `agent_delete` removes an archived agent and its timeline.

You may prompt, cancel, rename, archive and delete only agents you started (and theirs). Messages you send arrive wrapped in a `<paseo-system kind="agent-message">` envelope naming you as the source. Agents you start cannot prompt you back: they report by finishing their turn, so read their answer with `agent_wait` then `agent_timeline_get`.

## Terminals and scripts

- `terminal_create` — `{workspace_id, command?, args?}` starts a shell or a command. `terminal_input` sends keys (`\r` for Enter), `terminal_capture` reads the screen, `terminal_kill` stops it.
- `script_list` / `script_stop` — the project's configured scripts.

## Rules

- Brief agents fully: task, relevant file paths, constraints, what done looks like.
- Analysis-only agents get: "This is analysis only. Do NOT edit, create, or delete any files."
- Two agents editing the same checkout collide. Give writers their own worktree.
