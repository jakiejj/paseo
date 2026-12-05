# Continuous build and deploy of Paseo RS

A timer on each host builds the newest `fork/main` commit and deploys it with `paseo daemon upgrade`. The upgrade mechanics (drain, handover, trial, anchor) are in [rs-deploy.md](rs-deploy.md); this page covers the loop around them.

## Hosts

| Host   | Builds                                                               | Deploys                                                              | State    |
| ------ | -------------------------------------------------------------------- | -------------------------------------------------------------------- | -------- |
| M2     | Mac daemon and Paseo RS.app (arm64, `PASEO_RS_CARGO_PROFILE=deploy`) | `daemon upgrade` with the bundle; the app is relaunched after a pass | enabled  |
| bakery | Linux daemon and the web bundle                                      | `daemon upgrade` with the binary, web bundle swapped on a pass       | enabled  |
| M1 Pro | nothing: takes the M2's bundle                                       | `daemon upgrade` with the bundle                                     | disabled |

The M2 and bakery run in parallel. Neither waits for the other's verdict.

The M1 Pro is not in the RS cluster yet. Its unit ships disabled (`scripts/ci/sh.paseo.rs.ci-m1.plist`). Enabling it means:

1. Replace `__HOME__` and load the plist with `launchctl bootstrap`, after removing `Disabled`.
2. Its daemon takes the bundle only after the M2's trial passes for the same commit. The M1 pulls it from the M2 over the LAN host `macusers-MacBook-Pro-2.local`, checks the sha256 and `otool -L` (system libraries only), then runs `daemon upgrade`.
3. The iOS app is built and installed to the phone from the same commit, and only when that commit passed on bakery. The phone talks to bakery. Its pass is the app launching and connecting to bakery over ET within two minutes. A personal-team profile expires after seven days, so the install repeats at least every six days even without new commits. A locked or unreachable phone is retried later, and the newest passed commit wins.

## The loop

`scripts/rs-ci.sh <host> run` runs every five minutes (launchd `StartInterval` on the Macs, the `paseo-rs-ci.timer` user timer on bakery). Each run:

1. Takes a lock. A run that finds a build or trial still going exits.
2. Fetches `fork/main`. If it has not moved since the last run, it exits.
3. Builds only the newest commit. Commits that landed while a build was running are skipped; the next run picks up the newest.
4. Deploys through the host's wrapper (`paseo-rs-deploy-mac` or `paseo-rs-deploy`), then waits for the verdict with `paseo daemon upgrades --wait`.
5. Records the verdict and sends one ntfy message per verdict.

The target's revision comes from jj (`main@fork`, nine characters). Every build runs with it in `PASEO_BUILD_REVISION`, so the daemon, the apps and the verdict carry one label, `0.1.0-<revision>`. The verdict line records that label next to the commit, and the deploy wrappers print `<attempt> <label>` on stdout.

Rules:

- At most one deploy per host per 30 minutes. A newer commit that arrives inside the gap is built and deployed when the gap passes.
- A build failure marks the commit skipped on that host and keeps the current version. Building never waits for a deploy.
- A failed trial marks the commit skipped on that host (the daemon also remembers it as `fail`, so `--force` is needed to retry).
- Three consecutive failures on one host pause its deploys (`~/.paseo-rs/ci/paused`) and send an alert. Builds continue. Clear the pause by deleting the file.
- Both Macs sign the app with `Apple Development: jakiej+apple@gmail.com (5Q3PRDUMBK)`, the identity in the M2's login keychain. The keychain access granted to one build is meant to carry over to the next build signed with the same identity. Check the first CI build on the M2 for a keychain prompt; if one appears, the signing step needs changing.

## Rollback

`paseo daemon upgrade --rollback` runs the build the last pass replaced (`<install>.previous`) through the same trial. `scripts/rs-ci.sh <host> rollback` does the same and reports to ntfy. A rollback is not a deploy of a new commit, so the commit it rolls off stays skipped.

## Status

`scripts/rs-ci.sh <host> status` prints the host's last commit and verdict and its three newest upgrade records. On bakery with `RS_CI_PEERS` set, it also reads each listed host's state over ssh. The state lives in `~/.paseo-rs/ci/last`, `verdict.<commit>` and `rs-ci.log`.

## Files

| File                                        | What                                                                 |
| ------------------------------------------- | -------------------------------------------------------------------- |
| `scripts/rs-ci.sh`                          | the loop, status and rollback (installed to `~/.local/bin/rs-ci.sh`) |
| `scripts/ci/sh.paseo.rs.ci-m2.plist`        | M2 timer (launchd `sh.paseo.rs.ci-m2`)                               |
| `scripts/ci/paseo-rs-ci.service` / `.timer` | bakery timer (`paseo-rs-ci.timer`)                                   |
| `scripts/ci/sh.paseo.rs.ci-m1.plist`        | M1 timer, disabled                                                   |
| `rust/scripts/paseo-rs-deploy-mac`          | M2 build and deploy wrapper                                          |
| `rust/scripts/paseo-rs-deploy-linux`        | bakery build and deploy wrapper                                      |

Enable the M2 timer with `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/sh.paseo.rs.ci-m2.plist` after copying the plist there with `__HOME__` replaced. Enable bakery's with `systemctl --user enable --now paseo-rs-ci.timer`.
