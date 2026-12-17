---
name: paseo-deps
description: Audit or reduce duplicate JavaScript dependencies across apps, align versions, and configure shared package storage with per-app resolution. Use when adding or upgrading dependencies, setting up apps, or reviewing node_modules disk usage. Skip routine installs.
---

# Share dependencies across apps

Aim for one resolved version per package across the project. Let the project's
package managers own the store and each app's dependency links. Keep each app
able to build in its intended environment.

## Choose scope

- When adding or upgrading a dependency, check sibling apps first. Reuse a
  compatible version and the existing store. For a new app, follow the project's
  workspace and linker conventions. Keep unrelated consumers unchanged unless
  the user requests wider alignment.
- `audit` is read-only. Use it when asked for opportunities or when scope is unclear.
- `align <package>` changes only the named dependency and necessary related entries.
- `optimize` applies consolidation and storage improvements within the requested scope.
- For an experiment, use a disposable copy. State which inputs you copied and
  whether you tested complete apps or a dependency-only reproduction.

## Map the installations

Read repository instructions, workspace globs and exclusions, manager pins,
lockfiles and CI install commands. Map each app to its install root. Respect
independent exports, release boundaries and standalone deploys. Exclude generated
trees, fixtures and vendored code unless they are intentional install targets.

Group direct declarations by package and consumer. Compare ranges with actual
lockfile resolutions and installed versions separately. Trace transitive duplicates
to their parents with the manager's why or list command. Check registry source,
integrity, patches, peer sets, target platform and native ABI before treating
two entries as interchangeable. A workspace link can cross a release boundary
even when the versions match.

## Converge versions

Prefer a version already locked that satisfies all consumers and security fixes.
Try native deduplication first. Reuse an existing workspace catalog or constraint
for direct dependencies where supported. Keep published library peer ranges
compatible with downstream users. For disjoint ranges, evaluate upgrading parents
and migrating consumers together, including major upgrades within scope. Never
force incompatible overrides or disable peer checks to get a single version.
Retain multiple versions as a last resort. Record the blocking consumer, constraint
or failing check and what would allow convergence. Label untested candidates pending.

## Share bytes

Inspect existing store settings and resolve representative files from each app.
For pnpm check the content-addressable store and virtual store links. For Bun
inspect the install cache, linker and workspace links. For npm check workspace
hoisting and dedupe. A download cache alone does not establish installed sharing.
Prefer native per-project settings and store reuse across independent installs.
Keep manager migrations and changes to global defaults within the user's scope.
Avoid manual links between apps, a writable union node_modules, or a Paseo store.

## Verify and report

Use pinned managers to regenerate affected locks and inspect churn. Reproduce
with clean frozen installs at each affected root. Check resolution from each
consumer, then run scoped builds, typechecks and tests following project rules.
Use paseo-build when available. Test standalone exports without ancestor dependencies.

Compare before and after versions, peer contexts and storage. Equal real paths or
device/inode pairs prove sharing for sampled files. Different inodes can still
share CoW blocks. Do not infer physical savings from logical sizes or summed du
output. Report measured savings or mark them unknown. List changes, remaining
exceptions, failed checks and unverified consumers.
