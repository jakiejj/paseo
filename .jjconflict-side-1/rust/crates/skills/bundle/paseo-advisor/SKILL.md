---
name: paseo-advisor
description: Spin up one agent as an advisor for a second opinion on the current task. Use when the user says "advisor", "second opinion", or wants an outside take without delegating the work.
---

# Paseo advisor

One agent reads your situation and gives a judgment. You decide what to do; the advisor does not drive the work. Read the **paseo** skill first.

## Pick the provider

Use the provider the user names. Otherwise prefer a different provider from your own (`claude` or `codex`) so the opinion is fresh.

## Brief it

The advisor has no context. The prompt states:

- the question, sharply;
- what you considered and ruled out;
- relevant files by path (let it read them, do not paste);
- the ask: "Give me a recommendation, with reasoning."

End with:

```
This is analysis only. Do NOT edit, create, or delete any files. Do NOT write code.
```

## Run it

1. `agent_create` in your workspace with title `[Advisor] <topic>` and the briefing as `prompt`.
2. `agent_wait` until it is idle, then `agent_timeline_get` to read the answer.
3. Tell the user the advisor's verdict and your own recommendation.
4. `agent_archive` it, unless the user wants to keep asking it; then send follow-ups with `agent_prompt`.
