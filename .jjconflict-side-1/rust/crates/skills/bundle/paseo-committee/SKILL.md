---
name: paseo-committee
description: Form a committee of two agents to step back, find the root cause and produce a plan. Use when stuck, looping, tunnel-visioning, or facing a hard planning problem.
---

# Paseo committee

Two agents from different providers plan in parallel with fresh context. Read the **paseo** skill first.

## Rules

- No edits. Every prompt to a member ends with:

  ```
  This is analysis only. Do NOT edit, create, or delete any files. Do NOT write code.
  ```

- Do not hurry them. Reasoning can take 15 to 30 minutes; `agent_wait` again on timeout.

## Workflow

1. Write one problem-level prompt: the goal, what was tried and why it failed, relevant file paths, constraints.
2. `agent_create` two members, one `claude` and one `codex`, titled `[Committee] <task>`, with the same prompt.
3. `agent_wait` on both, then read each answer with `agent_timeline_get`.
4. Where they disagree, send each one the other's argument with `agent_prompt` and wait again.
5. Repeat until they converge.

Give the user the consensus plan, where the members diverged and how that was resolved. Archive both members.
