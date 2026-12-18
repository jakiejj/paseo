# Phase 4.3 device checks

## Disposable Mac upgrade

On 2026-12-18 the M2 Max ran macOS 15.5. The trial used temporary copies of the
previous and current RS executables, a new database and home, an ephemeral loopback
listener, and no cluster, ET listener, provider probes, hooks or agent canary.
The installed application and production daemon stayed in place. Sandbox mode
refuses upgrades, so the trial used a separate foreground daemon with these settings.

1. Start build `2612181123-da2dc7a1`. Call `daemon.update.check` before creating
   the temporary home's `update-countdown`, immediately after creation, with an
   mtime 16 seconds old and after removal. Observed `countdown_active` was
   false, true, false and false.
2. Run `daemon upgrade <candidate> --install <temporary executable> --trial-secs 2 --wait`
   with an invalid executable. Observed exit 1, `PreflightFailed` and a responsive
   original daemon with countdown false.
3. Retry with the copied current build. Observed exit 0, `Preflight → Trial → Pass`,
   countdown false and installed version `2612181139-eb5ce17d`. Stop the test
   daemon and remove the temporary directory and shell terminal.

## AppKit countdown and deferral

On M1 I ran the `fe0faf062` CI prompt in the logged-in macOS session with
disposable state and a QA title. With no input the real modal returned
`Update now` after 10.554 seconds. I also ran the CI postponement case in a
temporary copy with its shell response stub replaced by the real AppKit
dialog. A timer clicked the chosen button inside the test process. The first
harness attempt passed an extra argument to osascript and failed. After
correcting that invocation, Later postponed the next revision, the stored
deadline was about an hour ahead and Update now accepted the latest revision
after the fixture reset the deadline. Deployment itself stayed stubbed. The
separate real install checks use the CLI above and a remote app below.

## Mobile readiness

The M1 Pro runs macOS 27.0 (26A428), Xcode 27.2 (27B52) and the iOS 27.2
simulator runtime. The two simulator bundles
found outside DerivedData were build 19002999. Their JavaScript contained
`daemon.status` and no `daemon.update.check`, `daemon.update.apply`, `last_upgrade`
or `countdown_active`. The cached Agent Device CLI was version 0.21.46.
The M2's already booted iOS 18.2 simulator stayed untouched.

## Paired simulator

On the M1 I archived `eb5ce17d` to a temporary directory and copied the simulator
app and node dependencies there. I applied the checkout's lucide patch, rebuilt
client and audio dependencies and exported `packages/app/index.ts` with
`APP_VARIANT=rust`, Expo and Hermes. This exercises current JavaScript on the
older native shell. The app reported 0.21.5. A new iPhone Duo simulator failed
data migration on first boot and booted on retry. Agent Device paired it over
loopback to a separate M1 daemon. I chose Allow at the simulator's iOS
notification prompt. All steps below used this disposable pairing.

### Foreground and reopen

I started a local CLI upgrade to an invalid candidate. The daemon reported
`preflight_failed`. The app still had the original empty cursor before reopen.
After reopen it saved the failed attempt. I repeated the failure with a distinct
label and checked the cursor again. On the third attempt I tapped the foreground
**View host** prompt as soon as it appeared. The host page displayed the same
target as the daemon, the update error card and **Preflight failed**.

```text
daemon   PreflightFailed 246af5a0fcaa -> QA-bad-3 (28fca28ef02d)
app      [button] "View host"
tap      [text] "246af5a0fcaa → QA-bad-3"
         [other] "host-page-update-error"
         [text] "Preflight failed"
```

### Old host leaves progress stale

1. Connect directly to M1 build `2612172325-e2de2996` with the host page
   open. Send the simulator Home. From that Mac run a local CLI upgrade to
   `2612180942-6920acf2` with label `QA-next` and a five-second trial.
2. Wait for `Preflight → Trial → Pass`. Return to the app without terminating it.
   The same process still showed **Updating** for `246af5a0fcaa → QA-next`
   while the daemon reported `pass`. The app's persisted update cursor for
   that attempt still had `finished: false` and `announced: true`.
3. Terminate the simulator app and relaunch it. The same attempt now had
   `finished: true`. One **View host** button appeared and later disappeared.
   This was an in-app prompt. No OS banner tap was verified.

I rolled back using the same two binaries and a one-second trial. The rollback
passed. With the app back in the foreground the same attempt still had
`finished: false` after 20, 40, 60 and 80 seconds.

The single direct host served as both entry and destination. Both builds
omitted `upgrade_marker` in the only `host.list` row. Neither provided the
new countdown field in `daemon.update.check`. A reconnect during the trial
can read the in-progress record. After the verdict, the host revision and
reachability stay unchanged. Check invalidation in
`packages/app/src/runtime/host-discovery.rust.ts` and refresh on foreground
in `host-update-notices.tsx`. Repeat with a host that emits the marker before
attributing the behavior to all builds.

### Retest after the refresh fix

I rebuilt the same simulator app with the updated `host-update-notices.tsx`
(SHA-256 prefix `2bce80cb`). The staged and installed Hermes bundle digests
matched. App PID 75832 stayed alive across both trials.

- After Home and a five-second upgrade to `QA-repeat`, the app recorded the
  passed attempt as finished by the first sample four seconds after return.
- On rollback to `QA-fix-return` I waited for `finished: false` during an
  18-second trial and then sent the app Home. The same cursor read
  `finished: true` after Pass before I returned to the app. It stayed finished
  through three foreground samples. The stale progress did not recur.

I stopped the disposable daemon, deleted the new simulator and removed the
staged files. Existing simulator applications and physical phones were unchanged.

### OS delivery

Native delivery is remote-only. `packages/app/src/utils/os-notifications.ts`
returns false on native, so the foreground component cannot post a local
notification when the app goes to the background. With permission allowed,
I found no delivered alert containing the host update
marker after the background rollback. The app still held an unfinished trial.
I tested the OS separately by sending `simctl push` to the simulator with the
paired host ID, `kind: host-update` and a synthetic title. I saw a **QA update**
banner on the simulator Home screen. Agent Device dispatched a tap inside its
bounds and the app returned to the workspace composer. I could not establish
whether the runner activated the app first or iOS dispatched the notification
response. Leave native tap routing and actual background delivery open.

## Simulator links and remote initiation

A second disposable iOS 27.2 simulator used the same staging approach with
`fe0faf062`. Its host was an isolated M1 debug daemon reporting 0.0.9 with
a loopback feed and ephemeral Ed25519 key. I paired via the app's direct URI
form and allowed notifications. Both a warm open (including the system Open
prompt) and a cold open reached **Daemon** and showed the paired endpoint
online, with one Update card. The URL below tests the ntfy Click destination
independently of notification transport.

```sh
xcrun simctl openurl "$device" "paseo-rs://settings/hosts/$host_id/daemon"
```

1. I tapped Update and confirmed the restart. The deliberately incorrect
   download produced **Update failed** and a SHA-256 mismatch. The original
   worker remained online with Update available.
2. The first retry used a binary built with debug version overrides still
   enabled. It reported the old version. I reset the disposable host and
   removed the override from the replacement's configuration. With the older
   `6920acf2` target I saw **Socket is not connected** and an error card
   even though the daemon later reported 0.1.0. This target lacked
   `instance`. Both workers reported a build digest.
3. I repeated the interactive update from `012bb0d9` to `eb5ce17d`. The
   target and downloaded binary matched, the host kept its identity and
   the worker instance changed. The app displayed **Worker updated to 0.1.0**.
   The separate Version row still showed 0.0.9 during the same visit.
4. I rebuilt the app with the interrupted acknowledgement and settings cache
   fixes. I repeated the two taps from `012bb0d9` to the older `6920acf2`.
   The daemon changed from 0.0.9 to 0.1.0 and its SHA-256 prefix changed
   from `8b6db1c2` to `b1c8bca7`. The replacement omitted `instance`.
   The first snapshot after installation and another ten seconds later
   both showed **Worker updated to 0.1.0** and Version **0.1.0-6920acf29**
   on the same page.

The saved offer cursor contained `offered: "0.1.0"` when the same target
appeared again. Only one card was visible on each host-page snapshot. I did
not count background OS deliveries from those snapshots.

## Physical iPhone

M1 saw an unlocked, wired iPhone running iOS 27.2.1 with Developer Mode
enabled. I checked that slot B was absent, copied the staged iPhone build to
a temporary directory and signed it with the matching B development profile.
The disposable app used `sh.paseo.rs.b`, the label **Paseo QA B** and its
own URL scheme. Slot A retained its bundle ID and production URL schemes.
The system refused the first launch while locked. After unlock both the
initial and warm pairing launches succeeded, but the disposable host saw no
connection and the app had no corresponding update cursor.

I added a temporary startup call to `probeAndUpsertDirectConnection` in the
staged JavaScript, signed the app again and verified its signature. The call
used a separate M1 daemon on the private LAN and recorded the probe result
in slot B's AsyncStorage. The first attempt reported **Network is down**.
On retry the host ID matched, a TCP connection stayed open and the app
stored `offered: "0.1.0"`. The update and notification code stayed unchanged.

- With the app open I upgraded the test daemon from `012bb0d9` to `eb5ce17d`
  using the CLI. After **Preflight → Trial → Pass** the phone stored the
  matching attempt with `finished: true` and `announced: true`.
- I relaunched slot B using `devicectl device process launch --no-activate`
  and switched the daemon back to `012bb0d9`. The trial passed and the
  phone recorded the new attempt as finished and announced before reopen.
  I reopened slot B with `paseo-qa43://settings/hosts/<host_id>/daemon`.
  Two more samples showed the same cursor. The OS accepted the URL. I
  did not inspect the phone screen or verify a physical notification tap.

I uninstalled slot B and verified that its bundle ID was absent. I stopped
the disposable hosts and feeds, deleted the simulator and removed the staged
apps and credentials.
