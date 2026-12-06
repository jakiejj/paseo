# Project identity (spec)

Status: approved by the user 2026-12-05 after two Fable reviews; being built.

## Rule

A project is a repository. Every layout of one repository is the same project on every host: clones, forks, git worktrees, jj workspaces, colocated or not, shallow or full, any folder name. A plain folder (not inside any repository) stays a project, as today (docs/jj.md decision 1), shown on its own host and never merged across hosts.

The user's requirement: "if it's recognized as a project, no matter how the underlying git/jj layout is, it should be under the same project. Either you don't treat some layout as project at all, or they should be grouped together."

## Today, and why it splits

- The daemon creates a project per opened top level (`rust/crates/workspaces/src/lib.rs:276`, `open_project`). Subfolders and secondary jj workspaces already resolve to their repo's main workspace. A plain folder (`~`, `/tmp`, a folder of repos) becomes a project too.
- `Project` (`rust/crates/protocol/src/types.rs:13`) publishes one normalized `remote` (`origin`, else the first), `key` (`remote:<remote>`, absent for local-path remotes) and `root_commit` (first commit on `@`'s or `trunk()`'s first-parent line, `rust/crates/workspaces/src/root.rs`).
- A shallow clone reports the shallow boundary as its root (seen on the M1 Pro's `platform`: 28749e7 instead of f4c7489).
- The app keys a project by `root:<root_commit>`, else `key`, else its id (`projectGroupKey`, `packages/app/src/view-models/workspace.ts:75-78`).
- `buildWorkspaceStructure` (`packages/app/src/projects/workspace-structure.ts:159`) uses that shared key only when it occurs exactly once on the host. A host with two checkouts of one repo (the M2's `paseo` and `paseo-rs-v123`) puts both in per-host groups, so the repo appears as three groups in every sidebar section. A group holds one placement per host (`hosts: Map<serverId, placement>`).

## Daemon

What opens as a project is unchanged (`rust/crates/workspaces/src/lib.rs:276`): a jj repo's top level, a subfolder resolving to its repo (the agent keeps the subfolder as `Agent.cwd`), a secondary jj workspace joining its repo's project, a git-only repo refused with the `jj git init --colocate` hint, and a plain folder as a plain-folder project (`jj` absent). A folder inside a submodule or vendored git checkout stops at that nested repo (`repo.rs:29-57`); that stays.

Identity facts, all existing except two:

| Field           | Change                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `root_commit`   | Unchanged revset (`trunk()` first-parent line, else `@`; `root.rs:19-20`). **Omitted while the clone is shallow**, and not cached while shallow or empty, so it is learned once the history is complete (`root.rs:27-28` already retries an uncached root). For a non-colocated repo, check shallowness on jj's own git store.                                                                                                                                                                                   |
| `shallow`       | **New.** `true` for a shallow clone, so clients can explain a missing root and suggest `git fetch --unshallow`.                                                                                                                                                                                                                                                                                                                                                                                                  |
| `remotes`       | **New.** Every remote in **`key` form**: `project_key(normalize(url))` (`remote.rs:15`, `:100`), sorted, deduplicated, the `remote:` prefix kept. Remotes without a key (local paths, `file://`) are dropped: `/srv/git/r.git` names a different repository on every host. Not `remote` form, which keeps GitHub path case and local paths. Contains the project's own `key` when it has one. Not stored (`store.rs:137` keeps only `remote`); read where `remote` is read. Used only for the remote sets below. |
| `remote`, `key` | Unchanged: origin-else-first remote (`repo.rs:119-131`), normalized; `key` derived from it as today, including remotes that are paths on another machine (`remote.rs:20-30`, `:100-119`).                                                                                                                                                                                                                                                                                                                        |

Wire shape: `remotes` is a list omitted when empty, `shallow` a boolean omitted when false, both optional in `wireProject` (`packages/app/src/subscriptions/wire.ts:66`).

### Re-reading while the daemon runs

Today the root and the remote are read only at `project.open` (`lib.rs:304`) and at daemon start (`lib.rs:406`). Add a third trigger: the op-heads watcher (`rust/crates/workspaces/src/vcs/watch.rs:118`, `:227`). When a project's op heads change, re-read `remotes`, `remote` and `shallow`, and learn the root if it is not cached. Publish the project when any of them changed.

`git fetch --unshallow` in a colocated repo writes no jj operation, so the root appears after the next jj command there imports the fetched refs. `jj git fetch` triggers it at once.

### `workspace.move`

- The source sends its `root_commit` as a new optional field on `ReceiveParams` (`transfer.rs:120-135`), beside `remote`.
- The target looks for its checkout by exact `remote` first (`transfer.rs:785`, today's behavior), then by `root_commit` among projects whose root is cached, oldest first within each step. It clones only when both find nothing. A merged fork/upstream group reuses a checkout instead of cloning a second one.
- The moved workspace keeps pushing to the remote its bookmark tracked on the source. When the target checkout was found by root and has no remote with that URL, the target adds one (named after the source's remote name, suffixed on a name clash) and the workspace's bookmark tracks it. A move never switches a workspace to the target's `origin`. The source sends the tracked remote's name and URL; when the bookmark tracks nothing yet, it sends the remote `remote_url` came from (`transfer.rs:343`).
- A project with no remote still can't move (`transfer.rs:343-346`).

Fix the `types.rs:35-39` doc comment (root order) and `docs/jj.md:53` (no mention of `root_commit`).

## App: grouping

### Root groups, then remote sets

A project's remotes are its `remotes`; from a daemon that sends none, `[key]` when it has a `key`, else none.

1. Group repo projects that have a `root_commit` by it. Two different roots never share a group.
2. Each root group has a **base set**: the remotes of its rooted members. Rootless projects never add to it.
3. Union the rootless repo projects (shallow or no commits) that share a remote, transitively (union-find over rootless projects only). Each result is a **rootless component**.
4. For each component, count the root groups whose base set contains any remote of any member.
   - One: the whole component joins that group.
   - None, or two or more: the component is a group of its own. Roots win, and nothing links the root groups.

Plain-folder projects never join a group. Never match on name, folder name or path similarity.

Ambiguity is decided per component, so one rootless clone that touches two root groups keeps every rootless clone connected to it out of both. Deciding per project has no answer that is independent of order: with base sets `{x}` and `{y}` and rootless clones `{x}`, `{x,z}`, `{z,y}`, which clone is the ambiguous one depends on who joins first.

The base sets are fixed and the components don't depend on input order, so the result doesn't either. Cost: linear in projects plus remote entries (hash maps from remote to component and from remote to root groups).

Effect: full clones group by root as before; remote sets only place shallow and empty clones, and they catch forks (a shallow clone whose `origin` is the fork joins the upstream group through the fork remote any rooted member has).

### Group key

- A group with a root: `root:<root_commit>` (today's format, so existing saved state needs no migration).
- A rootless group: the smallest `key` among its members (`remote:…`), else the smallest placement key `[serverId, projectId]` (today's formats). Two rootless groups can't share a key: a shared key is a shared remote, which makes them one component.
- The key of a group with rootless members can change: a clone is unshallowed, or the only host with a full clone goes offline and `root:<root_commit>` becomes `remote:…`.

A group's **aliases** are its current key, every member's `key` and every member's placement key. Saved UI state (fold state, order, filters; `stores/sidebar-collapsed-sections-store/index.ts:29-52`, `session-store-hooks/selectors.ts:264-271`) is:

- **Written under every alias.** When the full clone's host is offline, the app can't compute `root:<root_commit>` from the members left, so state written only under the root key would be lost until that host returns.
- **Read from the current key first, then the other aliases** in sorted order.
- **Claimed once.** Two groups can hold the same alias (a repository recreated at the same URL: two roots, one `key`). The group whose current key equals the alias owns it; otherwise the group with the smallest current key. The other group doesn't read or write that alias.

No migration step.

### Inside a group

- A group holds a list of **placements**, one per (host, project). No one-per-host limit; remove the count rule in `workspace-structure.ts:159`.
- Workspaces from every placement list under the group. When the group spans more than one placement, rows show `host · folder` (folder = the checkout's basename, or the workspace name for secondary workspaces).
- Group name: a placement's custom name wins, as today (`workspace-structure.ts:190-193`); with several, the active host's, then alphabetical. Otherwise the most common `name` among placements; ties go to the placement on the active host, then alphabetical.
- New workspace (+) in a multi-placement group asks which host and checkout when more than one is possible; defaults to the active host's main checkout.

## Today's data under this spec

| Project                                                                          | Joins by                                               | Group                                    |
| -------------------------------------------------------------------------------- | ------------------------------------------------------ | ---------------------------------------- |
| bakery `~/github/paseo`                                                          | root fee0f4f                                           | paseo                                    |
| M2 `~/github/paseo`                                                              | root fee0f4f                                           | paseo                                    |
| M2 `~/github/paseo-rs-v123`                                                      | root fee0f4f                                           | paseo                                    |
| M1 Pro `~/github/paseo-ios-build-latest`                                         | root fee0f4f                                           | paseo                                    |
| bakery and M2 `platform`                                                         | root f4c7489                                           | platform                                 |
| M1 Pro `platform` if it were still shallow                                       | no root; its `key` is in the platform group's base set | platform                                 |
| M2 `~`, `/private/tmp`, `ShipLightAI`, `ShipLightAI/test`, `luna-trial-20261203` | plain folders                                          | each its own project on the M2, as today |

## Edge cases

- Forks share their upstream's root, so they merge (user: yes).
- A project started by cloning a starter kit and re-pointing the remote shares the kit's root and merges with it. Known limitation until a per-group "keep separate" override exists.
- A GitHub template repo starts a new history: separate.
- A shared extra remote (a library, a starter kit, tooling) between two full clones has no effect: roots win. It can only misplace a rootless clone whose sole link is that remote.
- Adding or removing a remote on a rootless clone can move it between groups; the aliases keep saved state. The change shows after the next jj operation in the repo.
- A host on an older daemon sends no `shallow` and no `remotes`. Its `key` stands in for `remotes`. A shallow clone there still reports the shallow boundary as its root, so it forms a root group of its own, and roots win: it stays split until the host updates.
- Two hosts that each `jj git init` and commit before the first push to one new remote have different roots. They stay split although they share `origin`, until one of them re-clones.
- When `trunk()` doesn't resolve (a repo converted with `jj git init --colocate` whose default branch isn't `main`, `master` or `trunk`), the root comes from `@` (`root.rs:19-20`). A checkout sitting on an orphan branch (`gh-pages`) then reports a different root, cached until the daemon restarts, and splits. Existing behavior; set the `trunk()` alias in that repo.
- Monorepo subfolders are not separate projects.

## Tests

- Daemon: a shallow clone omits `root_commit` and sets `shallow`; after unshallowing and one jj operation the root is learned without a restart or reopen; a renamed remote yields the same root; `remotes` lowercases GitHub paths and drops local-path remotes; `workspace.move` prefers the checkout with the same remote, falls back to the same root, and the moved bookmark still tracks the source's remote.
- App (pure functions): one group per root across hosts, including two checkouts on one host; a rootless repo joins the root group sharing its `key`; a rootless repo joins through any shared remote (fork remote case); a project without `remotes` matches by `key`; a rootless component touching two root groups stays out of both, whole, and doesn't merge them; the `{x}`, `{x,z}`, `{z,y}` chain gives the same groups in every input order; two rootless clones sharing a remote form one group, transitively; full clones with a shared extra remote stay separate; plain folders never merge; saved state survives the key changing from `root:` to `remote:` and back; an alias shared by two groups goes to one of them; a custom name wins the group name; no section shows one group twice.

## Decisions (user, 2026-12-05)

1. Forks merge with upstream: yes.
2. Folders: shown only as the projects they already are (plain-folder projects, per host).
3. Remotes pointing at another machine: keyed as today.
4. Group key: roots are hard separators, so a group with a root is keyed by it. The key can still change for a group with rootless members (a root appears, or the only rooted member's host goes offline); the aliases protect saved state.
5. Contradictions with docs/jj.md: none with decision 1 once folders stay projects; `docs/jj.md:53` and the `types.rs` comments get corrected.
6. Matching (user, revised): a project keeps a set of remotes; a checkout with an overlapping remote joins. Roots win over remotes. Rootless clones connect through shared remotes and are placed as one component; a root group's set holds its rooted members' remotes only (second review, for order independence).
7. A moved workspace keeps pushing to the remote it pushed to on the source; the destination checkout adds that remote if it lacks it (user, 2026-12-05).

Build after the upstream merge settles: it touches shared files that read `.hosts` (about 20).
