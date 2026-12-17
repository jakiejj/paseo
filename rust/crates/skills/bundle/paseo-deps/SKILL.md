---
name: paseo-deps
description: Audit, align and verify Rust and JavaScript/TypeScript dependencies in Cargo, Node.js and mixed repositories. Use for post-optimization reviews, dependency additions or upgrades, new apps or crates, shared package storage, Cargo build reuse, and target or node_modules disk usage. Skip routine installs.
---

# Share dependencies across apps and crates

Aim for one resolved version per package across the project. Let the project's
package managers own storage and resolution. Keep each app and crate
able to build in its intended environment.

## Choose scope

- When adding or upgrading a dependency, check sibling consumers first. Reuse a
  compatible version and the existing store. For a new app or crate, follow the project's
  workspace and linker conventions. Keep unrelated consumers unchanged unless
  the user requests wider alignment.
- `audit` is read-only. Use it when asked for opportunities or when scope is unclear.
- `verify` reviews an existing optimization without editing the checkout. Use
  it for follow-up reviews, including when the user supplies a baseline.
- `align <package>` changes only the named dependency and necessary related entries.
- `optimize` applies consolidation and storage improvements within the requested scope.
  For both edit modes, capture a baseline before edits and always run the
  verification workflow below on the final result. After fixes, repeat affected
  checks. If blocked, report partial results instead of claiming success.
- For an experiment, use a disposable copy. State which inputs you copied and
  whether you tested complete apps or a dependency-only reproduction.

## Detect the ecosystems

Find Cargo.toml and package.json files, including nested native modules.
Follow both workflows in mixed repositories. Group results by ecosystem and
workspace. Scope an ambiguous name with a manifest path before editing.
For example, `/paseo-deps align tokio in rust/Cargo.toml` targets one Cargo
workspace. A same-named npm package stays untouched.

Read repository instructions, workspace globs and exclusions, manager pins,
lockfiles and CI install commands. Map each app to its install root. Respect
independent exports, release boundaries and standalone deploys. Exclude generated
trees, fixtures and vendored code unless they are intentional install targets.

## Capture a baseline

For each affected root, record the goal, source revision and local changes,
manifest and lockfile hashes, manager and toolchain versions, target, profile,
features, resolved versions and existing exceptions. Record relevant storage,
timing and cache measurements with their commands and cache state. Keep the
summary in the conversation or an untracked location outside the checkout.
Give the user a reference they can reuse for a later `verify` request.

For standalone verification, use the supplied baseline or earlier evidence for
the same change. Reconstruct dependency versions from a known pre-change
revision when possible. Check that the diff covers the intended optimization
and separate concurrent edits. Never assume the parent commit is the baseline.
If evidence is missing, verify the current state and mark unsupported comparisons
unknown. Do not invent historical timings or treat missing measurements as zero.

## Converge versions

Prefer a version already locked that satisfies all consumers and security fixes.
Try native deduplication first. Reuse an existing workspace catalog or constraint
for direct dependencies where supported. Keep published library peer ranges
compatible with downstream users. For disjoint ranges, evaluate upgrading parents
and migrating consumers together, including major upgrades within scope. Never
force incompatible overrides or disable peer checks to get a single version.
Retain multiple versions as a last resort. Record the blocking consumer, constraint
or failing check and what would allow convergence. Label untested candidates pending.

## Rust and Cargo

Run from each workspace root so Cargo reads the intended configuration.
For a read-only audit, start with these commands.

```sh
cargo metadata --format-version 1 --no-deps --locked --offline
cargo tree --workspace --duplicates --locked --offline
```

Check members, exclusions, target and build directories. Compare the active
graph with Cargo.lock. Repeat for relevant targets and feature sets used by CI.
If offline resolution fails, inspect manifests and locks and report the missing
coverage. Keep the audit offline and leave lockfiles untouched.

- Trace each candidate with `cargo tree --workspace --locked --offline -i name@version`
  and inspect features with `-e features`. Separate distinct versions and sources
  from repeated builds of one version for host tools, targets or feature sets.
  Check normal, build, dev and target-specific edges.
- Reuse `[workspace.dependencies]` and `workspace = true` for compatible direct
  dependencies. Keep optionality and consumer-specific features in members.
  Check additive features and default features, Rust version requirements,
  native links, patches and standalone builds. Preserve independent lockfiles.
- For transitive drift, try a compatible locked version with
  `cargo update -p name@old --precise new` only in an edit scope. If ranges
  conflict, trace the parent upgrade needed. Review the lock diff and avoid
  blanket updates. Compare the resolved graph again after changes.
- Distinguish Cargo home registry and Git caches from compiled artifacts.
  Inspect target directory overrides, toolchains, profiles, target triples,
  flags and feature sets. Prefer existing workspace target reuse and isolated
  build pool slots or CoW seeds across checkouts. Avoid redirecting concurrent
  builds into one writable target or running cargo clean. Evaluate sccache
  with representative builds and cache hit statistics when in scope.
- Verify affected packages with locked, scoped checks, builds and focused tests
  under the project's supported features and targets. Check consumers separately
  when a workspace build could hide missing features.

## JavaScript and TypeScript

Group direct declarations by package and consumer. Compare ranges with actual
lockfile resolutions and installed versions separately. Trace transitive duplicates
to their parents with the manager's why or list command. Check registry source,
integrity, patches, peer sets, target platform and native ABI before treating
two entries as interchangeable. A workspace link can cross a release boundary
even when the versions match.

Inspect existing store settings and resolve representative files from each app.
For pnpm check the content-addressable store and virtual store links. For Bun
inspect the install cache, linker and workspace links. For npm check workspace
hoisting and dedupe. A download cache alone does not establish installed sharing.
Prefer native per-project settings and store reuse across independent installs.
Keep manager migrations and changes to global defaults within the user's scope.
Avoid manual links between apps, a writable union node_modules, or a Paseo store.

In edit modes, regenerate affected locks with pinned managers and inspect churn. Reproduce
with clean frozen installs at each affected root. Check resolution from each
consumer, then run scoped builds, typechecks and tests following project rules.
Test standalone exports without ancestor dependencies.

## Verify the result

Use paseo-build when available and respect project test limits. Run installs
and builds in isolated copies or build slots containing the exact changes.
Keep the user's working files, installed dependencies and caches intact.
Reuse passing evidence for unchanged inputs. Skip edit steps in standalone
verification and report proposed fixes separately.

1. **Resolution.** Repeat the graph inspection for the same consumers, features
   and targets. Compare direct and transitive versions, sources, peer contexts
   and duplicates. Explain every remaining split in scope. Check for unexpected
   lockfile churn, new overrides and missing consumers.
2. **Reproducibility.** Use clean frozen installs for JavaScript and locked
   Cargo builds for Rust. Confirm manifests and locks stay unchanged. Run the
   scoped checks above, including standalone builds for independent exports.
3. **Reuse.** Check actual resolution and file identities across consumers.
   Equal real paths or device/inode pairs establish sharing for sampled files.
   Different inodes may share CoW blocks. For Rust, compare a cold build in
   isolation with a repeat using the same inputs. Inspect Cargo freshness or
   compiler cache hit deltas. Distinguish hits from a skipped compilation.
4. **Regression prevention.** Check that new declarations follow workspace
   policies and that existing CI checks cover drift. Where practical, introduce
   a conflicting declaration in a disposable fixture and confirm the guard
   detects it. Distinguish written conventions from enforced checks.
5. **Impact.** Compare like-for-like install and build times, disk use and
   cache hits. Keep cold and warm comparisons separate. Report shared logical
   bytes separately from physical savings. Summed du output cannot establish
   incremental disk savings across CoW clones.

Report a verdict per goal with baseline, current result, delta, evidence and
exceptions. Mark a demonstrated regression or unmet requirement **failed**.
Use **incomplete** for missing required checks or an unproven improvement.
Mark **verified** only when the requested outcome and applicable checks pass.
Lead with failures, then gaps. Include the next concrete action for each.
