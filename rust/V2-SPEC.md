# v2 spec

v2 builds the items that [DESIGN.md "Later versions"](DESIGN.md#later-versions) and the [DAEMON-SPEC selection sheet](DAEMON-SPEC.md) defer. Each section gives the proposal, the API, why, and the cost, and a **Status** line says how the build differs. [API.md](API.md) is the source of truth for names and behavior as built.

Rules carried over from v1: no compatibility with Paseo (TS), every host runs the same build (D7), methods are defined once in the registry and appear on WebSocket, MCP and the CLI (D2), and no users or roles (D6).

## Summary

| ID  | Item                                       | Replaces                      | Priority  |
| --- | ------------------------------------------ | ----------------------------- | --------- |
| V1  | Fork, seed and handoff                     | spec 2.20                     | P1        |
| V2  | Shared threads                             | spec 2.21                     | P1        |
| V3  | Checkpoints and rewind, for any provider   | spec 2.14, D4 file rewind     | P1        |
| V4  | App stages 2 and 3, generated client types | D10, D2 TypeScript generation | P1        |
| V5  | Mobile direct ET and native zstd decode    | DAEMON-SPEC 6.6, D1           | P2        |
| V6  | Terminals survive a daemon restart         | spec 4.2, D7 `pty-holder`     | P2        |
| V7  | GitHub forge and change-request watches    | spec 3.8a, 3.8d               | P2        |
| V8  | Moving a workspace between hosts           | D11                           | P2        |
| V9  | Steering and background tasks              | spec 2.3 steer, 2.15, D4      | P3        |
| V10 | Several clusters in the app                | D11                           | P3        |
| V11 | Lifecycle hooks (instead of plugins)       | D8, spec 7.4                  | P3        |
| V12 | Small deferred items                       | various                       | as needed |

Stays deferred past v2: Raft for the cluster record (V10 explains why), native Claude and Codex adapters for anything V3 and V9 do not need, and local speech models (7.3).

---

## V1. Fork, seed and handoff

**Status:** done. `agent.fork` also takes `mode`, `prompt` and `title`, and `at_rev` defaults to the latest item. A handoff to another host needs `to.workspace_id` on that host; without `to.host` it stays in the source's workspace.

**Proposal:** a new agent can start from another agent's transcript, on any provider and any host in the cluster.

- `agent.create` takes `seed: {agent, up_to_rev?, mode?}`. `agent` is host-qualified (`h_laptop/a_12`), so the source can be on another host; the creating host reads it with `agent.timeline.get` along the cluster route. `up_to_rev` defaults to the latest item. `mode` is `full` (default) or `summary`.
- `agent.fork {id, at_rev, provider?, model?, worktree?}` is `agent.create` with the source's workspace, provider and model as defaults and `seed` set. With `worktree: true` it creates a worktree from the source workspace's current branch HEAD.
- `agent.handoff {id, to: {provider?, model?, host?, workspace_id?}}` is a fork at the latest rev followed by archiving the source. A handoff to another host needs `to.workspace_id`. The source's timeline gets a system notice naming the new agent.
- The new agent's timeline starts with a `seeded_from {agent, rev, mode}` item, so the app can link back.
- **The user picks the mode each time.** The fork and handoff sheet shows the transcript size and offers `full` or `summary`; `full` is preselected. Agents calling over MCP pass `mode` the same way.

**Transcript rendering:** the daemon renders timeline items to Markdown (user and assistant text verbatim, tool calls as one line each with their title and status, tool output cut to its first and last 20 lines) and sends it as an ACP embedded resource in the first prompt, followed by the user's prompt. The renderer lives in `crates/agents` and is also used for MCP `agent.timeline.get {format: "markdown"}`.

**Size limit:** `[agents] seed_max_chars` (default 200 000, about 50k tokens). Over the limit, `full` keeps the newest items verbatim up to the limit and replaces the older ones with a 2.17 summary. Without an LLM key, the older items are dropped and a notice says how many.

**Why:** priority P1 in v1 planning. It also covers "continue in another provider" and is the second half of V8.

**Cost:** ~0.6k Rust. The new agent gets the transcript, not the provider's internal state, so long-running tool context (cached file reads, compaction) is lost. Say so in the fork UI.

## V2. Shared threads

**Status:** done as proposed, including the addressable prompt queue (`agent.queue*`) and the `agent.queue` topic.

**Proposal:** a thread is a daemon-owned message list that the user and several agents post into. Each agent keeps its own conversation; the thread is where they coordinate.

- **Storage:** `threads(id, title, workspace?, created_by, archived, created_at)` and `thread_posts(thread, seq, author_kind, author_id, author_name, text, mentions, created_at)`. A thread lives on the host that created it; its ID is host-qualified and every other host reaches it through the cluster route.
- **Methods:** `thread.create {title, workspace?, members?}`, `thread.list`, `thread.get {id, after_seq?, limit?}`, `thread.post {id, text, mentions?}`, `thread.join` / `thread.leave {id, agent}`, `thread.archive`. Topic `thread` resumes from `seq`. `thread.wait {id, after_seq, timeout}` blocks until a new post, for agents (same shape as `agent.wait`).
- **Delivery:** posting never interrupts an agent. A post that mentions an agent (`@a_12`, or a member's name) queues a prompt to that agent through the normal prompt queue: "New post in thread _title_ from _author_: …, reply with `thread.post`". Posts without mentions are only read on `thread.get` or `thread.wait`.
- **Promote:** the user can promote any queued prompt, from a thread or typed: it cancels the running turn without dropping the rest of the queue, and the promoted prompt runs next. This needs queued prompts to be addressable, which v1 lacks: `agent.prompt` returns a `prompt` id with `{queued, position}`, `agent.queue {id}` lists queued prompts, `agent.queue.promote {id, prompt}` promotes one and `agent.queue.remove {id, prompt}` drops one. Promotion is client-only (agent tokens cannot call it), so an agent cannot interrupt another. With V9 steering, promote steers instead of cancelling when the agent has the `steer` capability.
- **Attention:** a post that mentions the user, or any post in a thread the user created while no client is watching it, adds an `attention` row.
- **Agent tokens:** an agent may read and post in threads it is a member of, and create threads. Creating a thread makes the creator and its listed members (which must be within its token scope: itself and its children) members.

**Why:** priority P1. Replaces Paseo's dropped `chat/*` with something tied to agents and the cluster.

**Cost:** ~1k Rust plus a thread screen in the app (list, posts, composer; reuse the timeline renderer for Markdown).

## V3. Checkpoints and rewind, for any provider

**Status:** done. A restore refuses while an agent in the workspace is `running` or `blocked`.

**Proposal:** the daemon takes file checkpoints only when the user or an agent asks for one, never automatically. Restoring files and rewinding a conversation are separate actions; neither does the other. Both work for every ACP provider.

- **Checkpoint:** `workspace.checkpoint {workspace, label?}`, in a git workspace, writes the working tree (tracked and untracked, honouring `.gitignore`) to a tree object through a temporary index (`GIT_INDEX_FILE=… git add -A && git write-tree`), makes a commit object whose parent is HEAD, and stores it under `refs/paseo/checkpoints/<workspace>/<id>`. Nothing touches the user's index, stash or branch. Agents call it over MCP for their own workspace, for example before a risky refactor.
- **Storage:** `checkpoints(id, workspace, label, commit, created_by, created_at)`. Refs are deleted with the checkpoint or when the workspace is archived.
- **Methods:** `workspace.checkpoints {workspace}` lists them. `workspace.checkpoint.delete {id}`. `workspace.restore {id}` sets the working tree to the checkpoint (`git read-tree` + `checkout-index` through a temporary index, then deletes files the checkpoint lacks and the current tree has). It first takes a checkpoint labelled "before restore", so a restore can be undone, and refuses with `conflict` while any agent in the workspace runs a turn. `git.diff` gains `{from_checkpoint, to_checkpoint}`, where either side may be the working tree.
- **Conversation rewind:** `agent.rewind {id, rev}` archives the agent and forks it at `rev` (V1) in the same workspace, leaving files alone. Every agent reports the `rewind` capability, so the reserved method stops returning `unsupported`.
- **Shared workspaces:** several agents may share a workspace (D5). A restore changes the files under all of them; the app names the agents in the workspace before confirming.

**Why:** gives rewind to every provider for ~0.6k Rust, and removes the main reason for a native Claude adapter (D4's largest risk). Taking checkpoints on request keeps the cost off every turn.

**Cost:** one `git add -A` per checkpoint, slow in huge trees; run it in the git scheduler's high lane. Non-git workspaces have no checkpoints.

## V4. App stages 2 and 3, generated client types

**Status:** done, with one deviation: the stage 1 adapter stays as the connection and the old client's calls. Every topic goes through the subscription store (`packages/app/src/subscriptions`) and the adapter holds no subscriptions. `host-runtime`, `session-store`, `directory-sync` and `replica-cache` remain because the same app still serves the TypeScript daemon. The generated client is `rust/client-ts` (`@paseo-rs/client`); the v2 UI is in `packages/app/src/rust-v2`.

**Proposal:** finish D10. The stage 1 adapter goes away.

- **Generated types:** a `paseo-codegen ts` command writes TypeScript types and a typed `call()` / `subscribe()` client from the registry's `schemars` schemas. CI fails if the checked-in output differs. This is the D2 piece v1 skipped.
- **Stage 2:** move the UI's types into `app/src/view-models/`, mapped from the generated wire types.
- **Stage 3:** one generic subscription store keyed by `(host, topic, params)`, replacing `host-runtime`, `session-store`, `directory-sync` and `replica-cache`, one area at a time in this order: agents and attention, timeline, workspaces and git, terminals, files. Each area deletes its adapter code when it moves.
- **UI added:** fork/handoff (V1), threads (V2), checkpoints, restore and rewind (V3).

**Why:** the adapter emulates old resync behavior and is where v1's client bugs come from. New v2 UI should be built on the store, not the adapter.

**Cost:** the largest v2 item: about 25k lines of app client and data layer replaced, and type churn across ~330 files.

## V5. Mobile direct ET and native zstd decode

**Status:** done. The native side is the app's `paseo-et-tunnel` module; it builds without the ET SDK, and then only TCP and zstd work.

**Proposal:**

- The app opens ET itself through the `et-tunnel-sdk` Swift and Kotlin packages (already built and verified), instead of needing a port forward. Saved hosts store `et://` addresses; the SSH key lives in the platform keychain; host keys are pinned on first use.
- The app issues its own client token over the same SSH session (`paseo token issue --name …`, D6), so pairing by QR is only needed for browsers.
- A native module decodes zstd frames; the daemon then offers zstd to mobile clients. Deflate stays for web.
- The CLI and cluster links link `et-tunnel-sdk` too, so `paseo cluster join et://…` works without a manual `et -t`.

**Why:** remote access on the phone without an extra app or a tunnel is the product's main promise.

**Cost:** native module work on two platforms; key management UI.

## V6. Terminals survive a daemon restart

**Status:** done. The holder's socket is `pty-<version>.sock` in `$PASEO_RS_HOME`. `paseo daemon stop --kill-terminals` also ends every holder's terminals; the desktop app passes it when it quits with "keep the daemon running" off.

**Proposal:** D7's `pty-holder`, with one change: its protocol is versioned, because updating the binary while the holder runs is the normal case.

- `paseo pty-holder` runs as its own process, started by the daemon on first use and detached from it. It owns PTYs and a ring buffer per terminal (1 MiB) and nothing else. Unix socket `$PASEO_RS_HOME/pty-<version>.sock`, mode 0600; the version in the name lets an old and a new holder run side by side across an upgrade.
- Operations: `hello {version}`, `create {cmd, args, cwd, env, size}`, `write`, `resize`, `read {id, from_offset}` (streams), `kill`, `list` (with exit status).
- The emulator stays in the daemon. On start, the daemon lists the holder's terminals and rebuilds each headless mirror by replaying the ring buffer, so `terminal.output` resumes by byte offset as before.
- **Upgrade:** a daemon that finds a holder with a different version keeps using it (the operations above never change meaning; new ones are added) and starts new terminals in a new holder. The old holder exits when its last terminal does.
- Terminal metadata moves to a `terminals` table, so titles and workspaces survive too.

**Why:** a daemon update currently kills every open terminal, including long-running dev servers.

**Cost:** ~1.5k Rust. One more process to account for in `paseo daemon status`.

## V7. GitHub forge and change-request watches

**Status:** done. `forge.pr.create` also takes `base`; the poll intervals are `[forge] status_poll_secs` and `watch_poll_secs`.

**Proposal:** GitHub through `gh`, the same approach as Paseo. GitLab and Gitea stay dropped.

- Methods: `forge.status {workspace}` (PR for the branch, checks, review state), `forge.pr.create {workspace, title?, body?, draft?}` (title and body from 2.17 when omitted), `forge.pr.merge {workspace, method}`.
- Topic `forge.status`, refreshed by polling `gh` every 60 s while subscribed and after every push.
- Change-request watch: `workspace.update {auto_archive_on_merge: true}` archives the workspace (and its worktree) when its PR merges. Watches run while the daemon runs, polling every 5 minutes.
- The capability is reported per host: `gh` on `PATH` and authenticated.

**Why:** the commit, push and merge buttons in v1 stop one step short of the PR.

**Cost:** ~2k Rust; parsing `gh --json` output.

## V8. Moving a workspace between hosts

**Status:** done. Progress shows on the target's `clone` topic. The bundle travels on the internal `workspace.move.bundle` topic, which the target resumes by byte offset.

**Proposal:** `workspace.move {workspace, to_host, carry_uncommitted?, archive_source?}` with no shared remote needed.

1. On the source: if `carry_uncommitted`, commit the working tree to a temporary ref the way V3 takes a checkpoint. Write a `git bundle` of the branch (and that ref) relative to the project's default branch.
2. Stream the bundle over the cluster link on a binary channel.
3. On the target: find the project with the same remote URL (needs V12 "projects keyed by remote"; if there is none, clone it first with `project.clone`), fetch the bundle, create a worktree on the branch, and apply the temporary ref's tree if present.
4. Agents do not move. The app offers to start an agent in the new workspace seeded from the old one (V1).

**Why:** asked for during v1 design; the workaround (push, pull, re-create) loses uncommitted work.

**Cost:** ~1k Rust. Large bundles take a while over hop-routed links; show progress on the `clone` topic.

## V9. Steering and background tasks

**Status:** steering is done over ACP's steering extension, which `claude-agent-acp` and `codex-acp` both support, so no native adapter was built. `agent.task.stop` still returns `unsupported`: the adapters publish task ids only to JetBrains AIR clients.

**Proposal:** ask for them in ACP first; add a native adapter only for a provider whose ACP adapter still lacks them when V1–V8 ship.

- Track the ACP spec for in-turn messages and task control. If ACP adds them, implement them in `crates/provider/src/acp.rs` and the reserved `agent.steer` and `agent.task.stop` light up for every provider that supports them.
- Otherwise, the first native adapter is Codex through `codex app-server` (documented JSON-RPC with `turn/steer`), behind the ACP-shaped trait D4 describes. Claude follows only if needed, since its control protocol is undocumented.

**Why:** with V3 covering rewind, steering is the remaining reason for native adapters, and the queue-on-turn-end fallback already works.

**Cost:** zero if ACP gets there; ~4k Rust per native adapter otherwise.

## V10. Several clusters in the app

**Status:** done. One daemon change came with it: `cluster.join` renames a member whose name a live member already has to `<name>-2`, `-3`, …, so the app and `--host` tell them apart.

**Proposal:** the app keeps a list of clusters, each with its entry addresses and client token, and a switcher in the sidebar. The agent list and attention merge across the clusters the app is connected to. Daemon: no change (a host belongs to one cluster in any version).

Raft stays deferred. Last-write-wins has not caused a problem in v1, and Raft would stop writes on a cluster of laptops that sleep. Revisit if two hosts are seen disagreeing about membership.

**Cost:** client only; small once V4's store is keyed by host.

## V11. Lifecycle hooks instead of a plugin runtime

**Status:** done. Each hook may be one command or a list, `PASEO_HOOK` names the event, and `[hooks]` is gated by project trust like the other command sections.

**Proposal:** no plugin runtime in v2 either. Add shell hooks in project config, next to `worktree.setup`, gated by project trust like the rest of the file:

```toml
[hooks]
agent_finished = "scripts/notify.sh"   # env: PASEO_AGENT, PASEO_WORKSPACE, PASEO_STATUS
turn_finished = "…"
workspace_archived = "…"
```

Hooks run with a 60 s timeout, their output goes to the daemon log, and a failure never blocks the event. Anything bigger than a hook connects as a client (D8).

**Why:** covers the automation people used plugins for, with nothing new to secure. A UI plugin system would need an app bundle loader, which is the 9k lines D8 dropped.

## V12. Small deferred items

Take these as needed; each is under a day.

**Status:** every row is done. `Project.remote` keeps a local path or `file://` remote verbatim (apart from a trailing `/`) instead of normalizing it like a URL.

| Item                                    | Proposal                                                                                                                                                                                                                                                                                                                                                                     |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Schema version check                    | v1 databases are not upgraded. v2 sets `PRAGMA user_version`; a daemon that finds another version renames `paseo.db` to `paseo.db.<version>.bak` and starts empty, logging the rename. Cluster membership and tokens live in that database, so re-create or re-join the cluster and re-issue tokens after upgrading. Ordered migrations wait until a release must keep data. |
| Timeline search                         | FTS5 over timeline text; `agent.search {query, workspace?}` across agents on one host, merged across hosts in the app.                                                                                                                                                                                                                                                       |
| Projects keyed by remote                | A project records its normalized remote URL; two clones of one remote stay two projects but are matched by remote for V8.                                                                                                                                                                                                                                                    |
| Detect sessions continued outside Paseo | Watch Claude and Codex session stores for adopted sessions and import new turns.                                                                                                                                                                                                                                                                                             |
| Archive undo                            | `workspace.unarchive` while the worktree directory still exists, and agents likewise.                                                                                                                                                                                                                                                                                        |
| Unix socket listener (`serve_stream`)   | Local CLI over a 0600 socket, so local callers need no token (D6 "Open").                                                                                                                                                                                                                                                                                                    |
| Provider profiles                       | Named sets of model, mode and options per provider, chosen at `agent.create`.                                                                                                                                                                                                                                                                                                |
| Compile features out                    | D2's Cargo feature per optional crate, once some host wants a smaller build.                                                                                                                                                                                                                                                                                                 |

---

## Order

1. **v2.0:** V1, V3, V2, then V4 (app work starts with generated types, in parallel with V1).
2. **v2.1:** V5, V6, V7.
3. **v2.2:** V8, V10, V11, and V9 depending on ACP.

## Selection sheet

| ID  | Item                          | KEEP | DROP / later |
| --- | ----------------------------- | ---- | ------------ |
| V1  | Fork, seed and handoff        | [x]  | [ ]          |
| V2  | Shared threads                | [x]  | [ ]          |
| V3  | Checkpoints and rewind        | [x]  | [ ]          |
| V4  | App stages 2 and 3            | [x]  | [ ]          |
| V5  | Mobile direct ET, zstd decode | [x]  | [ ]          |
| V6  | Terminals survive restart     | [x]  | [ ]          |
| V7  | GitHub forge                  | [x]  | [ ]          |
| V8  | Move workspace between hosts  | [x]  | [ ]          |
| V9  | Steering, background tasks    | [x]  | [ ]          |
| V10 | Several clusters in the app   | [x]  | [ ]          |
| V11 | Lifecycle hooks               | [x]  | [ ]          |
| V12 | Small items (mark per row)    | [x]  | [ ]          |

## Open questions

Decided 2026-11-30:

- **v1 data:** wiping is allowed; see "Schema version check" in V12.
- **Seed mode:** the user picks `full` or `summary` for each fork or handoff (V1).
- **Thread delivery:** queued by default; the user can promote a queued prompt (V2).
- **Checkpoints:** taken only on request; restoring files and rewinding a conversation are separate actions (V3).
- **Terminal holder:** the full `pty-holder` (V6) is built in v2.1, with old and new holders side by side after an update. Detaching scripts with `nohup` and a log file was considered: it keeps processes alive but gives them no PTY and no input.
- **Scope:** every item in the selection sheet is in v2.
