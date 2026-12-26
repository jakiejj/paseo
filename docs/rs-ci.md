# Continuous build and deploy of Paseo RS

Timers on the Macs and Bakery target the newest commit on the fork’s `main` branch and deploy it with `paseo daemon upgrade`. The M1 also builds the RS iOS app and coordinates signing and installation. The upgrade mechanics (drain, handover, trial, anchor) are in [rs-deploy.md](rs-deploy.md); this page covers the loop around them.

## Hosts

| Host   | Builds                                                               | Deploys                                                              | State   |
| ------ | -------------------------------------------------------------------- | -------------------------------------------------------------------- | ------- |
| M2     | Mac daemon and Paseo RS.app (arm64, `PASEO_RS_CARGO_PROFILE=deploy`) | `daemon upgrade` with the bundle; the app is relaunched after a pass | enabled |
| bakery | Linux daemon and the web bundle                                      | `daemon upgrade` with the binary, web bundle swapped on a pass       | enabled |
| M1 Pro | Signed Paseo RS A for iFirst                                         | Deploys the M2 desktop bundle and updates iFirst                     | enabled |

Each Mac asks before installing an automatic desktop update. M2 runs the holder test and builds first, and M1 downloads first, so **Update now** installs a finished app. The panel floats above your work and leaves keystrokes, including Return and Escape, in your active app. Review the build labels, expected impact on agents and terminals, and up to six recent first-parent commit summaries. A red warning flags a required [agent holder restart](rs-deploy.md#holder-protocol-bumps) or unknown protocol compatibility. Click **Not now** before the countdown ends if you need to finish active work. The prompt appears before preflight, so a compatible [provider holder refresh](rs-deploy.md#holder-refreshes) still depends on agents going idle. Terminal holders follow the package version, which can stay the same across builds. Click **Update now** to start immediately or wait for the 10-second countdown. Focusing or hovering over the prompt pauses the countdown. Covering the panel completely or sending a new agent request on the target Mac during the countdown cancels it, and the next tick asks again. A Mac nobody can be at updates without the prompt, so M1 and M2 stay current while you are away. CI checks this from the shell before showing the panel: the display is asleep (`pmset -g systemstate` lacks `Graphics`), or the screen is locked or at the login window (the user's `IOConsoleUsers` entry in `ioreg`). `rs-ci.log` then shows `unattended: updating without prompt` with the reason. The panel's own check runs inside launchd and missed locked screens, which left the panel hidden on every tick. The next eligible tick offers the same build again without rebuilding it. When `main` has moved, M2 builds the newer commit once the unanswered build is 30 minutes old, so a prompt nobody answers costs at most one build per 30 minutes. `~/.paseo-rs/ci/built` names the build that is waiting. Deferring M2 also delays the bundle M1 needs. Manual deploys, rollbacks and iFirst installs run independently.

Before an app deployment on each host, and on the Macs only after the update is accepted, CI asks the live daemon to update each enabled, installed provider CLI with a built-in updater (currently Claude and Codex). Check `rs-ci.log` for versions and failures. An unavailable daemon or updater leaves deployment running so you can ship fixes during an outage. A rollback rolls back Paseo only. Timer ticks with no deployment and iOS-only jobs leave providers alone.

M2 publishes its last two passed desktop builds in `~/.paseo-rs/ci/mac-bundles/<revision>`. M1 requests the exact nine-character revision from M2. It checks the archive checksum, arm64 support, linked libraries and daemon version before staging it. Each host runs its own upgrade trial.

Desktop transfers require direct SSH between `m1.local` and `m2.local` with existing host trust and noninteractive login. CI binds to the local address on a directly connected Ethernet or Wi-Fi interface. A gateway, tunnel, missing Bonjour record or unavailable peer means a cache miss. Desktop archives never travel through Bakery.

On a miss M2 builds immediately. M1 has no build of its own. M2 deploys at most every 30 minutes, so it rarely has a bundle for the newest main. When the newest main has no bundle, M1 deploys the newest published bundle that descends from its installed revision, is an ancestor of main and is not skipped on M1. CI records that revision as seen and in the verdict, so the next tick still treats main as new and tries it again after the gap. With no eligible bundle, M1 retries on each timer tick, even if the revision stays the same. A tip bundle, when M2 has one, always wins. A missing or invalid archive leaves the installed app running. The iOS job runs independently.

## iFirst updates

M1 builds and signs alternating slots A (`sh.paseo.rs`) and B (`sh.paseo.rs.b`) in its login session. The installed mode is `ab`; the first candidate goes to the slot opposite the known-good slot. A new candidate stays pending until you check it on iFirst and mark it good. If it fails, leave the known-good slot unchanged and the next build replaces the failed candidate.

After an install, check `paseo-rs-ios-sign status` on M1 and exercise the candidate app on iFirst. Once it is healthy, run `paseo-rs-ios-sign mark-good B` (or `A`, matching the candidate slot). This records the slot for the next build. Do not mark a candidate good before checking it on the phone. `mark-good <slot> --dry-run` previews the change.

Set `RS_CI_IOS_MODE=ifirst-a` when installing or running the M1 job to keep the legacy A-only behavior. Reinstalling without an override preserves the mode stored in the existing iOS LaunchAgent; a fresh installation defaults to `ab`. In `ifirst-a`, A is replaced in place and there is no second installed copy to roll back to. M2 mirroring and fallback installation apply to `ifirst-a`; in `ab` mode, M1 installs the candidate directly on iFirst.

In `ifirst-a` mode, M1 sends the signed A archive to M2 over the same direct LAN route used by desktop CI. M2 checks the digest, code signature, team and bundle ID before caching it. A missed copy retries without reinstalling on the phone. M1 tries the paired device first. If that fails, it asks M2 to install that exact archive. Neither Mac filters the phone by network type. If neither can reach it through CoreDevice, the next timer tick retries the latest revision. Bakery is outside this path.

M1 owns the build counter and installation records. Check `paseo-rs-ios-sign status` there. Preview the next build and selected slot with `scripts/ci/rs-ios-m1.sh <repo> <state> --dry-run`; it uses the same `RS_CI_IOS_MODE` as the LaunchAgent. Keep the dedicated checkout at `~/.paseo-rs/ci/ios-build` to reuse dependencies when the lockfile is unchanged.

## The loop

`scripts/rs-ci.sh <host> run` runs every five minutes (launchd `StartInterval` on the Macs, the `paseo-rs-ci.timer` user timer on bakery). Each run:

1. Takes a lock. A run that finds a build or trial still going exits. With the lock held, it removes the `~/.paseo-rs/ci/pull-*` bundles a killed or stopped run left.
2. Fetches `main` from `RS_CI_REMOTE`. The M2 uses `origin` in `~/github/paseo`. The M1 and Bakery default to `fork`. If it has not moved since the last run, or the move [changes nothing this host ships](#what-triggers-a-build), it exits.
3. Builds only the newest commit. Commits that landed while a build was running are skipped; the next run picks up the newest. A run that has not started building gives way to a newer main (see the rules).
4. On M1, before checking for a daemon bundle, the loop kickstarts the separate iOS LaunchAgent. That agent owns the build and M2 handoff, so it remains alive after the daemon loop exits. Launchd sends `SIGTERM` to background children when the daemon job exits, so the iOS build must run as its own job. Its five-minute interval retries builds, LAN copies, or installs that have not completed.
5. Deploys through the host's wrapper (`paseo-rs-deploy-mac` or `paseo-rs-deploy`), then waits for the verdict with `paseo daemon upgrades --wait`. A web-only deploy has no trial and no verdict to wait for.
6. Records the verdict. The serving daemon posts it when ntfy is enabled. Set `RS_CI_NTFY` to a separate ntfy.sh topic for operator reports. CI skips its copy when the daemon posts to that URL. A rollback to an older daemon restores the previous CI delivery to the configured operator topic or the cluster topic.

The target's revision comes from jj (`main@fork`, nine characters). Every CI and packaging build runs with it in `PASEO_BUILD_REVISION`; a hand-run `cargo build` without it shows the plain version. In a labelled build, the stamp is that commit's committer time: `YYMMDDHHMM` in Pacific time (America/Los_Angeles, set explicitly because Bakery and the Macs run in different zones). The label people see is `<stamp>-<first 8 of revision>`, e.g. `2612140733-c8c76e54` for `c8c76e54f`, committed 2026-12-14 07:33 Pacific. The same commit gets the same label on every host and every rebuild. It shows in `paseo --version`, `host.info` and `daemon.status` (`version_label`), upgrade records (`to.label`), the desktop and web apps, and the iOS About screen as `<label> (A|B)`. `rust/crates/protocol/build.rs` and `scripts/build-revision.mjs` read the time from jj, then git, for the same revision the hash names (for a local build with changes, @'s committer time). An explicit `PASEO_BUILD_STAMP` wins; the Linux wrapper sets it because it also passes it to the web export. Builds without a revision (releases) show the plain version.

The label is for people. Verdicts, skip lists, `mac-bundles/<revision>`, `pull-<revision>` and the iOS slot manifests stay keyed by the nine-character revision, and version comparisons use the plain package version. To split a label, take the first 10 characters as the stamp. A rebuild of the same commit has the same label, so it counts as the same build where builds are compared by label (the agent holder's build check in [rs-deploy.md](rs-deploy.md)).

The Linux web and Mac renderer caches must track the Rust adapter source separately from the app dependency builds. Metro bundles it directly, so an adapter update can leave every dependency build up to date while invalidating the export. Refresh the installed deploy wrappers when their cache inputs change. A reused web export keeps the label of the revision that produced it, so the web app's own label can name an older revision than the daemon it ships with.

Upstream iOS releases derive their build number from the package version and beta number, with a reserved stable value. The RS device CI uses a separate counter so multiple builds of the same app version are distinguishable on the phone. It reserves one number per slot build, starting above `19002999`. Keep `~/.paseo-rs/ci/ios-last-build-number` when migrating or cleaning the M1 CI state. If you lose it, restore the highest number previously reserved before resuming builds. Failed builds can leave gaps. `CFBundleShortVersionString` remains the app version, and the About label carries the revision and slot.

Rules:

- At most one deploy per host per 30 minutes. A newer commit that arrives inside the gap is built and deployed when the gap passes.
- On M2 and Bakery a queued run is cancelled for a newer `main`. A run is queued until its first build step holds its pool permit or the upgrade starts, so this covers a `paseo-build exec` still waiting for its permit, provider updates on Bakery, and a prompt for a build an earlier tick finished. Timer ticks never overlap, so the run checks `main` itself with `git ls-remote` every `RS_CI_WATCH_SECS` (default 60). When `main` moves to a commit that is not an ancestor of the target, CI stops the queued work, logs `cancelled queued <old> for <new>` and starts over on the new `main`. A cancel is not a failure: no skip, no failure count, no alert, and the gap is unchanged. Once a build or upgrade has started it runs to the verdict, so no commit can starve another. The two sides race on one symlink, `lock/phase`, which the first build step points at `started` and the watcher at `cancel`. Only one can create it. A deploy wrapper that predates `RS_CI_PHASE` is treated as started when CI calls it. M1 never cancels, because a newer `main` does not give it a newer M2 bundle.
- A build failure marks the commit skipped on that host and keeps the current version. Building never waits for a deploy.
- A build or holder test that runs out of disk is not a failure. CI records the verdict `no-space`, alerts once per commit and tries the same commit again after the 30-minute gap. The commit is not skipped and does not count toward the pause.
- On a home cut over to the agent session holder, the commit's `holder_upgrades_from_the_previous_build` test runs before the deploy, with the installed binary as the previous build, in CI's own clone and target (`RS_CI_TEST_DIR`, default `~/.paseo-rs/ci/holder-test`). A failure records `test-failed`, skips the commit and counts toward the pause, with the live daemon untouched. A commit that predates the test skips it.
- A failed trial marks the commit skipped on that host (the daemon also remembers it as `fail`, so `--force` is needed to retry). When the Mac daemon rejects a previously failed binary hash, the wrapper reports `SKIPPED` and CI stops retrying that commit. The prior failure is not counted again.
- A daemon that refuses to start the upgrade, such as with the canary on a holder home, is not a failure. The deploy wrapper prints `REFUSED <commit> <reason>` and exits 3, and CI records the verdict `refused`, alerts once per commit and tries the same commit again after the 30-minute gap. The commit is not skipped and the refusal does not count toward the pause.
- An inconclusive trial, where no canary provider could run a turn ([provider outages](rs-deploy.md#provider-outages)), is not a failure either. CI records the verdict `inconclusive`, alerts once per commit and tries the same commit again after the 30-minute gap. The commit is not skipped and the trial does not count toward the pause. The deploy wrapper's follower logs it as `inconclusive, not a build failure`.
- Three consecutive failures on one host pause its deploys (`~/.paseo-rs/ci/paused`) and send an alert. Builds continue. Clear the pause by deleting the file.
- M1 needs the signing identity in its login keychain. M2 has the signed-in Xcode account. Its daily Aqua job checks both development profiles at 09:17 using Xcode 16.2, which has the platform for iFirst. When fewer than 48 hours remain, it builds a throwaway project to refresh the profile. Check `~/.ios-xfer/profile-renew.log` on M2. M1 fetches the selected slot’s replacement over the LAN when needed and checks the team, bundle ID, signing certificate, device and expiry. If M2 has no fresh profile, the install waits for a later tick. Private keys stay on their Macs.

## What triggers a build

CI compares the build a host runs with the new `main` and builds only when something that host ships differs. A skipped commit logs `changes nothing <host> ships since <revision>` in `rs-ci.log`, and the host stays on its older label. Hosts can therefore show different labels while running equivalent code.

| Change                                                       | bakery       | Mac bundle | iOS |
| ------------------------------------------------------------ | ------------ | ---------- | --- |
| Tests, docs, website, CI scripts                             | –            | –          | –   |
| Daemon (`rust/crates`)                                       | daemon + web | yes        | –   |
| Daemon code under `#[cfg(target_os = "linux")]`              | daemon + web | –          | –   |
| Shared app code (`packages/app`, `client`, `protocol`, …)    | web only     | yes        | yes |
| `.native`/`.ios` app files                                   | –            | –          | yes |
| `.electron` app files, `packages/desktop`, `packages/server` | –            | yes        | –   |

- The rules are the `RULES` table in `affected` (`scripts/rs-ci.sh`). A path that matches no rule builds everywhere, so add a rule when you add a top-level directory that ships nowhere. Add the path to the right rule when a build starts reading a file from an ignored directory.
- Rust unit tests and per-OS items live inside source files. CI drops `#[cfg(test)]` blocks and the other OS's blocks before comparing. It recognizes only plain `test`, `all(test, …)`, `target_os` and `not(target_os)` attributes on a block item. Any other shape counts as a change.
- The comparison starts at the installed build, not at the previous `main`. A docs commit on top of a failed or deferred daemon change still builds.
- A web-only deploy on bakery (`paseo-rs-deploy --web`) swaps the web app in place. The daemon, its agents and the trial are not involved.
- The Mac app and daemon ship in one bundle, so an app change still upgrades the daemon there.
- M1 iOS compares with the archive it last built and the known-good slot. It keeps retrying an install the phone missed.
- To force a build, run the host's deploy wrapper by hand. Check a range with `scripts/rs-ci.sh <host> affected <linux|web|mac|ios> <from> <to>`: exit status 10 means nothing changed.

## Concurrent builds

Use `paseo-build` for local checks on Linux and macOS. The RS CLI exposes the
same commands under `paseo build`. Both use the same host pool across projects.
The scheduler runs in the calling processes so daemon upgrades leave leases intact.

### Working with several agents

Use the bundled [paseo-build skill](../rust/crates/skills/bundle/paseo-build/SKILL.md)
for implementation and verification. The daemon includes it when the skill
selection is `all`. For a custom selection, add `paseo-build`. Start a new
agent session to pick up the updated tools and skill catalog. You can ask for
parallel work in plain language.

On Linux and macOS the daemon prepends wrappers for installed tools to each
new agent provider's PATH. Common Cargo, npm, Bun, pnpm, Yarn, Turbo, TypeScript,
Vitest and Xcode build commands take a heavy permit in their current directory.
The wrappers keep the ordinary working directory and exit status. Plain
root `npm ci` shares recipe installs as described below. Other commands do not
infer a recipe, copy the checkout or combine runs. Use an explicit recipe for
those benefits. A provider that resets PATH, a command with an absolute path,
or a custom script the wrappers don't recognize can bypass admission. Use
`exec` for those jobs. Keep interactive commands and long-running services
outside the gate.

For branches that predate the pool, run
`paseo-build register --from /trusted/main/paseo.json` in each project on the
host. Use a trusted file because recipes execute commands. Workspaces sharing
the same remote URL (`fork`, or else `origin`) inherit those recipes when their own `buildPool` section
is absent. To replace one known outdated section as well, pass
`--supersede /path/to/old/paseo.json`. Other branch recipes keep precedence.
Registration saves a copy, so repeat it when the defaults change. Check
`paseo-build list` from the older branch before running a recipe.

A host can prepend a private toolchain to recipe and in-place build commands by
placing the executables in `toolchains/<project-key>/bin` under the pool root.
The key is the same directory name used under a slot's `targets`. Checkouts
with different remote URL spellings have separate toolchains. The pool never
changes the login shell's Node or package manager.

```bash
paseo-build list
paseo-build run rust-check
paseo-build run lint --revision <commit>
paseo-build exec -- npm run typecheck --workspace=@getpaseo/app
paseo-build status
```

- Use `run` in a trusted checkout with a `paseo.json` recipe. It snapshots jj
  changes before queueing. A Git-only checkout needs a clean tree or an explicit
  commit. The job receives tracked files from Git archive, so ignored files,
  repository metadata and local services are unavailable. Keep any steps that
  need each other's outputs together.
- Use `exec --` for non-interactive builds that must write to an existing checkout.
  It reserves heavy capacity and leaves that directory alone afterward. Avoid
  overlapping writes in the same checkout. Deploys, holder tests, upstream sync,
  and setup scripts use this mode when the standalone binary is installed.
  Their dedicated directories and publication locks stay separate.
- Run inexpensive reads and small independent tests directly. For a lightweight
  snapshot check set `light: true` and omit installs. Each light job takes one
  slot. A regular recipe takes one slot and one heavy permit. Nested `exec`
  calls and shimmed tools inherit the heavy permit, also when a tool such as Turbo
  drops the environment: the pool then looks for the job among their parent processes.
  Keep daemons, services, signing sessions and
  detached work outside the pool. Children share a process group that is stopped
  when the build ends.

### Capacity and installation

Build with `cd rust && cargo build --release -p paseo-build`. Install the executable
from the Cargo target directory at `~/.local/bin/paseo-build` on each host.
Without it, installed scripts use their original serial commands. Put
`~/.paseo-rs/build-pool` on Btrfs or APFS outside any watched project. You can
override the root with an absolute `PASEO_BUILD_HOME`. Set `limits.json` there
when the pool is idle. Omitted fields use the host's defaults:

```json
{ "freeDiskGib": 20, "freeMemoryMib": 4096, "generations": 2 }
```

The default `heavy` is one permit per three CPUs and per 12 GiB of memory, from
1 to 16, and `slots` is twice that. A 12-core, 64 GiB Mac gets 4 heavy and 8
slots. A heavy job defaults to two compiler threads, so fewer permits leave
cores idle while agents queue. More permits than the CPUs can serve finish less
work: on M2 (12 CPUs, Dec 2026) the same command took 1.3 times as long with
5 to 7 jobs running as with fewer than 5, 2.1 times with 7 to 9 and 3.6 times with
11 or 12, so 6 permits did more than 12. If you set only one of `heavy` and `slots`, the
other adjusts to stay valid. `status` prints the limits in effect.
Use one slot on M1. Each host schedules independently. The slot limit covers
temporary build trees. It leaves agent editing workspaces and iOS installation
slots alone. A free permit goes to the project with the fewest running
jobs, and to the earliest arrival when projects tie. All checkouts of a
repository count as one project. Inside it, the checkout with the fewest running
jobs goes next, then the one that has waited longest since its last turn, so a
checkout that queues a dozen jobs cannot hold back the others. One project or
checkout alone can use every permit. While a job from an older `paseo-build`
waits, the whole queue follows that version's rule, so update the standalone
binary and the daemon together. `PASEO_BUILD_PRIORITY=deploy` queues a job ahead of normal waiters. It never
preempts a running build. The deploy wrappers and `rs-ci.sh` set it on each
`paseo-build exec` call only, so the daemon they start and its agents keep
normal priority. Don't set it for agent work. Low disk space pauses
admission and low available memory holds heavy work. Check `status` for capacity
and the waiting count before raising concurrency. Commands outside the pool can
still consume resources.

### Reuse and cleanup

Define recipes in `buildPool.recipes` in the project's `paseo.json`. Each step
has a relative `dir` and a `cmd` argument array. Enable `share` only for repeatable
checks without published files. Overlapping requests for the same project,
revision, recipe and environment can share a success. If the first run fails or
is cancelled, another waiter runs its own check. A later independent request
always runs again.

- `installs` names each package root and manager (npm, Bun or pnpm). Include
  extra files that affect installation in `inputs` relative to the project root.
  Use `private: true` if install scripts write required files outside
  `node_modules` or depend on machine state the cache cannot identify.
  A writer publishes a completed install atomically. Other jobs receive private
  copy-on-write clones. If cloning fails, the job installs privately.
  The pool keeps `generations` installs per package root, two by default. The
  one that matches the remote trunk goes last, because new checkouts start from
  it. Otherwise a branch that changes its lockfile twice would push it out.
  The npm shim and `paseo-build exec -- npm ci` share this cache at the
  checkout root when the root npm recipes agree on their inputs and allow
  sharing. Include patch scripts in `inputs`. A hit restores patched files
  and runs the root prepare script for checkout-specific setup. The first
  miss installs under the same writer lock as recipes. `--no-audit`,
  `--no-fund` and `--prefer-offline` share too. Other flags, subdirectories,
  deploys and revision-labelled commands use ordinary npm. Use
  `PASEO_BUILD_SEED=0` to force a private install. See
  [workspace caches](workspace-caches.md#npm-installs) for the create step.
- Keep Cargo targets private to the slot and project. New checkouts start from a
  [target snapshot](build-cache.md). Turbo uses its own cache
  keys within a project and step directory. Tests that must run every time
  should bypass Turbo's result cache.
- Declare individual files in `outputs` to publish a result directory on success.
  The caller owns published results. Source and scratch files disappear on exit.
  A killed supervisor leaves the slot unavailable while its process group is
  alive. The next lease clears leftover job files before unpacking a new tree.
  Only dependency and Rust target snapshots rotate automatically. Reclaim old results and
  compiler caches while idle if the disk floor blocks new jobs.

## Daemon rollback

`paseo daemon upgrade --rollback` runs the build the last pass replaced (`<install>.previous`) through the same trial. `scripts/rs-ci.sh <host> rollback` does the same with the [usual verdict notifications](#the-loop). A rollback is not a deploy of a new commit, so the commit it rolls off stays skipped.

## Status

`scripts/rs-ci.sh <host> status` prints the host's last commit and verdict and its three newest upgrade records. On bakery with `RS_CI_PEERS` set, it also reads each listed host's state over ssh. The state lives in `~/.paseo-rs/ci/last`, `verdict.<commit>` and `rs-ci.log`.

## Files

| File                                          | What                                                                          |
| --------------------------------------------- | ----------------------------------------------------------------------------- |
| `scripts/rs-ci.sh`                            | the loop, status and rollback (installed to `~/.local/bin/rs-ci.sh`)          |
| `scripts/ci/rs-ios-m1.sh`                     | M1 build and local signing handoff                                            |
| `scripts/ci/rs-ios-sign.sh`                   | M1 signing and install, M2 profile renewal and delivery                       |
| `scripts/ci/sign-install.sh`                  | validate and re-sign one slot archive, then stage or install it on one iPhone |
| `scripts/ci/find-ios-profile.py`              | select a profile by team, bundle ID and provisioned devices                   |
| `scripts/ci/sh.paseo.rs.ci-m2.plist`          | M2 timer (launchd `sh.paseo.rs.ci-m2`)                                        |
| `scripts/ci/paseo-rs-ci.service` / `.timer`   | bakery timer (`paseo-rs-ci.timer`)                                            |
| `scripts/ci/sh.paseo.rs.ci-m1.plist`          | M1 daemon CI timer, disabled by default                                       |
| `scripts/ci/sh.paseo.rs.ios-profile-m2.plist` | M2 daily A/B profile renewal check                                            |
| `scripts/ci/sh.paseo.rs.ci-m1-ios.plist`      | M1 iOS build/sign/install worker timer                                        |
| `rust/scripts/paseo-rs-deploy-mac`            | Mac build and deploy wrapper                                                  |
| `rust/scripts/paseo-rs-deploy-linux`          | bakery build and deploy wrapper                                               |

Run `scripts/ci/install.sh m2` on the M2 to install the signer and M2 timer. Run `scripts/ci/install.sh m1` on the M1 to install both agents and enable their timers; each plist records `RS_CI_REPO` for the checkout used by CI. Enable bakery's with `systemctl --user enable --now paseo-rs-ci.timer`.
