# Workspace caches

`workspace.create` clones build caches (`target/`, `node_modules/`, `Pods/`, …) from the project's main checkout into the new workspace, copy-on-write. Clones share disk blocks with the source. Use the create report to see which caches were copied or skipped.

Populate ([jj.md](jj.md#workspace-creation)) runs first. This doc owns the rules and the clone step after it.

## What populate already does

On a copy-on-write filesystem, populate clones every top-level entry of the source except `.jj` and `.git`, ignored files included. After jj restores the requested revision, those ignored directories may belong to a different lockfile. The cache step checks the configured keys and reports mismatches even for existing directories. It preserves them except for the [npm replacement during creation](#npm-installs). Run a frozen install in the affected project if the report says the dependencies are stale.

The cache step can fill missing directories in two cases:

- **Sparse creates** (`workspace.create {sparse}`) clone only the sparse paths.
- **`[workspaces] populate_exclude`** leaves paths out on purpose.

Without copy-on-write, populate and this step both skip. Caches are never byte-copied.

## Rule format

| Field     | Meaning                                                                                                                                              |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`    | Identity. Layers merge by name.                                                                                                                      |
| `when`    | One glob or a list. Matched against each file's path in the main checkout. A bare name (`Cargo.lock`) matches at any depth. Each match is a trigger. |
| `path`    | The cache folder, relative to the trigger's directory.                                                                                               |
| `keys`    | Files, relative to the trigger's directory. The new workspace's copies must equal the main checkout's, byte for byte.                                |
| `busy`    | A marker, relative to the trigger's directory, in the main checkout. Held by another process means busy.                                             |
| `enabled` | Default `true`.                                                                                                                                      |

A trigger at `packages/app/ios/Podfile.lock` with `path = "Pods"` clones `packages/app/ios/Pods`.

A trailing `?` on a key allows the file to be absent from both trees. If you list keys, at least one must exist in both. Bun uses `["bun.lock?", "bun.lockb?"]` to support both formats. A switch between formats or a change to either file skips the clone. pnpm requires `pnpm-lock.yaml`.

Built-in rules are in `rust/crates/workspaces/src/caches/default-rules.toml`: cargo, npm, bun, pnpm, CocoaPods, and two Gradle rules.

## Layers

Three layers, later wins, merged by `name`:

1. **Built-in**: the shipped file above.
2. **User**: `[workspace_caches]` in `$PASEO_RS_HOME/config.toml` (default `~/.paseo-rs`).
3. **Project**: the `workspaceCaches` key in the repo's `paseo.json`.

Both the user and project layers take the same shape:

```json
{
  "workspaceCaches": {
    "enabled": true,
    "budgetMs": 5000,
    "rules": [{ "name": "npm", "enabled": false }]
  }
}
```

A layer sets only the fields it names. A rule new to the merge needs `when` and `path`; one that fails validation is logged and dropped. `enabled` and `budgetMs` at the top are the whole feature's switch and time budget, and the last layer that sets them wins.

The project layer uses `paseo.json` because a repo keeps one Paseo config file, and the TypeScript daemon already reads that file. Rules come from `workspaceCaches`. The npm lookup also reads `buildPool` and checks host tool versions. Neither step runs project scripts, so `project.trust` does not gate them. The user layer is TOML because `config.toml` is the daemon's config file.

## npm installs

The default npm rule compares the destination’s package lock with the installed
`node_modules/.package-lock.json`. Equal source and destination lockfiles can
both be newer than the installed packages. Missing optional or platform-specific packages alone do not indicate a stale install. The check needs a v2
or newer package lock. It checks recorded versions and links, and cannot
detect edits inside an installed package.

During creation only, a stale or absent root install can use a matching
[build pool install](rs-ci.md#concurrent-builds). The pool stages the root
and workspace directories together so that relative links resolve in the new
checkout. A busy writer, missing snapshot or failed clone leaves an inherited
tree in place. A report of `stale npm install` means you need to run
`paseo-build exec -- npm ci` before using it. Restoring an archived workspace
never replaces existing directories.

The snapshot key covers every dependency file in the repo except nested projects
that have their own `package-lock.json` and are absent from the root lockfile,
such as `packages/app/gpui`. If a root install script reads one of those, list
the file in the recipe's `inputs`.

## Safety

For an existing directory, `already present` means that the configured keys matched or the rule had no keys. A mismatch reports `already present, keys differ: <file>`. Outside the npm check above, neither result validates the installed contents, toolchain or platform. Treat these copies as a starting point for development. Build jobs need their own verified dependency snapshots.

For a missing directory, the first failure determines the skip reason.

1. **Source**: the main checkout has no such folder. `no source`.
2. **Keys**: a required file is missing, a file exists in only one tree, or the bytes differ. `keys differ: <file>`. If all listed keys are optional and missing, the reason is `no matching key files`.
3. **Busy**: the main checkout's marker is locked by another process. `busy`. An existing but unlocked marker does not block: cargo leaves `.cargo-lock` behind after each build, so existence alone is not a lock.
4. **Budget**: the step's time budget (`budgetMs`, default 5000) is spent. `time budget`. Checked before each clone, not during one.
5. **Copy-on-write**: the platform's clone call is unavailable for this pair of filesystems. `no copy-on-write`.
6. **Clone**: the populate cloner runs on the folder. On failure the partial folder is removed and the cache is skipped with the error.

A skip never fails the create. Detection walks the main checkout once, without `.gitignore` filtering. It skips `.jj`, `.git`, and any directory named as a rule's cache, so a cache is never searched for triggers. It stops at depth 8 and 100,000 entries. Two rules that name the same folder clone it once, with the earlier rule winning.

The main checkout and verified npm snapshots are the only donors. A sibling workspace as donor is not used: its caches can be half-written, and the key check covers only key files.

## Create result

`workspace.create` returns `caches`, one entry per trigger the step looked at:

```json
{ "rule": "cargo", "path": "target", "status": "cloned", "ms": 41 }
{ "rule": "npm", "path": "node_modules", "status": "skipped", "reason": "keys differ: package-lock.json", "ms": 0 }
```

`reason` is set only when skipped. The field is optional on the wire, so older clients ignore it. `workspace.list` does not return it: it's a create-time report, not stored state.

## CLI

```
paseo-rs workspace cache-rules [--project <id>]
```

Prints each effective rule and the layer it came from. Without `--project` the project layer is left out. With it, the project's `paseo.json` is included. The RPC is `workspace.cache_rules {project_id?}`, which returns the same data as JSON.

## Adding or disabling a rule

Add a rule to the repo's `paseo.json`:

```json
{
  "workspaceCaches": {
    "rules": [{ "name": "turbo", "when": "turbo.json", "path": ".turbo", "enabled": true }]
  }
}
```

Turn a built-in off with `{ "name": "npm", "enabled": false }` in the same place, or turn them all off with `"enabled": false` at the top. Run `paseo-rs workspace cache-rules --project <id>` to check that the rule merged as you expect. Built-in rules changed for every repo belong in `default-rules.toml`, with a test that the file parses.

## Files

- `rust/crates/workspaces/src/caches.rs`: rule model, layers, detection, clone step.
- `rust/crates/workspaces/src/caches/default-rules.toml`: built-in rules.
- `rust/crates/workspaces/src/caches/tests.rs`: unit tests.
- `rust/crates/workspaces/src/populate.rs`: the cloner this step reuses (`clone_into`).
- `rust/crates/protocol/src/types.rs`: `WorkspaceCache`, `CacheStatus`.
