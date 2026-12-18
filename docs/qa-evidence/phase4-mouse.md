# Phase 4.4 terminal mouse behavior

## Encoded input and raw messages

The same xterm sequence is used in three separate checks. The browser produces
it, and both daemon tests supply it as ordinary terminal input.

```text
press    ESC [ < 0 ; 1 ; 1 M
motion   ESC [ < 32 ; 1 ; 1 M
release  ESC [ < 0 ; 1 ; 1 m
```

Keep raw mouse messages disabled. The TS session ignores a legacy `mouse`
message. The RS adapter warns once and drops it. Its existing
`gates terminal colors and mouse independently from keyboard and resize`
case covers both direct and routed destinations with limited capabilities.
Neither PTY probe requires a separate mouse RPC.

## Browser

On Linux the earlier run of
`packages/app/src/terminal/runtime/terminal-emulator-runtime.browser.test.ts`
passed all 52 tests using system Chrome at Playwright's expected binary path.
That run preceded the resize, selection and wheel assertions.

The final focused run on Linux passed both selected tests (50 excluded).
The fixture loads the same xterm stylesheet as the app so the screen sits
inside the clipped viewport. Without that stylesheet a real wheel event
landed outside the terminal. With tracking enabled the resized emulator
emitted the three sequences above. After disabling modes 1002 and 1006,
dragging selected `select` and a Chromium wheel event moved the viewport
up from scrollback's end without any additional terminal input. A separate
ordinary shell click produced no input.

```sh
PASEO_TEST_CHROMIUM=/usr/bin/google-chrome npm run test:browser --workspace=@getpaseo/app -- src/terminal/runtime/terminal-emulator-runtime.browser.test.ts --bail=1 -t 'sends xterm SGR|ordinary shell clicks'
```

## Real PTYs

| Destination                 | Reproduction and result                                                                                                                                                                                                                                                                                                                                                                                                 |
| --------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| TS over a host route, Linux | From `packages/server`, run `npx vitest run src/server/connected-hosts/hosts.e2e.test.ts --bail=1 -t 'routed PTY accepts'`. One passed. The raw-mode child reported 50×10 after resize. Legacy down, move and up produced no output between the size line and the exact SGR input echoed by the child.                                                                                                                  |
| RS over a host route, Linux | [Recovery](phase4-recovery.md) exercised a 50×10 PTY over a backup entry. The primary resumed with exactly the SGR sequence and CRLF, without a replacement snapshot.                                                                                                                                                                                                                                                   |
| Older RS, macOS 15.5        | On the M2 Max I copied `2612181123-da2dc7a1` into a temporary home and launched on loopback. A PTY ran `stty -echo`, enabled modes 1002 and 1006 and piped stdin to a temporary file with `cat`. After resize to 50×10 the file was empty. Sending the SGR string and LF to flush canonical input wrote exactly the three sequences and LF. I removed the terminal, stopped the daemon and removed the temporary files. |

The browser owns the decision to emit bytes while tracking is active. The PTY
probes replay those bytes independently. They do not exercise an end-to-end
pointer gesture on a paired physical device.
