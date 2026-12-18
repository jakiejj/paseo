# Phase 5 history reads

## Workload

Use the [Phase 4 setup and metric definitions](phase4-performance.md). Run
[the same harness](../../scripts/benchmark-daemon-parity.ts) with `--history`
to skip terminals and add a second agent. Each invocation uses a fresh
disposable home and loopback TCP connection. The original agent
completes eight long turns for ten tail reads, then 56 short turns for five
walks from newest to oldest. Check each walk against one separate full read
by row identity, kind and text, including the 32-row page boundaries.

The scripted RS provider emits seven rows per turn, including thought, tool,
plan and turn-end rows. All 448 rows require 14 calls. For the matched agent,
TS repeats its scripted prompts. RS uses the same 64 user texts and replies
injected into the empty agent's disposable database. Neither provider runs
during the measured reads. Both clients check the same ordered kind and text
pairs for the 16-row tail and 128-row walk. Wire metadata and row keys differ.
Each walk uses the public API with a limit of 32 on both daemons and must
finish in four calls.

## Profile

An instrumented deploy build over `7b4397b4` ran once before the changes.
Read these as samples of where the time went. Compare builds using the
uninstrumented runs below. Each column shows the median per action after
summing stages across calls. Times are in ms. Columns have independent
medians.

| Read             | Decoded rows | Sent rows | Response bytes | Calls |   SQL | Projection | To Value | JSON encode | Transfer and other | Client decode |  Total |
| ---------------- | -----------: | --------: | -------------: | ----: | ----: | ---------: | -------: | ----------: | -----------------: | ------------: | -----: |
| timeline         |           56 |        56 |      1,060,737 |     1 |  1.74 |       0.97 |     0.98 |      107.31 |               4.81 |          2.54 | 123.31 |
| pages            |          461 |       448 |      1,146,253 |    14 | 10.31 |       3.98 |     5.99 |       77.94 |              24.62 |          5.80 | 142.33 |
| matched-timeline |           16 |        16 |      1,051,258 |     1 |  1.47 |       0.69 |     0.46 |       65.22 |               2.88 |          1.17 |  71.93 |
| matched-pages    |          131 |       128 |      1,070,470 |     4 |  2.74 |       0.82 |     1.26 |       55.51 |               5.60 |          1.45 |  66.83 |

To repeat the profile, time the database call and the conversion to
`TimelineItem` separately in `agents/src/store.rs`, then the method result
conversion in `core/src/registry.rs` and `serde_json::to_string` in
`core/src/server.rs::json_text`. Count decoded rows at the database return and
response bytes at encoder return. Exclude the reference reads. Client decode
covers the synchronous RS message callback including buffer conversion, JSON
parse and dispatch. Subtract these stages from elapsed time for transfer and
other work, which includes queuing, authorization, request handling and SDK
mapping. The residual cannot isolate TCP time.

The largest stage was encoding. The dependency optimization in the deploy
profile misses the generic serializer instantiated by `paseo-core`. The
deploy profile now uses level 1 optimization for that crate. Release and development
profiles stay unchanged. Backward paging now checks for another row in the
same SQLite snapshot without copying or projecting its payload. The next
page reads that payload once. Streaming rows can displace a stored row,
which also means older rows exist.

The focused lifecycle tests `timeline_pages_back_in_order` and
`timeline_page_does_not_decode_the_older_probe` passed. Repeat them from `rust/`
with `paseo-build exec -- cargo test -p paseo-agents --test lifecycle timeline_page`.
The latter uses a valid JSON payload with an unfamiliar kind to verify that
decoding a bad row only affects the page requesting it.

## Reproduce

Build the daemon in each checkout with
`paseo-build exec -- cargo build --manifest-path rust/Cargo.toml --profile deploy -p paseo-daemon`.
Keep the two binaries under separate paths. Use the same checkout of the
harness and scripted ACP executable for both. Set `BEFORE` and `AFTER` to
the two absolute binary paths. Run one smoke pair before taking samples.

```sh
for i in 1 2 3 4 5 6 7 8; do
  if [ $((i % 2)) = 1 ]; then order="ts rs"; else order="rs ts"; fi
  PASEO_PARITY_RS_BIN="$BEFORE" paseo-build exec -- bash -ec '
    for daemon do node --import tsx scripts/benchmark-daemon-parity.ts "$daemon" --history; done
  ' _ $order > "pair-$i.jsonl"
  PASEO_PARITY_RS_BIN="$AFTER" paseo-build exec -- node --import tsx \
    scripts/benchmark-daemon-parity.ts rs --history > "after-$i.jsonl"
done
```

## Measurements

2026-12-18 on Linux 6.12, four virtual Xeon CPUs at 2.20 GHz, Node 26.13.1.
The host was shared. TS and RS baseline pairs alternated order. Candidate
samples ran separately. The pool serialized the batches. The baseline
binary was the installed deploy build `2612181354-68cc45b8`, pinned before
the run. The candidate `2612181532-9d68fcfc` took 142 seconds to build with
three jobs and cached dependencies, including the rebuild of dependent
crates. This timing does not isolate the cost of the compiler setting.
The scripted provider gained a model-specific speed option after the second
pair. The option was disabled for all samples. CPU totals and peak MiB list
daemon first and client second.

| Read             | Build     |   n | Rows | Median / p95 ms |     Bytes | RPC / sub |      CPU ms |  Peak MiB |
| ---------------- | --------- | --: | ---: | --------------: | --------: | --------: | ----------: | --------: |
| timeline         | TS        |  80 |   16 |   20.88 / 55.47 | 1,056,534 |     1 / 0 | 1120 / 2830 | 766 / 421 |
| timeline         | RS before |  80 |   56 |  76.06 / 121.80 | 1,060,824 |     1 / 0 | 12530 / 420 | 201 / 426 |
| timeline         | RS after  |  80 |   56 |   36.61 / 96.18 | 1,060,824 |     1 / 0 |  5100 / 530 | 190 / 397 |
| pages            | TS        |  40 |  128 |  25.60 / 107.34 | 1,100,606 |     4 / 0 | 1080 / 2300 | 773 / 421 |
| pages            | RS before |  40 |  448 |  93.98 / 143.38 | 1,147,651 |    14 / 0 | 3350 / 1760 | 200 / 446 |
| pages            | RS after  |  40 |  448 |  50.74 / 108.67 | 1,147,651 |    14 / 0 | 1600 / 2820 | 190 / 417 |
| matched-timeline | TS        |  80 |   16 |   16.51 / 39.40 | 1,056,513 |     1 / 0 |  850 / 3310 | 775 / 421 |
| matched-timeline | RS before |  80 |   16 |   50.65 / 67.17 | 1,051,345 |     1 / 0 |  4030 / 280 | 200 / 450 |
| matched-timeline | RS after  |  80 |   16 |   17.14 / 29.38 | 1,051,345 |     1 / 0 |  1290 / 600 | 190 / 418 |
| matched-pages    | TS        |  40 |  128 |   20.52 / 73.49 | 1,100,599 |     4 / 0 |   990 / 920 | 776 / 421 |
| matched-pages    | RS before |  40 |  128 |   58.77 / 88.52 | 1,070,857 |     4 / 0 |  2290 / 870 | 200 / 464 |
| matched-pages    | RS after  |  40 |  128 |   22.87 / 31.81 | 1,070,857 |     4 / 0 |   800 / 500 | 190 / 432 |

## Remaining latency

The matched tail and walk both met the provisional p95 targets (58 ms and
68 ms). The original workload missed both. Keep the original numbers for
future comparisons. The matched run removes 320 rows from the walk and
starts later in the same process.

The first four original RS walks on each candidate process took 50.21 ms
at the median, with 40 ms daemon and 20 ms client CPU. The fifth took
105.00 ms, with 50 ms daemon and 320 ms client CPU. In a separate run,
adding `--trace-gc` to the Node invocation showed 55.1 ms of incremental
marking and a 7.58 ms compaction during the fifth walk (117.84 ms). Seven
of eight measured fifth walks took over 100 ms. Client CPU reached 310–330 ms
in those seven. The Node benchmark retains a full reference for comparison
and loads both SDKs. Its collection pauses do not measure app rendering.

A second control checked the original 56-row read against the same rows
after startup. On the candidate, stop the harness before adding the 56
short prompts, wait 2.5 seconds, then repeat the ten reads on the same
connection. Run four fresh processes with the default agent catalog probes
and four with `probe = false` under `[agents]`, alternating which runs first.

| Probes | First median / p95 ms | Settled median / p95 ms | First / settled daemon CPU ms for 40 calls |
| ------ | --------------------: | ----------------------: | -----------------------------------------: |
| On     |         37.83 / 44.32 |           21.94 / 33.97 |                                 2480 / 690 |
| Off    |         23.88 / 42.15 |           21.84 / 33.22 |                                 1990 / 700 |

The original 96.18 ms p95 did not recur in the control. Daemon CPU includes
concurrent work and fell after startup even with probes disabled. This
test cannot attribute the worst samples to a specific startup job. Keep
probes enabled and the original timing window intact.
