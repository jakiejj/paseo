# Phase 5.1 timeline rendering

## Measurement boundary

The Chromium test opens 200 decoded user rows through the RS subscription, timeline owner and
session store. It renders the last ten rows mounted and the rest virtualized in the app's web
stream strategy. The reader scrolls up 60 px, loads 200 more rows and receives a replay of the
original 200. The test checks all 400 ids in order and samples the top of row 394 every frame
for four frames after the prepend and again after replay.

The source returns objects in memory. Rows use the existing browser test's 40 px renderer in
a 500 × 200 viewport. This isolates client work from the network, daemon, route startup and
Markdown. The harness renders when the tail array changes. Render counts are invocations of
the strategy's row renderer. Store writes count session notifications. A frame sample is a
requestAnimationFrame boundary after React commits. It measures DOM readiness and layout,
not compositor presentation. Keep these measurements separate from daemon timings.

## Results

Eight runs per revision, including the first mount. Local jj snapshots
`e0edf30cb62215ee850dd01de41235afd7667a92` and `a9a9783db9a173eae14e6eaf67f4dc7488b0d9d6`.
Run the same browser fixture on both versions of the three production files. The after
fixture adds identity and rewind assertions after timing. Median and nearest-rank p95
in milliseconds follow. With eight samples p95 is the maximum.

| Boundary                            | Before median | Before p95 | After median | After p95 |
| ----------------------------------- | ------------: | ---------: | -----------: | --------: |
| Open to store commit                |          1.30 |       8.90 |         1.05 |      8.50 |
| Open to first frame at bottom       |         23.35 |      87.20 |        22.50 |     78.90 |
| Older request to store commit       |          7.75 |      21.20 |         1.20 |      2.80 |
| Older request to first stable frame |         36.85 |      83.70 |        28.15 |     42.30 |
| Same request to second frame        |         40.10 |     118.70 |        33.50 |     42.80 |
| Same request to third frame         |         50.00 |     119.50 |        50.00 |     50.20 |
| Same request to fourth frame        |         66.65 |     133.10 |        66.60 |     66.80 |

All runs rendered 19 rows on open and 19 on prepend. Replay went from 19 to zero.
Session writes across open, prepend and replay fell from four to two. The ordered
prepend now builds one position index instead of 200. The old path recreated settled
rows at the same revision and treated a missing empty head as a fresh array. The first
open still includes cold React and DOM work. Small differences on open are inconclusive.

Row 394 moved 0 px across the four frame checks and replay. After the timing window,
the eight runs simulated a missed rewind of the last one through eight rows. The
ordered ids matched replacement history, and the anchor retained identity and position
in each case where it survived. Timing annotations in the verbose output include each
run's cumulative frame times.

All 103 focused unit cases passed, including stale checkpoints, same-revision live
updates, overlapping pages, a delayed page overtaken by rewind, search invalidation
and the shared replica replay. All eight Chromium cases passed on both revisions.

## Reproduction

On the same Intel Xeon 2.20 GHz host, use Node 26.13.1, Vitest 4.1.7 and headless Chromium
148.0.7778.96 with the app's default browser project.

```sh
cd packages/app
paseo-build exec -- env PASEO_TEST_CHROMIUM="$HOME/.cache/ms-playwright/chromium_headless_shell-1223/chrome-headless-shell-linux64/chrome-headless-shell" npx vitest run src/agent-stream/strategy-web.browser.test.tsx --bail=1 --reporter=verbose -t 'RS pagination'
paseo-build exec -- npx vitest run src/subscriptions/timeline.test.ts src/timeline/store-timeline-owner.rust.test.ts src/timeline/replica.test.ts --bail=1
```

## Ownership across builds

`runtime/host-runtime.ts` resolves one viewed timeline owner per server. Initialization,
older history, outline jumps and chat find go through that runtime. The TS factory in
`timeline/store-timeline-owner.ts` returns null, so the runtime uses
`timeline/viewed-timeline-sync.ts` with observation and epoch/sequence cursors. The RS
factory in `timeline/store-timeline-owner.rust.ts` resumes the topic by revision and can
receive text between checkpoints at the same revision. Shared presentation consumes the
session store in either case. Keep the split until both transports agree on cursor,
retirement and live-text semantics.

Latest history, older history and the outline/search archive now use
`subscriptions/timeline.ts#readTimelinePage` for the request, cap and wire validation.
The archive keeps its independent cursor so a text search cannot move the reader.
The TS reducer queue already persists immediate commits. A second write is reserved for
turn transitions. An unchanged tail replay no longer republishes the same pagination flag
or copies the whole transcript to cache.

The plugin channel in `plugins/server-channel.ts` separately calls `client.observeTimeline`.
The RS chat override does not implement that plugin contract. This trace does not verify
plugin delivery, native scrolling or full route startup.
