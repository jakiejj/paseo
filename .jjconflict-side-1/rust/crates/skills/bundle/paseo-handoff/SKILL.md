---
name: paseo-handoff
description: Hand off the current task to another agent with full context. Use when the user says "handoff", "hand this to", or wants to pass work to another agent.
---

# Paseo handoff

Transfer the task, its context, decisions and failed attempts to a fresh agent. It starts with no context, so the prompt is a self-contained briefing. Read the **paseo** skill first.

## Choose

- **Provider:** the one the user names, else `claude` or `codex` as fits the work.
- **Place:** "in a worktree" → `workspace_create` with a short branch named after the task; otherwise your current workspace.

## The briefing

```
## Task
[Imperative description.]

## Context
[Why this task exists.]

## Relevant files
- `path/to/file` — [what it is and why it matters]

## Current state
[What is done, what works, what does not.]

## What was tried
- [Approach] — [why it failed or was dropped]

## Decisions
- [Decision — rationale]

## Acceptance criteria
- [ ] [Criterion]

## Constraints
- [Must-not / must-preserve]
```

Keep the user's intent exact: investigate-only means "DO NOT edit files"; a fix means "implement the fix".

## Launch

`agent_create` with title `[Handoff] <task>`, the briefing as `prompt`, and the chosen `workspace_id`. Tell the user the agent id, its host and workspace. Do not wait for it to finish.
