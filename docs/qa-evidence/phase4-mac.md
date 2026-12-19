# Mac background notifications

On 2026-12-18 I used a disposable Electron profile on the M1 Pro running
macOS 27.0 (26A428). It connected to one temporary host,
`hst_76a242b2cce07d39` on localhost port 41433. All attempts used the
local CLI. I traced notification events in the main process inspector
and checked visibility, focus, route and saved attempt in the renderer.

## Live notification and click

The test used the Paseo RS 0.21.5 Electron shell from `eb5ce17d0`, an
ad hoc signature and a separate bundle ID `sh.paseo.qa43.banner`.
I replaced the notification module with the checkout's compiled handler
and exported the RS Electron renderer from `fe0faf062`. The renderer loaded
`index-be05a0a2193ff76a6abde1ce010d13d9.js`. The SHA-256
prefixes were `3fc6a6565cd6` for `host-update-notices.tsx` and
`f528c7f5cdd2` for `notifications.ts`. This run predates the separate
change to invalidate the daemon status query on completion.

macOS failed to validate the QA client in a temporary directory. From the
user's Applications directory, the QA app received its own permission
prompt. macOS initially suppressed its notifications. After the console
permission change, the system allowed banners, sound and Notification Center
for the QA app. The installed app's permission stayed unchanged.

1. Minimize the composer and start the upgrade to **QA43-Banner**.
   The renderer reported hidden and unfocused. At 14:18:45 PST macOS
   presented **Updating** as banner `6D7A-1E68`.
2. The daemon recorded Pass at 14:19:18. At 14:19:30 **usernoted** recorded
   a contents click on that progress notification, removed it and brought
   the app forward. Electron emitted one click.
3. The visible, focused window opened
   `paseo://app/settings/hosts/hst_76a242b2cce07d39/daemon`.
   The page showed **localhost:41433** and **Worker updated to QA43-Banner**
   once. The saved attempt was finished. No countdown or updating text remained.

On the next upgrade macOS received a click on progress banner
`FFE7-508C` at 14:20:19, before Pass at 14:20:34. The same host page
showed **Worker updated to QA43-Final** once after installation.

## Background replacement

I returned to the composer, minimized the window and started **QA43-Replace**.
I left it hidden through Pass. Electron logged one **show Updating**,
one **close Updating** and one **show Updated**. The saved attempt
`upg_ca8833ea39dbdcc3` finished without a reload. The macOS log for
the QA bundle showed the replacement in order.

| Time PST     | Notification Center event                   |
| ------------ | ------------------------------------------- |
| 14:20:55.647 | Presented progress banner `9A23-08A9`       |
| 14:21:04.538 | Removed delivered and displayed `9A23-08A9` |
| 14:21:04.795 | Presented verdict banner `3F7B-5267`        |

I left the verdict untouched for over two minutes. There was no additional
banner. Quitting removed the verdict at 14:23:27. On relaunch the composer
showed no update or countdown text, the saved attempt remained finished
and macOS presented no duplicate. Both real clicks were on progress notices.
The final verdict click was exercised only with a simulated event.

## Earlier bundle

The original signed app reported granted permission to JavaScript while
macOS logged Denied for `sh.paseo.rs`. Electron emitted show events but the
system presented records `0FFC-0E98` and `9CC9-8F7E` as none. A local upgrade,
invalid executable and retry produced Pass, PreflightFailed and Pass. The
older renderer retained an unfinished attempt after Pass. Reloading recovered
the verdict. In a separate run with the current handler and older renderer,
a hidden reload closed **Updating** and posted **Updated**. I simulated
clicks during those earlier checks. The live click above came from macOS.
