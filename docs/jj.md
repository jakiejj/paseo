# jj

Paseo RS (the Rust daemon in `rust/` and the RS app in `packages/app/src/rust-v2`) runs on [Jujutsu](https://jj-vcs.github.io/jj/). This doc is the design: what the daemon does with jj, the API and app views that replace the git ones, how workspaces are created, what agents are told, and how the work splits. Chunks 7 and 8 of the [work breakdown](#work-breakdown) are not built yet: the forge and `workspace.move` still read git branches. The TS daemon is unaffected.

RS is a new project, so nothing here keeps compatibility with the TS daemon or with RS's own git-era API.

## Decisions

| #   | Decision                                                                                                                                                                                                                  | Why                                                                                                                                                          |
| --- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 1   | jj is required. Paseo opens jj repos and plain directories; a git repo without `.jj` is refused, and you convert it yourself with `jj git init --colocate`. Remotes and forges go through `jj git fetch` / `jj git push`. | One model everywhere, and Paseo never changes a repo's VCS on its own. Colocation keeps `.git`, so `gh`, editors and build scripts that read git still work. |
| 2   | Paseo workspaces can share a checkout. New jj workspaces use `jj workspace add` and the cheapest copy method the filesystem offers.                                                                                       | Workspaces share one repo and op log; a new workspace costs a directory clone, not a fetch.                                                                  |
| 3   | History is jj-shaped: changes, change ids, descriptions, bookmarks, first-class conflicts, the operation log. Checkpoints are labelled operations.                                                                        | No staging area, no branch switching, no stash; the app shows what jj has.                                                                                   |
| 4   | Agents are told to use jj, and a `jj` and `git` shim on their `PATH` serialize jj per working copy and refuse mutating git.                                                                                               | jj snapshots on every command; two unserialized jj commands in one working copy diverge (measured below).                                                    |
| 5   | The daemon drives the `jj` CLI with `json()` templates. It does not link `jj-lib`.                                                                                                                                        | See [CLI, not jj-lib](#cli-not-jj-lib).                                                                                                                      |
| 6   | VCS does not go behind a `paseo-plugin` trait.                                                                                                                                                                            | jj is the only implementation. A trait with one impl is a seam nobody uses; the forge stays its own crate as it is today.                                    |
| 7   | Hosts run git ≥ 2.42. Bakery runs a source build in `/usr/local` (Debian bookworm and its backports stop at 2.39).                                                                                                        | Colocated secondary workspaces need it; without it `rg`, `gh` and `git rev-parse` break inside them.                                                         |
| 8   | Agents may share a working copy; the shims serialize jj and refuse commands that would sweep another agent's edits.                                                                                                       | Forcing a workspace per agent costs a directory per agent for little gain once writes are serialized.                                                        |
| 9   | Populate brings ignored files along, including `.env`.                                                                                                                                                                    | A new workspace should run like a copy of the folder.                                                                                                        |
| 10  | The daemon abandons unlabelled snapshot operations older than 30 days (`jj op abandon`); labelled operations (checkpoints) stay forever.                                                                                  | Snapshots pile up with every jj command; checkpoints are what people restore to.                                                                             |
| 11  | v1 restore is per-file ("restore files") plus repo-wide operation restore. Whole-stack restore for one workspace waits.                                                                                                   | Repo-wide restore already covers the rare whole-stack case; per-workspace stack restore needs its own conflict handling.                                     |
| 12  | Migration drops pre-jj git checkpoints.                                                                                                                                                                                   | They only exist in the RS dogfood store; converting them costs more than they are worth.                                                                     |

The jj terms used below and in the UI (Change, Stack, Bookmark, Operation, Checkpoint) are defined in [glossary.md](glossary.md).

## Architecture

### Crates

A new crate, `rust/crates/jj` (`paseo-jj`), owns every jj and git process the daemon runs. It replaces `workspaces/src/git.rs`, the raw git in `forge/src/lib.rs:513`, `agents/src/seed.rs:778` and `transfer.rs:266`. It keeps git.rs's lanes (high, normal, background, network), timeouts and spawn rate limit.

- Every command runs as `jj --no-pager --color never --config ui.paginate=never ...` with the workspace root as `-R`.
- Output is parsed from `json()` templates, never from human output. `json(self)` works for commits and operations; lists are built as `"[" ++ xs.map(|x| json(x.name())).join(",") ++ "]"`, because `json()` does not take a template list. Patches come from `jj diff --git`, which the existing diff parser in `git.rs:773` already reads.
- The crate checks `jj --version` at startup against a tested range (minimum 0.48: op `workspace_name`, recorded workspace roots, colocated workspaces). A missing or too-old jj leaves the daemon running, and `project.open` answers `failed_precondition` with the install hint. `jj.doctor` reports it.
- git stays for three daemon-internal jobs where jj has no equivalent: `git clone --progress` (for its progress lines, then `jj git init --colocate`), `git bundle` for `workspace.move`, and `git clone --depth 1` for `skill.add`, which downloads a skill and is not a project. All three run inside `paseo-jj`.

`workspaces` keeps projects, workspaces, files, setup and the watcher, and calls `paseo-jj` for anything VCS. `forge`, `agents` (seeding) and `transfer` call `paseo-jj` too.

### CLI, not jj-lib

`jj-lib` is on crates.io and would save a process per call. Use the CLI anyway:

- **API stability.** `jj-lib` is 0.x and breaks every monthly release: 14 releases from 0.36 (Dec 2025) to 0.48 (Dec 2026). 0.48 split it into `jj-core`, `jj-git-backend`, `jj-working-copy`, `jj-local-working-copy` and more. Linking it means a port every month.
- **Version skew.** Agents run the `jj` on `PATH` against the same `.jj` store the daemon would open with its linked library. Two jj versions writing one op store and working-copy state risks format upgrades one side cannot read. With the CLI there is one jj on the host.
- **Build cost.** 0.48 has 45 direct dependencies, including `gix`, `rayon` and `prost`, on top of a daemon that has none of them today.
- **Concurrency comes for free.** The op log is lock-free (concurrent operations become sibling heads that the next command merges), and the CLI does that merge. A library caller has to load at the right op heads, take the working-copy lock and integrate operations itself, which is the code the CLI already has.
- **The CLI is fast enough.** A read with `--ignore-working-copy` takes about 45 ms here. A snapshot of a 9,000-file tree with no changes takes 190–350 ms.

Revisit if profiling shows jj process cost on a hot path. The likely candidate is the op-heads watcher reading many repos at once.

### Repo and workspace model

- A **project** is a jj repo, usually colocated with git, or a plain directory with no version control. `Project.git` becomes `Project.jj?: {colocated: bool}`, absent for a plain directory; `remote` and `key` still come from the git remote URL (`jj git remote list`). `remotes` lists every remote's key, and `root_commit` and `shallow` say whether the history is complete. Clients group a project by its root commit first, then by remotes; see [project-identity.md](project-identity.md).
- The **Main workspace** uses the project root. **Project directory** creates another workspace there with independent sessions and a title. **Existing jj workspace** shares a secondary jj checkout, including one made outside Paseo.
- **New jj workspace** creates a jj workspace named `paseo-<slug>` at `<worktree_root>/<project hash>/<slug>`, the same path rule as today (`workspaces/src/lib.rs:773`).
- Secondary workspaces are colocated too (`jj workspace add --colocate`, a git worktree with a detached HEAD). That keeps `.gitignore`-aware tools working (ripgrep only reads `.gitignore` inside a git checkout), along with `gh` and build scripts that call `git rev-parse` (this repo's snapshot build does). Colocated workspaces need git ≥ 2.42 (`git worktree add --orphan`). On older git, the daemon adds a non-colocated workspace and `jj.doctor` warns. Pass `--no-colocate` explicitly: jj 0.48's `git.colocate` defaults to true, so a plain `jj workspace add` tries `git worktree add --orphan` and fails on old git even in a non-colocated repo.
- A workspace's **bookmark** (`Workspace.bookmark`, default: the workspace slug) is what push and pull requests use. It is created on first push, not at workspace creation, so an unpushed workspace has no bookmark. A workspace never "checks out" a bookmark; `@` sits on top of whatever change it started from.

### Reads, writes and the working-copy lock

jj snapshots the working copy at the start of every command. Two commands in one working copy at once break it. Measured with two loops of 15 `jj commit -m ... <own file>` each in one workspace:

| Setup                         | Result                                                                                                                                                                                        |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| No lock                       | 24 divergent changes; 5 `Internal error: The repo was loaded at operation X, which seems to be a sibling of the working copy's operation Y`; one loop exited on `Failed to check out commit`. |
| `flock .jj/paseo.lock jj ...` | 0 divergent changes, 30 clean commits with the right files, 5.3 s total (about 175 ms each).                                                                                                  |

So:

- **One lock per working copy**: `<workspace>/.jj/paseo.lock`, an advisory file lock (`File::lock` in std, `flock` on Unix, `LockFileEx` on Windows). jj ignores unknown files under `.jj`. Different workspaces of one repo don't need to share a lock; their concurrent operations merge in the op log, which is normal jj use.
- **Every daemon write** (describe, new, commit, squash, rebase, restore, push, snapshot) takes the lock. Agents take it through the shim ([Agent integration](#agent-integration)).
- **Every daemon read** runs with `--ignore-working-copy` and takes no lock. Reads never snapshot and never create operations, so status polling can't race an agent.
- **Snapshots** are `jj util snapshot` under the lock. The daemon snapshots at the end of each agent turn (`agent.turn_finished`), before taking or restoring a checkpoint, before push and move, and when watched files change while a client is subscribed to the workspace's `jj.status` (debounced 300 ms, at most 2 s, like today's `git.status`). Nobody subscribed means no snapshot, and so no op log noise from the daemon.

### Watching

- **Operations.** Watch `<repo>/.jj/repo/op_heads/heads/` (one non-recursive watch per repo). A new file there is a new operation from anyone: an agent, the user's terminal or the daemon. On change, read the new op heads (`jj op log -n <k> --ignore-working-copy -T 'json(self)'`), append them to the `jj.ops` topic, and refresh `jj.status` for every workspace of the repo. One op can move other workspaces' stacks (rebasing a shared ancestor, moving a bookmark), and refreshing all of them is cheap. `op.workspace_name` says which workspace an op came from.
- **Files.** Keep `watch.rs`'s `notify` tree, minus the `.git` index and refs watches. A file change triggers the debounced snapshot above; if the snapshot recorded anything, the op-heads watch fires and does the refresh. A file change never computes status directly.
- **Colocated git.** jj imports git refs at the start of each command in a colocated repo. A user who runs `git` outside Paseo gets picked up at the next snapshot, so watch `.git/HEAD` and `.git/refs` in the Main workspace and treat a change there like a file change.
- **Stale workspaces.** When an operation from another workspace rewrites this workspace's `@` or an ancestor (for example, a rebase from the Main workspace), jj marks it stale. `jj.status` reports `stale: true`, and the daemon recovers it under the lock on the next snapshot or write. Never run plain `jj workspace update-stale` on a workspace with edits jj hasn't recorded: it snapshots them at the old operation, so jj keeps two divergent copies of `@`, checks out the rewritten one and reverts the edits on disk. Paseo's recovery (`rust/crates/jj/src/stale.rs`) runs update-stale, then squashes the new divergent copy back into `@`. An edit that clashes with the rewrite becomes a jj conflict. With more than one new copy it squashes nothing and names them. The agent shim runs the same recovery for `jj workspace update-stale`, and `jj team status` names the operations that made a checkout stale. The fix belongs upstream in jj's update-stale; Paseo carries it until then.
- **Vanished workspaces.** jj forgets a workspace on `jj workspace forget`, and on a `jj op restore` to an operation from before it was added ([Restore scope](#restore-scope)). The directory and its `.jj` stay, and every jj command there fails. A timer, not a watch, archives active workspaces whose directory is gone or that jj forgot (`workspaces/src/reconcile.rs`). Archiving a forgotten workspace leaves its directory, which may hold the only copy of edits made after the forget. Archiving the archived workspace again deletes it, and so does removing its project. `workspace.unarchive` refuses it (`jj_workspace_forgotten`) until jj knows the workspace again.

## Workspace creation

`jj workspace add` writes every tracked file from the store. That cost scales with the tree, and it doesn't bring the ignored build caches (`node_modules`, `target`) that make a fresh workspace slow to use. The design: create the workspace empty, fill it with a copy-on-write clone of an existing workspace when the filesystem supports it, then let jj adopt the files.

### Steps

1. **Add empty.** `jj workspace add --sparse-patterns empty --name paseo-<slug> -r <base> <dest>`. Writes nothing; 0.3 s here.
2. **Populate** with the best method available (table below), cloning the **source workspace** (default: the Main workspace; for a fork: the source agent's workspace) into `<dest>`. Leave nested checkouts and Claude worktree directories in the source. Copying them can make the new workspace unsafe to archive. Other ignored files come along on copy-on-write methods; `[workspaces] populate_exclude` (glob list, default empty) leaves some out.
3. **Adopt.** `jj sparse reset` (or `jj sparse set` to the requested patterns). jj keeps every file that already matches the target and skips the rest with a "conflicting changes" warning, which the daemon expects and drops. Measured: all 9,062 files kept (same inodes), and the workspace reported no changes.
4. **Clean.** `jj restore` (`@` is the new empty change, so this restores it to its parent). Files that differed because the source had uncommitted work go back to `<base>`, and untracked, non-ignored files the source had are removed. Ignored files stay. A fork or a move skips this step on purpose, because the carried work is the point.
5. Run `worktree.setup` as today. It runs faster when the caches came along.

The steps live in `workspaces/src/populate.rs` (`populate::add_workspace`). The workspace records what happened: `Workspace.populate = {method, ms}` (`paseo_protocol::types::Populate`), where `ms` covers steps 2 and 3, the time to fill the directory. `workspace.create` returns it, and the workspace info sheet shows it ("Cloned with APFS clonefile in 0.4 s").

### Methods, best first

| Method      | Platforms                                        | How                                                                                                                                                                |
| ----------- | ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `clonefile` | macOS, APFS                                      | `clonefile(2)` on each top-level entry of the source (minus `.jj`, `.git`) into `<dest>`. A directory is one call for its whole subtree; no staging dir is needed. |
| `snapshot`  | Linux, btrfs                                     | `btrfs subvolume snapshot` of a base subvolume kept in step with the source (below), or of the source itself when it is a subvolume. One call for the whole tree.  |
| `ficlone`   | Linux: btrfs, XFS with `reflink=1`, bcachefs     | Walk the tree, `ioctl(FICLONE)` per file, recreate symlinks and modes. Not done yet: OpenZFS ≥ 2.2 reaches block cloning only through `copy_file_range`.           |
| `refs`      | Windows: ReFS, Dev Drive                         | `FSCTL_DUPLICATE_EXTENTS_TO_FILE` per file (what `CopyFile2` does on Dev Drive on Windows 11 24H2).                                                                |
| `checkout`  | everything else: ext4, NTFS, tmpfs, cross-device | Skip step 2 and let step 3 write the tracked files from the store. Ignored caches are not copied; `worktree.setup` rebuilds them.                                  |

The per-file methods go through the `reflink-copy` crate, which never falls back to a byte copy. On macOS it calls `clonefile(2)`, which clones directories too. `[workspaces] populate_exclude` switches `clonefile` to the per-file walk, so excluded paths can be skipped.

**Why btrfs snapshots.** `ficlone` costs an inode create and an extent-ref update per file. This repo with its `node_modules` is about 175k files: 15-20 s on an idle 4-core bakery and up to two minutes under build load. Threads don't help; btrfs serialises them and the kernel time doubles. Creating the empty files alone takes 8 s, so no per-file method gets to a few seconds. A snapshot copies a whole subvolume in one call, but only a subvolume, and the Main checkout is a plain directory. So the daemon mirrors each source into a base subvolume beside the workspaces, `<worktree_root>/<project>/.paseo-base-<hash>`, and every populate first brings the base up to date: a stat walk of each side on a few threads, re-cloning entries whose type, size, mtime or mode differ and removing ones the source lacks. Then it snapshots the base. The first populate from a source builds the base, at `ficlone` speed. A `.lock` file beside the base serialises populates and names the source, and a base whose source is gone is removed by the next populate under that project. Measured on bakery under build load: 2-4 s to sync an unchanged base plus under 0.5 s for the snapshot, against 16-117 s for the per-file walk.

Each workspace is then a subvolume. A fork of one snapshots it directly. `jj workspace add` needs an empty destination and a subvolume takes no rename from outside it, so the new workspace's `.jj` and `.git` (a few small files) are moved aside, the snapshot takes `<dest>`, and they are copied back. Subvolumes are made with the `btrfs` CLI, because the ioctls need `unsafe`. Without it, or on any snapshot error, populate falls back to `ficlone`. Unprivileged users can create and snapshot subvolumes they own, and since Linux 4.18 can `rmdir` an empty one, so `remove_dir_all` still deletes a workspace.

**Detection.** Pick the method per pair of (source filesystem, `worktree_root` filesystem):

- Different devices (`st_dev`) mean `checkout`, because no CoW method crosses filesystems.
- Otherwise probe once per device: clone a scratch file in a `.paseo-probe-*` directory next to `<dest>` with the platform's call, then cache the result by device id for the daemon's lifetime.
- Don't trust filesystem names. XFS without `reflink=1`, ZFS with block cloning off and btrfs all mount fine and fail only at the call.
- A clone call that fails mid-populate (`EXDEV`, `EOPNOTSUPP`, `ENOSPC`, or any other error) falls back to `checkout` for that workspace: everything but `.jj` and `.git` is removed first. `Workspace.populate` reports what actually ran.
- With `sparse` paths, only those paths are cloned.
- Clean leaves one kind of file behind: an untracked, non-ignored file in the source over `snapshot.max-new-file-size` (1 MiB). jj refuses to track it, so `jj restore` doesn't remove it.

**Rejected for filesystems without CoW:**

- **Hardlinks.** A link farm of this repo takes 0.22 s against 1.0 s for a copy, but anything that writes in place writes into the source workspace too: shell `>` redirection, `vim` with `backupcopy=yes`, `cargo`'s incremental outputs, `npm` rewriting `package.json`. One agent's edit would silently land in another workspace.
- **overlayfs.** Mounting needs root, or an unprivileged user namespace that the daemon's watcher, the user's editor and the agents' processes would not see. The mount also has to be re-created after every reboot and daemon restart. On top of that, the first write to a file copies the whole file up, and directory renames need `redirect_dir`.
- **Sparse "materialize what's touched".** jj's sparse patterns are static path lists, not lazy. A workspace missing most of the tree looks broken to `grep`, the build and the agent. It stays available as an explicit option: `workspace.create {sparse: [paths]}` for narrow tasks in a large monorepo (adding one directory took 0.14 s here).

**Disk.** `checkout` costs the full tracked size per workspace (141 MB for this repo). On bakery, `/` is 95% full, so set `worktree_root` on `/mnt/data` there. `jj.doctor` warns when a `worktree_root` has less free space than ten times the project's tracked size.

## Checkpoints are operations

Every jj command, and every snapshot, is already an operation that `jj op restore` can return to. Paseo adds labels:

- **Table `jj_op_labels`**: `(op_id, project_id, workspace_id, wc_commit_id, label?, kind, agent_id?, turn_rev?, created_at)`, one row per operation and workspace (two workspaces can label the same operation when neither snapshot recorded anything). `kind` is `manual` (a user or `jj.op.label` call) or `turn` (end of an agent turn). `wc_commit_id` is the workspace's `@` commit at that operation, so a restore never has to replay `--at-op`. `turn_rev` is the timeline rev of the turn's end item, carried on `agent.turn_finished`.
- **Attribution.** The shim adds `--config operation.username=<agent id>` to every agent jj command. The op log then shows which agent did what (`json(self)` on an operation carries `username`, `workspace_name` and `attributes.args`). The daemon's own commands use `paseo`.
- **Turn checkpoints.** At `agent.turn_finished` the daemon snapshots and labels the operation `kind: turn`. "Restore files to before this turn" then needs no extra state. `agent.rewind` gains `files?: bool`, which restores the workspace's files (workspace scope) to the agent's last turn checkpoint at or before the rewind's `rev`, and refuses when there is none.
- **Retention.** v1 keeps every operation. Snapshot operations are small, but they add up. See [open questions](#open-questions).

### Restore scope

`jj op restore` is repo-wide: it moves every workspace's `@` and every bookmark. In a project with several busy workspaces, that undoes other agents' work. So restore has two scopes:

| Scope                 | What it does                                                                                                                                                                                                                                                                                  | When                                                                                                                                                                                           |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `workspace` (default) | Snapshot, then `jj new` and `jj restore --from <wc_commit_id> --into @`: a new change on top of `@` whose files equal the workspace's files at that operation (an empty, undescribed `@` takes the files itself). The stack and other workspaces are untouched. Undone by restoring `before`. | Always. This matches what checkpoint restore does today (files only).                                                                                                                          |
| `repo`                | `jj op restore <op>`.                                                                                                                                                                                                                                                                         | Refused with `conflict` when another workspace's `@`, or a bookmark, changed after `<op>`. The error data lists them, and the app says which workspaces would rewind. `force: true` overrides. |

Both scopes return `{op, before}`: `before` is the operation immediately before the restore, so restoring `before` undoes it. `jj.op.revert` (one operation) covers "undo that one agent command".

Restoring a workspace's whole stack (not only its files) without touching other workspaces needs a transaction jj's CLI doesn't offer: set this workspace's `@` to an old commit and rebase its descendants. Leave it out of v1.

## API changes

RS method names are `noun.verb` dotted segments (`rust/API.md`, Conventions). The RS wire frame carries the direction, so the `.request`/`.response` suffix from [rpc-namespacing.md](rpc-namespacing.md) does not apply. Its other rules do: dots, domain first, verb last. Everything VCS lives under `jj.*`. **mcp** marks methods exposed to agents as MCP tools (dots become `_`).

### Removed

| Removed                                                                           | Replaced by                                                                             |
| --------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| `git.status` (call and topic)                                                     | `jj.status` (call and topic)                                                            |
| `git.diff`, `git.commit.diff`                                                     | `jj.diff`                                                                               |
| `git.log`                                                                         | `jj.log`                                                                                |
| `git.branches`, `git.branch.rename`, `git.checkout`                               | `jj.bookmarks`, `jj.bookmark.*`; a workspace never switches bookmarks                   |
| `git.stage`, `git.unstage`                                                        | nothing; there is no index                                                              |
| `git.commit`                                                                      | `jj.change.commit`, `jj.change.describe`                                                |
| `git.discard`                                                                     | `jj.change.restore`                                                                     |
| `git.stash.save`, `git.stash.pop`                                                 | nothing; `jj new` parks work in a change                                                |
| `git.merge`                                                                       | `jj.change.rebase`, `jj.change.squash`, or a merge change via `jj.change.new {parents}` |
| `git.push`, `git.pull`, `git.fetch`                                               | `jj.git.push`, `jj.git.fetch` (then `jj.change.rebase` onto trunk)                      |
| `workspace.set_base`                                                              | nothing; the stack is `trunk()..@`, and `trunk()` follows the remote default bookmark   |
| `workspace.checkpoint`, `.checkpoints`, `.checkpoint.delete`, `workspace.restore` | `jj.op.label`, `jj.op.log`, `jj.op.unlabel`, `jj.op.restore`                            |
| event `git.pushed`                                                                | event `jj.pushed {workspace_id, bookmark, commit_id}`                                   |
| event `workspace.checkout_changed`, hook `checkout_changed`                       | event `jj.working_copy_changed {workspace_id, change_id}`, hook `working_copy_changed`  |

### Types

```text
Change {
  change_id, short_change_id,   // short = shortest unique prefix
  commit_id, parents: [change_id],
  description,                  // full text; "" when undescribed
  author: {name, email, at},
  empty, conflict, divergent, immutable,
  conflicted_paths: [path],
  bookmarks: [name],            // local bookmarks on this change
  working_copies: [workspace_id], // Paseo workspaces whose @ this is
  stats?: {files, additions, deletions}
}
Bookmark {
  name, change_id?,             // absent when deleted locally, or conflicted
  conflict,
  remotes: [{remote, change_id?, tracked, synced}]
}
Operation {
  id, short_id, parents: [id], description,
  workspace_name, username,     // agent id, "paseo", or the user's name
  agent_id?, at, is_snapshot,
  args?,                        // attributes.args, e.g. "jj commit -m 'Fix flaky test'"
  label?, kind?                 // from jj_op_labels: "manual" | "turn"
}
WorkspaceJj {                   // jj.status result and topic snapshot
  workspace_id, op_id,
  working_copy: Change,
  stack: [Change],              // trunk()..@-, newest first, capped at 100
  trunk: Change,
  files: [{path, old_path?, status: "added"|"modified"|"deleted"|"renamed"|"copied", conflict}],
  conflicts: [{change_id, paths}],
  stale, divergent,
  bookmark?: Bookmark           // the workspace's own bookmark, once it exists
}
```

`Workspace` drops `branch` and `base`, and gains `jj: {name, colocated}`, `bookmark?` and `populate?: {method, ms}`. `WorkspaceKind` becomes `main | added`. `Project.git` becomes `Project.jj: {colocated}`.

### New methods and topics

| Name                                        | Kind  | Perm   | Notes                                                                                                                                                                                                                                                       |
| ------------------------------------------- | ----- | ------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `jj.status`                                 | call  | agent  | `{workspace_id}` → `WorkspaceJj`. Reads only (`--ignore-working-copy`); the topic snapshots first. **mcp**                                                                                                                                                  |
| `jj.status`                                 | topic | client | `{workspace_id}`: snapshot = `WorkspaceJj`; delta = full new value after each operation that touches the repo                                                                                                                                               |
| `jj.log`                                    | call  | agent  | `{workspace_id, revset?, limit?=50}` → `[Change]`; default revset `trunk()..@ \| trunk()`; `bad_request` echoes jj's revset parse error **mcp**                                                                                                             |
| `jj.diff`                                   | call  | agent  | `{workspace_id, change_id?=@, from?, to?, path?}` → `{files:[{path, old_path?, status, binary, additions, deletions, patch, conflict?: {sides:[{label, text}]}}]}`; `from`/`to` take change ids, commit ids or `op:<id>` (that op's `@` for this workspace) |
| `jj.change.describe`                        | call  | agent  | `{workspace_id, change_id?=@, message}` → `Change`                                                                                                                                                                                                          |
| `jj.change.new`                             | call  | agent  | `{workspace_id, parents?=[@], message?, insert_after?, insert_before?}` → the new working copy `Change`. Several parents make a merge change                                                                                                                |
| `jj.change.commit`                          | call  | agent  | `{workspace_id, message, paths?}` → `{committed: Change, working_copy: Change}`; `paths` limits what goes into the committed change                                                                                                                         |
| `jj.change.edit`                            | call  | client | `{workspace_id, change_id}` → makes it the working copy; `conflict` when another workspace has it as `@`                                                                                                                                                    |
| `jj.change.squash`                          | call  | client | `{workspace_id, from?=@, into?=@-, paths?, message?}`                                                                                                                                                                                                       |
| `jj.change.split`                           | call  | client | `{workspace_id, change_id?=@, paths, message}`: `paths` go into the first change                                                                                                                                                                            |
| `jj.change.abandon`                         | call  | client | `{workspace_id, change_id}`                                                                                                                                                                                                                                 |
| `jj.change.rebase`                          | call  | client | `{workspace_id, source? \| branch? \| revision?, onto}` mirrors `-s`/`-b`/`-r` and `-o`; default `{branch: @, onto: trunk()}`                                                                                                                               |
| `jj.change.restore`                         | call  | client | `{workspace_id, change_id?=@, from?, paths?}`: discard (the old `git.discard`), or take files from another change                                                                                                                                           |
| `jj.conflict.resolve`                       | call  | client | `{workspace_id, change_id, path, take: "ours" \| "theirs"}` via `jj resolve --tool :ours/:theirs`; more than two sides answers `bad_request`, and the app sends the user to the editor                                                                      |
| `jj.bookmarks`                              | call  | agent  | `{workspace_id}` → `[Bookmark]` **mcp**                                                                                                                                                                                                                     |
| `jj.bookmark.set`                           | call  | agent  | `{workspace_id, name, change_id?, allow_backwards?}` → `Bookmark`                                                                                                                                                                                           |
| `jj.bookmark.rename` / `.delete` / `.track` | call  | client | `{workspace_id, name, to?}` / `{workspace_id, name}` / `{workspace_id, name, remote}`                                                                                                                                                                       |
| `jj.git.fetch`                              | call  | client | `{workspace_id, remote?}` → `{output}`; Network lane                                                                                                                                                                                                        |
| `jj.git.push`                               | call  | agent  | `{workspace_id, bookmark?}` → `{bookmark, commit_id, output}`; default: set the workspace bookmark on the top non-empty change of the stack, then `jj git push -b <it>` (new bookmarks too; 0.48 has no `--allow-new`); emits `jj.pushed` **mcp**           |
| `jj.op.log`                                 | call  | agent  | `{workspace_id, scope?: "workspace" \| "repo", limit?=100, before?}` → `[Operation]`, newest first **mcp**                                                                                                                                                  |
| `jj.ops`                                    | topic | client | `{project_id}`: collection of `Operation`, newest 500; upserts as the op-heads watcher sees them                                                                                                                                                            |
| `jj.op.label`                               | call  | agent  | `{workspace_id, label?}` → `Operation`: snapshot, then label the operation. Replaces `workspace.checkpoint` **mcp**                                                                                                                                         |
| `jj.op.unlabel`                             | call  | client | `{op_id}`                                                                                                                                                                                                                                                   |
| `jj.op.restore`                             | call  | client | `{workspace_id, op_id, scope?="workspace", force?}` → `{op, before}`. See [Restore scope](#restore-scope)                                                                                                                                                   |
| `jj.op.revert`                              | call  | client | `{workspace_id, op_id}` → `{op}`: `jj op revert`                                                                                                                                                                                                            |
| `jj.doctor`                                 | call  | client | `{}` → `{jj: {path, version, supported}, git: {path, version, colocated_workspaces}, worktree_roots: [{path, device, method, free_bytes}]}`                                                                                                                 |

Changed methods:

- `project.open` refuses a git repo without `.jj` with `failed_precondition`. The message tells you to run `jj git init --colocate` in the repo root, and `data.command` carries that command. Paseo never converts a repo itself: no prompt, no flag. Opening a secondary jj workspace opens its repo's project and adds the workspace to it. `project.create` makes a new directory with `jj git init --colocate`.
- `project.clone` runs `git clone --progress` into the staging dir as today, then `jj git init --colocate` before the rename. `jj git clone` doesn't print parseable progress.
- `workspace.create {project_id, title?, on?: revset = "trunk()", bookmark?, sparse?: [path], from_workspace?}` → `Workspace` with `populate`. `on` replaces `branch`/`base`. Starting on an existing remote bookmark (`on: "feature@origin"`) also sets `bookmark` and tracks it. **mcp**, described as "Create a jj workspace".
- Inspect an older workspace with `paseo workspace nested <id>` before cleanup. Claude can leave a checkout under `.claude/worktrees` after its Git metadata disappears. The parent’s jj history may omit those edits. Archive and project removal block on every path listed. Older copy-on-write workspaces can contain inherited checkouts. Paseo omits one only when it predates workspace registration and still matches the same path in Main, including ignored files and VCS metadata. Review any listed checkout and move it outside the parent before retrying.
- `workspace.archive`: `jj workspace forget`, then delete the directory only when Paseo created the checkout and its last active workspace is archived. The workspace's changes stay in the repo. The archive confirmation keys on `trunk()..@ ~ empty() ~ ::remote_bookmarks()` (work not on any remote), not on dirty files.
- `workspace.autoname` renames the jj workspace (`jj workspace rename`) and the not-yet-pushed bookmark name. Nothing is renamed on disk.
- `workspace.move` keeps the git bundle as the transport, because the backing store is git and jj writes change ids into git commit headers (`git.write-change-id-header = true` by default). The source snapshots, points `refs/paseo/move/<id>` at `@` and bundles it without what `trunk()` has (`trunk()..@`, `@` included), or the whole history when the target lacks trunk. On the target: fetch into a temporary bookmark (`jj git import` reads branches, not other refs), `workspace.create {on: <@ commit>}`, then `jj edit <@>`, then `jj bookmark delete` the temporary one (never `git update-ref -d`: jj's next import would abandon the commit it named, the moved `@`). The target keeps step 4, since it populates from its own Main workspace, not the source; `jj edit` then lands on files that already match. The carried work arrives as the same changes with the same change ids, and `carry_uncommitted` goes away (everything is in `@`).
- `agent.fork {worktree: true}` snapshots the source workspace and creates the new one with `on: <source @ commit>` and `from_workspace: <source>`. The fork starts with the source's work as its parent change, and populate clones the source's tree.
- `forge.status` / `forge.pr.create` / `forge.pr.merge` key on `Workspace.bookmark` instead of the current branch. Create runs `jj.git.push`, then `gh pr create --head <bookmark> --base <trunk bookmark>`. The PR body input is `jj log -r trunk()..<bookmark>` descriptions plus `jj diff --stat --from trunk() --to <bookmark>`. Auto-archive compares `headRefOid` with the bookmark's commit id. `ForgeStatus.branch` becomes `bookmark`.

`server_info` capabilities gain `jj: {version, method}` for the host's default `worktree_root`. The RS app requires it and shows `jj.doctor`'s hint when jj is missing.

## App views

These replace, in RS builds, the shared git views the adapter reaches today: the diff panel's staged/unstaged comparison, the actions split button, the commits section, the branch switcher, the base-branch picker and the new-workspace ref picker. Each gets a `.rust.tsx` seam or a `rust-v2/jj/` component. The adapter's `checkout*` → `git.*` mappings go. Follow [design.md](design.md) throughout. "Workspace" stays the user-facing word; "Change", "Bookmark", "Operation" and "Checkpoint" are the jj words. "Branch", "stage" and "stash" don't appear.

### Changes panel

Replaces the diff panel and the commits section, in the same right-panel slot. It reads `jj.status` and has two sections, as `<SettingsSection>`-style structural labels:

- **Working copy.** File rows (`<PressHighlight>` rows, file-change icons in the status tokens) for `files`. A row opens the file's diff in the existing diff viewer. The row kebab has "Restore" (`jj.change.restore {paths}`, behind `confirmDialog`). The section's trailing slot holds the surface's one accent button, **Commit**. It opens an `<AdaptiveModalSheet>` with a message field (prefilled from `@`'s description) and the file list with checkboxes and live agent claims, then calls `jj.change.commit {paths}`. With nothing changed, the section shows the muted line "No changes".
- **Stack.** One row per change, newest first, ending with the trunk change in `foregroundMuted`. A row reads:
  - leading: `@` for the working copy, or a dot for other changes;
  - the short change id in the code font, unique prefix in `foreground` and the rest in `foregroundMuted`, as jj prints it;
  - the description's first line, or "No description" in `foregroundMuted`;
  - trailing: bookmark chips, `<StatusBadge>` "Conflict" (`statusDanger`) or "Divergent" (`statusWarning`), the diff stat, and the kebab.
  - The row expands in place (`SettingsCollapsibleRow` behaviour) to its files.
  - Kebab: Describe…, New change on top, Edit (make it the working copy), Squash into parent, Split…, Rebase onto trunk, Set bookmark…, Push, Abandon (`confirmDialog`).
  - Another workspace's working copy shows that workspace's name in `foregroundMuted` on the row.

An explicit workspace bookmark takes precedence. Otherwise Main pushes to `main` and an added workspace uses its directory name. Use a separate bookmark for pull requests.

Opening the workspace action menu subscribes to `jj.status` with `include_remotes` until close. Its first snapshot includes edits that the file watcher may still be debouncing. The ordinary status call skips those edits. Keep the menu subscription separate so other panels stay live. When the snapshot confirms a fetch remote, the app fetches in the background. Workspaces in the same project on that host share the in-flight fetch and a 60-second cooldown after success. Manual Fetch bypasses the cooldown. Leaving the menu open never starts a polling loop.

The workspace header’s Push action names the default bookmark from `jj.status`, even before the first push. Keep the request implicit so the daemon advances that bookmark to the top non-empty committed change. A rebase can leave conflicts below a clean working copy. If `jj.change.rebase` reports a conflict after applying the rebase, resolve the named change before pushing. The implicit push checks the full ancestry above trunk before moving the bookmark.

Header line above both sections: the workspace bookmark (or "Not pushed"), and "3 changes". With the remote ahead, it reads "trunk moved" plus an outline **Rebase** button. Changing state must not move the layout: reserve the badge and stat slots.

### Conflicts

- A stack or working copy with conflicts gets one `<Alert variant="warning">` at the top of the panel, for example "2 changes have conflicts", with an outline **Show** button that scrolls to the first one.
- A conflicted file row opens the conflict view instead of a diff. It shows one block per side, labelled with jj's side labels ("left (rebase destination)", "right (rebased change)"), and each block has a **Take this side** button (`jj.conflict.resolve`).
- For anything else, **Resolve in working copy** runs `jj.change.new {parents: [conflicted]}` so the agent or the user edits the markers. Once the conflict is gone, **Squash resolution** appears.
- Conflicts never block other actions; jj records them in the change.

### History sheet

Replaces the Checkpoints sheet, from the same workspace menu row, now called "History". It reads `jj.op.log {scope: "workspace"}`, with a "Show all workspaces" toggle for `repo`.

- **Rows**, newest first. Primary line: the label, or the humanized operation ("Commit · Fix flaky test", "Rebase 3 changes", "Push feature-x"). jj's description names commit ids, not messages (`commit 48e88d12…`), so the message comes from the `-m` in `args`. Secondary line: who (agent name from `agent_id`, "Paseo", or the user) and when.
- **Grouping.** Consecutive snapshot operations collapse into one expandable row, "5 snapshots".
- **Turn checkpoints** show the agent's name and the turn's first prompt line.
- **Kebab**:
  - "Restore files to here" (`scope: workspace`, `confirmDialog`)
  - "Undo this operation" (`jj.op.revert`)
  - "Restore project to here" (`scope: repo`; its confirm lists the other workspaces that would rewind, from the `conflict` error data)
  - "Show changes" (`jj.diff {from: op:<id>}`)
- The sheet's one primary action is **Add checkpoint** (`jj.op.label`, optional label).

### Elsewhere

- **New workspace form.** The ref picker becomes "Start from": `trunk()` (shown as the trunk bookmark's name) by default, then bookmarks, remote bookmarks and recent changes. An optional bookmark name field defaults to the slug. Under the advanced disclosure there's a "Sparse paths" field.
- **Workspace header and hover card.** The bookmark or short change id replaces the branch. Diff stat for `@`, conflict dot when `conflicts` is non-empty.
- **Workspace info.** The populate method and time, and the jj workspace name.
- **Pull request sheet.** Head is the bookmark; "No branch" becomes "Not pushed", with a **Push** button.
- **Move sheet.** The "Carry uncommitted changes" toggle goes away.
- **Fork sheet.** The isolation option reads "New jj workspace".

## Agent integration

### Shims

Use Paseo MCP for agent management. Pair `workspace_create` and `workspace_archive` in the same agent from its original workspace. The CLI authenticates as a device, so the daemon cannot attribute a CLI-created checkout to that agent.

Both CLIs refuse management commands when the provider shell carries `PASEO_AGENT_ID` or the older `PASEO_JJ_AGENT`. This prevents accidental use of device credentials. An environment variable cannot isolate an agent with shell access to the same OS account. The daemon still checks MCP permissions. Use `paseo-build` for builds.

For agents in jj projects, the daemon puts `$PASEO_RS_HOME/shims` first on the adapter's `PATH` (`provider/src/acp.rs:184`). The directory holds `jj` and `git`, both links to the daemon binary, which dispatches on `argv[0]`. The launch env also carries `PASEO_JJ_AGENT=<agent id>` and `PASEO_JJ_REAL=<path to jj>`. The real jj and git paths are resolved at daemon start from `PATH` minus every Paseo shim directory, any home's: a directory whose `jj` and `git` link to one binary (`jj/src/version.rs`, `is_shim_dir`). A daemon started from an agent's shell (a preflight or dev daemon, `daemon run`, or `daemon install`, which writes the shell's `PATH` into the service) has shims on its `PATH`. Its jj writes would otherwise run through a shim that waits for the working-copy lock the daemon already holds, and its pushes through the git shim, which refuses writes.

A login profile can move Homebrew ahead of the shims before a provider snapshots its shell. For jj agents on Unix, Paseo wraps zsh startup and noninteractive Bash's `BASH_ENV` inside the daemon home. The wrappers source the user's files before restoring PATH precedence. Personal dotfiles stay untouched. If a provider replaces PATH afterward, invoke `"$PASEO_AGENT_SHIMS/jj"` or `"$PASEO_AGENT_SHIMS/git"` explicitly. Existing provider processes need a new connection to inherit the launch environment.

The `jj` shim:

1. Find the workspace root (nearest `.jj`).
2. Take `.jj/paseo.lock`. If it waits more than 2 s, print "Waiting for another jj command in this workspace..." to stderr. Give up at 5 minutes.
3. Run the real jj with `--config operation.username=<agent id> --config git.executable-path=<real git>` ahead of the agent's args. Without the second option, jj's own fetch and push would hit the git shim.
4. Refuse, with a message saying to ask the user, these commands that Paseo owns: `jj op restore`, `jj op abandon`, `jj util gc`, `jj workspace add|forget|rename`, `jj git init|clone`. Run Paseo's [stale recovery](#watching) for `jj workspace update-stale`. Allow `jj undo` only when the newest operation's `username` is this agent.
5. In a shared working copy, refuse abandoning `@` and taking all its edits with a pathless commit, squash or split. Allow navigation and rebases because idle sessions can stay registered long after their last edit.
6. Refuse a `jj git push` that moves a [protected bookmark](#protected-bookmarks) backward or sideways, or deletes it.

#### Protected bookmarks

The trunk bookmark (`trunk()`, usually `main`) and the names in the project's `.paseo/config.toml` (`[jj] protected_bookmarks = ["release"]`) are protected. A push may move them only forward. The shim and the `jj_git_push` tool run the push with `--dry-run` first and refuse when jj reports `move backward`, `move sideways` or `delete` for one of them. Feature bookmarks are not checked, so agents can keep rebasing and re-pushing their own.

jj pushes with a lease on the remote bookmark it last saw, but every jj workspace of a repo shares those remote bookmarks. After agent A pushes `main`, agent B's lease already matches A's commit, so B's sideways `main` replaces A's commit on the remote without an error. jj 0.48 only warns when `bookmark set` moves a bookmark sideways. This happened in a project on 2026-12-08, 2026-12-09 and 2026-12-20.

The guard does not fetch. A remote bookmark that moved since jj last saw it fails the push's lease anyway. Another workspace can still push between the dry run and the push. Branch protection on the forge closes that gap and also covers pushes from outside Paseo.

To rewrite a protected bookmark on purpose, pass `--paseo-allow-rewrite` to the shim, which removes it before running jj, or `allow_rewrite: true` to `jj_git_push`.

The `git` shim passes read-only subcommands to the real git: `status`, `diff`, `log`, `show`, `blame`, `grep`, `rev-parse`, `ls-files`, `ls-tree`, `cat-file`, `merge-base`, `for-each-ref`, `describe`, `check-ignore`, `remote` (no args, `-v`, `get-url`), `config --get`/`--list`, `worktree list`, `version` and `help`. Everything else exits 1 with a one-line jj equivalent ("Use `jj git push -b <bookmark>`"). It applies only in jj projects; elsewhere it passes through. `git init <dir>` and `git clone <repo> <dir>` also run when `<dir>`, with symlinks and `..` resolved, is outside every jj workspace and every repository's storage, because tests make temporary repositories. An option the shim does not know, or a `GIT_DIR` in the environment, keeps the refusal: it could name another place to write.

The shims are guidance, not a sandbox: an agent can call `/usr/bin/git`. They exist so the easy path is the right one, and so jj commands in one working copy never overlap.

Link the shims to the installed binary, not to the binary the daemon is running from. An [upgrade](rs-deploy.md) candidate runs from a temporary path that is gone once the attempt ends, and a link to it dangles. A dangling link counts as no shim: the agent runs the real jj with no lock, no refusals, and the OS user's name in the op log. One agent in that state ran `jj workspace forget` on 27 other agents' workspaces. An agent operation attributed to the OS user means the shims are off; the daemon log warns at that agent's launch.

### Shared working copies

Use one checkout for agents building a feature together. They see edits immediately and can test a combined snapshot. Use a separate checkout for competing implementations or independent releases. Multiple Paseo workspace IDs on one directory share the same jj `@`.

The daemon lists live adapters in `.jj/paseo-agents`. With more than one agent, it sends the shared instructions on the next prompt and enables the shim protections above. The [agent instructions](../rust/crates/agents/src/jj.rs) also teach the first agent how to coordinate with later arrivals.

The RS agent shim provides `jj team` commands. Run them inside an agent session.

- Claim relative paths before editing with `jj team claim src/api.rs`. Overlapping file or directory claims report the other agent. Finish with `jj team release` or name specific claims to release. Claims are advisory. The shim checks literal paths on commit, split and squash. Direct writes and complex filesets can bypass this check.
- Save a handoff with `jj team save before-refactor`. The agent name identifies who took the snapshot. It says nothing about who wrote each line. Labels are local to the checkout, depend on jj retaining the revision and do not travel with a push.
- Use `jj team status` to see claims, snapshot labels and build results. To recover a file, run `jj team recover agt_a before-refactor src/api.rs` and review the output. Redirect only to a new temporary file. Redirecting into the original would truncate it before the command starts.
- Choose one agent to run `jj team verify rust-check` or another recipe from `paseo-build list`. Edits can continue while the pinned revision builds. A passing check on an older revision leaves the current checkout unverified.

The bundled `paseo` skill (`rust/crates/skills/bundle/paseo/SKILL.md`) documents the `jj_*` tools instead of `workspace_checkpoint*`.

## Migration

RS users today have projects in RS's `paseo.db`, with daemon-made git worktrees and `refs/paseo/checkpoints/*`. The daemon converts nothing; you convert each repo by hand.

1. **Repos.** Run `jj git init --colocate` once in each repo root (1.5 s for this repo). git branches become bookmarks, and `origin/*` becomes tracked remote bookmarks. Until you do, `project.open` refuses the repo, and the jj methods of a stored project that isn't jj yet answer `failed_precondition`. The first jj command that moves `@` detaches git `HEAD` in the main checkout. Anything else watching that checkout's branch, including a TS daemon during the [TS→RS cutover](../rust/README.md), sees a detached HEAD from then on. Colocate the dogfood repo on bakery only after that session moves to RS.
2. **Worktree workspaces.** Daemon-made git worktrees stay as workspaces without `jj`: files, terminals and agents work, jj methods don't. Archiving one removes it with `git worktree remove`; its branch stays as a bookmark. Start new work in a new workspace.
3. **Checkpoints.** Pre-jj checkpoints aren't carried over: the daemon stops reading the `checkpoints` table and `refs/paseo/checkpoints/*`, and deletes neither. jj never imports those refs. To reclaim the space, run `git for-each-ref --format='delete %(refname)' refs/paseo/checkpoints | git update-ref --stdin` in the repo.
4. **Forge state.** `forge_pr_state` rows stay; `ForgeStatus` reads the bookmark that `jj git init` made from the branch.

## Work breakdown

The chunks below can run in parallel once chunk 1's types and the API tables above are agreed. Each chunk updates `rust/API.md` and `rust/README.md` for what it changes, and adds tests to the crate's existing suites. Tests use a real `jj` in temp repos (see [testing.md](testing.md): real dependencies over mocks). CI installs a pinned jj release binary in the `rust` job of `.github/workflows/ci.yml`; bump its version and checksum there and in `docker/base/Dockerfile` together.

| #   | Chunk                                 | Files                                                                                                                                                                                                                                                                            | Tests                                                                                                                                                                                                                                  | Depends on                             |
| --- | ------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------- |
| 1   | `paseo-jj` crate                      | new `rust/crates/jj/` (runner with lanes and rate limit from `git.rs:111-300`, version check, working-copy lock, templates and parsers for `Change`/`Bookmark`/`Operation`, `jj diff --git` via the moved diff parser, `jj.doctor`); `rust/Cargo.toml`                           | Parse fixtures from real jj output; lock serializes two writers with no divergence (the measurement above as a test); version gate; `--ignore-working-copy` reads create no operation                                                  | —                                      |
| 2   | Populate (CoW)                        | new `rust/crates/workspaces/src/populate.rs`; `Cargo.toml` (`reflink-copy`, `libc`)                                                                                                                                                                                              | Probe and fallback on tmpfs/ext4 (`checkout`); adopt keeps inodes and leaves no changes; step 4 reverts a dirty source; `EXDEV` falls back. CI: macOS runner for `clonefile`, and a loop-mounted XFS (`reflink=1`) image for `ficlone` | 1                                      |
| 3   | Projects and workspaces on jj         | `workspaces/src/{lib.rs,store.rs,clone.rs,remote.rs}`, `protocol/src/types.rs`; delete the worktree half of `git.rs`                                                                                                                                                             | `project.open` refuses a git repo without jj; clone then colocate; `workspace.create` with `on`, `bookmark`, `sparse`; archive forgets the workspace and keeps changes; autoname renames the jj workspace                              | 1; 2 (use `checkout` until it lands)   |
| 4   | Status, log, diff, changes, bookmarks | `workspaces/src/lib.rs` (register `jj.status`/`log`/`diff`/`change.*`/`bookmark*`/`git.*`), `watch.rs` (op-heads watch, snapshot debounce, stale handling); delete the rest of `git.rs`                                                                                          | Topic delta after an external `jj describe`; snapshot only while subscribed; stale workspace after a rebase from Main; conflict sides in `jj.diff`; push to a local bare remote                                                        | 1                                      |
| 5   | Operations and checkpoints            | replace `workspaces/src/checkpoints.rs` with `workspaces/src/vcs/ops.rs` (`jj_op_labels` migration, `jj.op.*`, `jj.ops` topic); `agents/src/seed.rs` (`agent.rewind {files}`); turn labelling on `agent.turn_finished`                                                           | Label at turn end; workspace-scope restore leaves another workspace alone; repo-scope refusal lists the moved workspaces; revert of one op; `before` undoes the restore                                                                | 1; 4 for topic refresh                 |
| 6   | Agent integration                     | `provider/src/acp.rs` (shim `PATH`, env), new `daemon/src/shim.rs` (argv0 dispatch), `agents/src/runtime.rs` (instruction blocks), `agents/src/seed.rs` (fork base), `skills/bundle/paseo/SKILL.md`                                                                              | Shim lock and attribution show up in `jj op log`; refusals list; shared-mode refusals switch on and off with `.jj/paseo-agents`; jj's own push still reaches the real git; instructions sent once per connection                       | 1                                      |
| 7   | Forge on bookmarks                    | `forge/src/{lib.rs,model.rs,gh.rs}`                                                                                                                                                                                                                                              | PR create pushes the bookmark and passes `--head`; body from change descriptions; auto-archive on `headRefOid` == bookmark commit (fake `gh` as in `forge/src/tests.rs`)                                                               | 1, 3                                   |
| 8   | Move and fork across hosts            | `workspaces/src/transfer.rs`, `agents/src/seed.rs`                                                                                                                                                                                                                               | Move keeps change ids and `@` content between two in-process daemons ([ad-hoc-daemon-testing.md](ad-hoc-daemon-testing.md)); thin bundle fallback still works; fork carries the source's `@`                                           | 1, 3                                   |
| 9   | App data layer                        | `rust/client-ts` codegen, `rust-v2/{wire.ts,topics.ts,hooks.ts,model.ts}`, `rust/app-adapter/src/{daemon-client.ts,map.ts,absent.ts}` (remove `checkout*` → `git.*`), `.rust.ts` seams for status/diff hooks                                                                     | Schema tests against fixtures from chunk 1; `model.test.ts` for change/op humanizing and the archive-warning revset                                                                                                                    | API tables above (mock until 4/5 land) |
| 10  | App views                             | new `rust-v2/jj/{changes-panel,stack-row,commit-sheet,conflict-view,history-sheet}.tsx`; `.rust.tsx` seams in `panels/diff-panel`, `git/workspace-actions`, `screens/new-workspace/form`; `rust-v2/{workspace-menu,pull-request-sheet,move-workspace-sheet,agent-branching}.tsx` | Component tests for row states (conflict, divergent, empty, other workspace's `@`); screenshots per [qa.md](qa.md) on phone and desktop                                                                                                | 9                                      |
| 11  | CI and docs                           | `.github/workflows` (install pinned jj), Docker agent image ([docker.md](docker.md)), `rust/API.md`, `rust/README.md`, glossary                                                                                                                                                  | CI runs the jj suites against the pinned jj; checkpoint refs removed; a copy of bakery's RS store starts cleanly                                                                                                                       | 3, 5                                   |

Chunks 1, 9 and the protocol types in 3 go first. Everything else can run at once after that.

## Measurements

Bakery (Debian 12, ext4, `jj` 0.48.0 release binary, git 2.39.5). The repo was this one: 9,066 tracked files, 141 MB tracked.

| What                                                           | Time                                                                |
| -------------------------------------------------------------- | ------------------------------------------------------------------- |
| `jj git init --colocate` on the existing clone                 | 1.5 s                                                               |
| `jj workspace add` (full checkout)                             | 2.3 s                                                               |
| `jj workspace add --sparse-patterns empty`                     | 0.3 s                                                               |
| `jj sparse set --add rust/crates/forge` in that workspace      | 0.14 s                                                              |
| `jj workspace add --colocate`                                  | fails: needs git ≥ 2.42                                             |
| Snapshot with no changes (`jj st`)                             | 0.19–0.35 s                                                         |
| Read with `--ignore-working-copy`                              | 0.04 s                                                              |
| `cp -a` of the tracked tree / `cp -al` / `cp --reflink=always` | 1.0 s / 0.22 s / `Operation not supported`                          |
| Copy into an empty workspace, then `jj sparse reset`           | 0.8 s + 0.9 s; inodes kept, no changes                              |
| 2 × 15 concurrent `jj commit <path>`                           | unlocked: 24 divergent changes, 5 internal errors; locked: 0, 5.3 s |

m2max (macOS, APFS, `jj` 0.48.0, git 2.56), the same repo with its ignored caches: 9,117 tracked files, 229,541 entries outside `.git` and `.jj`, about 6.6 GB in the root `node_modules` and `packages/`. Measured with `populate::tests::bench` on an APFS clone of the checkout.

| What                                                   | Time                                                                     |
| ------------------------------------------------------ | ------------------------------------------------------------------------ |
| `clonefile` of the whole tree (step 2 alone)           | 11–12.8 s, about 50 µs per entry                                         |
| Populate with `clonefile` (steps 2–3)                  | 11.0 s (12.0 s for all four); no changes left                            |
| Same, `populate_exclude = ["node_modules/"]`           | 11.0 s: 100k entries left, but the per-file walk costs about 110 µs each |
| Populate with `checkout` (step 3 writes tracked files) | 2.2 s (2.4 s for all four); no changes left, caches not copied           |
| `clonefile` from 1 / 4 / 8 threads (second-level dirs) | 12.5 s / 10.0 s / 9.9 s: APFS barely parallelizes it                     |
| `cp -c -R` of the same tree (one `clonefile` per file) | about 50 s                                                               |

`clonefile` costs per inode, so it's slower than `checkout` here. It still wins when `worktree.setup` would otherwise rebuild `node_modules` (`npm ci`) and Rust caches.
