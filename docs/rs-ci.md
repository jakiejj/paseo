# Continuous build and deploy of Paseo RS

Timers on M2 and bakery build the newest `fork/main` commit and deploy it with `paseo daemon upgrade`. The M1 also builds the RS iOS app and coordinates signing and installation. The upgrade mechanics (drain, handover, trial, anchor) are in [rs-deploy.md](rs-deploy.md); this page covers the loop around them.

## Hosts

| Host   | Builds                                                               | Deploys                                                              | State   |
| ------ | -------------------------------------------------------------------- | -------------------------------------------------------------------- | ------- |
| M2     | Mac daemon and Paseo RS.app (arm64, `PASEO_RS_CARGO_PROFILE=deploy`) | `daemon upgrade` with the bundle; the app is relaunched after a pass | enabled |
| bakery | Linux daemon and the web bundle                                      | `daemon upgrade` with the binary, web bundle swapped on a pass       | enabled |
| M1 Pro | Unsigned Paseo RS iOS app for each new `fork/main`                   | Publishes to bakery; asks M2 to sign a candidate for iFirst          | enabled |

The M2 and bakery run in parallel. Neither waits for the other's verdict.

The M1 Pro's daemon unit ships disabled (`scripts/ci/sh.paseo.rs.ci-m1.plist`). Its CI role also owns iOS distribution:

1. On a new `fork/main` revision, the M1 builds `PaseoRS.app` unsigned with the pinned ET SDK and uploads `PaseoRS.app.tgz` plus a revision/checksum manifest to bakery's `~/.ios-xfer/`.
2. The M1 starts the M2 signer in a Paseo terminal on the M2 GUI session. The signer validates the bakery manifest and app bundle revision, signs the app once, records its revision/build number/signed `.app` path as the candidate, and installs it on iFirst (iPhone 13) only. SSH sessions cannot access the login keychain required by codesign.
3. The M2 finds the provisioning profile by its `ProvisionedDevices`. When fewer than 48 hours remain, the signer refreshes it with Xcode 16.2 and confirms the regenerated profile includes both phones.
4. The M1 daemon role still takes the M2's passed daemon bundle from bakery, checks its sha256 and `otool -L` (system libraries only), then runs `daemon upgrade`.

The iOS pipeline retries every timer tick. It reuses one checkout at `~/.paseo-rs/ci/ios-build`, keeping `node_modules` and skipping `npm ci` while the lockfile is unchanged. It rebuilds only when bakery does not hold the current `fork/main` revision, so a failed or unavailable phone is retried without rebuilding the app. The M2 signer skips a candidate already installed with a valid profile. A candidate is never promoted automatically: other phones stay on their current builds until you run the promote command below after checking iFirst. Rolling iFirst back holds that candidate so the timer does not reinstall it; a newer revision can still become the next candidate. The M1 never holds the signing identity or provisioning profile.

The M2 keeps signed apps and per-phone install history in `~/.ios-xfer/signed-builds`. Each phone retains its current signed app and the two most recent builds that preceded it. A rollback consumes the newest prior entry, so another rollback moves farther back. The candidate manifest at `candidate/manifest` records the candidate revision, `CFBundleVersion`, archive checksum, provisioning profile UUID and signed app path. History starts with the first install managed by this signer; an older app that was never saved as a signed `.app` cannot be restored by this workflow.

Run these commands in the M2 GUI login session, where the signing identity and `devicectl` are available:

```sh
paseo-rs-ios-sign-m2 promote           # install the recorded candidate on JYVJ (XS Max)
paseo-rs-ios-sign-m2 rollback iFirst   # restore iFirst's most recent retained prior build
paseo-rs-ios-sign-m2 rollback JYVJ     # restore JYVJ's most recent retained prior build
```

`rollback` also accepts a configured device UDID. Use `--dry-run` on `candidate`, `promote`, or `rollback` to print the selected build and device without signing, changing install history, or installing. The M1 builder accepts `scripts/ci/rs-ios-m1.sh <repo> <state> <bakery> --dry-run` to print the handoff plan without building or uploading.

## The loop

`scripts/rs-ci.sh <host> run` runs every five minutes (launchd `StartInterval` on the Macs, the `paseo-rs-ci.timer` user timer on bakery). Each run:

1. Takes a lock. A run that finds a build or trial still going exits.
2. Fetches `fork/main`. If it has not moved since the last run, it exits.
3. Builds only the newest commit. Commits that landed while a build was running are skipped; the next run picks up the newest.
4. On M1, after checking for a daemon bundle, the loop kickstarts the separate iOS LaunchAgent. That agent owns the build and M2 handoff, so it remains alive after the daemon loop exits. Launchd sends `SIGTERM` to background children when the daemon job exits, so the iOS build must run as its own job. Its five-minute interval retries builds, uploads, or installs that have not completed.
5. Deploys through the host's wrapper (`paseo-rs-deploy-mac` or `paseo-rs-deploy`), then waits for the verdict with `paseo daemon upgrades --wait`.
6. Records the verdict and sends one ntfy message per verdict.

The target's revision comes from jj (`main@fork`, nine characters). Every build runs with it in `PASEO_BUILD_REVISION`. The daemon label is `0.1.0-<revision>`; the iOS app label is `<app version>-<revision>`. Deploy verdicts and wrappers carry the same revision.

Rules:

- At most one deploy per host per 30 minutes. A newer commit that arrives inside the gap is built and deployed when the gap passes.
- A build failure marks the commit skipped on that host and keeps the current version. Building never waits for a deploy.
- A failed trial marks the commit skipped on that host (the daemon also remembers it as `fail`, so `--force` is needed to retry).
- Three consecutive failures on one host pause its deploys (`~/.paseo-rs/ci/paused`) and send an alert. Builds continue. Clear the pause by deleting the file.
- The M2 signs iOS apps with identity `403AF9D5998C138C86448DB4F54F9E2029ED3D1C`. It refreshes the personal-team profile when fewer than 48 hours remain. The profile filename can change; select it by team, bundle ID and both `ProvisionedDevices` entries.
- Profile refresh uses `DEVELOPER_DIR=/Applications/Xcode-16.2.0.app`, which has the iOS platform needed by these phones. Do not use Xcode 16.4 for profile refresh on this host.

## Rollback

`paseo daemon upgrade --rollback` runs the build the last pass replaced (`<install>.previous`) through the same trial. `scripts/rs-ci.sh <host> rollback` does the same and reports to ntfy. A rollback is not a deploy of a new commit, so the commit it rolls off stays skipped.

## Status

`scripts/rs-ci.sh <host> status` prints the host's last commit and verdict and its three newest upgrade records. On bakery with `RS_CI_PEERS` set, it also reads each listed host's state over ssh. The state lives in `~/.paseo-rs/ci/last`, `verdict.<commit>` and `rs-ci.log`.

## Files

| File                                        | What                                                                                 |
| ------------------------------------------- | ------------------------------------------------------------------------------------ |
| `scripts/rs-ci.sh`                          | the loop, status and rollback (installed to `~/.local/bin/rs-ci.sh`)                 |
| `scripts/ci/rs-ios-m1.sh`                   | unsigned M1 app build, bakery upload and M2 handoff                                  |
| `scripts/ci/rs-ios-sign-m2.sh`              | M2 candidate signing, iFirst install, explicit promotion and per-phone rollback      |
| `scripts/ci/sign-install.sh`                | validate and re-sign one archive, then stage or install its signed app on one iPhone |
| `scripts/ci/find-ios-profile.py`            | select a profile by team, bundle ID and provisioned devices                          |
| `scripts/ci/sh.paseo.rs.ci-m2.plist`        | M2 timer (launchd `sh.paseo.rs.ci-m2`)                                               |
| `scripts/ci/paseo-rs-ci.service` / `.timer` | bakery timer (`paseo-rs-ci.timer`)                                                   |
| `scripts/ci/sh.paseo.rs.ci-m1.plist`        | M1 daemon CI timer, disabled by default                                              |
| `scripts/ci/sh.paseo.rs.ci-m1-ios.plist`    | M1 iOS build/sign/install worker timer                                               |
| `rust/scripts/paseo-rs-deploy-mac`          | M2 build and deploy wrapper                                                          |
| `rust/scripts/paseo-rs-deploy-linux`        | bakery build and deploy wrapper                                                      |

Run `scripts/ci/install.sh m2` on the M2 to install the signer and M2 timer. Run `scripts/ci/install.sh m1` on the M1 to install both agents and enable their timers; each plist records `RS_CI_REPO` for the checkout used by CI. Enable bakery's with `systemctl --user enable --now paseo-rs-ci.timer`.
