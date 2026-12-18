# Phase 4 daemon performance

## Reproduce

Use the [benchmark](../../scripts/benchmark-daemon-parity.ts) on Linux with a built client,
a release RS daemon and the scripted ACP executable. Run the pairs on one host under
one heavy permit. Keep the order below so each half has two TS-first pairs and two RS-first pairs.

```sh
paseo-build exec -- npm run build:server
paseo-build exec -- cargo build --manifest-path rust/Cargo.toml -p paseo-agents --bin paseo-fake-acp
target=$(cargo metadata --manifest-path rust/Cargo.toml --format-version 1 --no-deps | node -pe 'JSON.parse(require("fs").readFileSync(0)).target_directory')
export PASEO_PARITY_FAKE_ACP="$target/debug/paseo-fake-acp"
export PASEO_PARITY_RS_BIN="$(command -v paseo-rs)"
paseo-build exec -- bash -ec '
  for daemon in ts rs rs ts ts rs rs ts ts rs rs ts ts rs rs ts; do
    node --import tsx scripts/benchmark-daemon-parity.ts "$daemon"
  done
' > /tmp/parity.jsonl
```

Each client starts a new daemon with a disposable home and a fresh loopback TCP
port. Boot runs from spawn to an accepted TCP connection, probed every 5 ms.
The TS test daemon loads source through tsx. Compare boot against the same
build setup only. Cold means the first directory subscription after project open.
Warm repeats the cycle on the same daemon after removing the terminal. Both
open a new subscription and wait for the directory. Create waits for the RPC and
the named row, then counts traffic for another 200 ms. Reconnect subscribes
on a fresh socket and checks the ID and title. The directory timings and bytes
exclude connection setup and hello.

Attach ends at the complete replay. Each cycle then types 50 single letters,
one at a time, and drains 2 MiB of printable ASCII over the same binary stream.
Echo and burst wait for both output and any correlated input response. TS sends
one-way input. RS calls `terminal.input`. Timeline reads fetch eight completed
turns ten times over a fresh connection, checking all eight prompts on every read.
The prompts each contain 64 KiB of repeated text. The scripted providers echo
the text and emit different metadata. The RS provider also emits tool and plan rows.
The separate paging run adds 56 short turns, fetches 32 rows per request from
the tail back to the start and checks all 64 prompts in order, five times.
These are times to decoded client state. They exclude painting, remote links
and emulator rendering.

## Measurements

2026-12-18, Linux 6.12 x86-64 KVM, four virtual Xeon CPUs at 2.20 GHz,
Node 26.13.1, TS workspace and installed RS `2612181139-eb5ce17d`.
One full pair exercised the harness before the eight measured pairs. The
machine was shared. The pool serialized heavy checks, but other processes
were active during some samples.

For each operation, take the median and nearest-rank p95 of `ms` across all
matching JSON records. Bytes are the median sum of WebSocket payloads in
both directions, including binary data and excluding frame overhead.
RPCs and new subscriptions are counts per action. CPU is total user plus
system time in ms across the measured intervals from `/proc/PID/stat`
(10 ms ticks, so zero can mean below resolution). Peak is the largest
process high-water mark observed through that step, rounded up to MiB from
`VmHWM`. Both resource columns list daemon first, then Node client.
They cover the main processes, excluding workers, holder processes, PTYs and
providers running separately. The client imports both SDKs. Boot client CPU
covers the readiness probe after imports. Client memory includes imports.
Setup between actions contributes to cumulative peaks but is outside CPU totals.

The final columns compare the p95s of the first and last four pairs and propose
a review budget in ms. Use the slower p95 plus the absolute difference between
the two, rounded up to 0.1 ms. For fewer than 20 observations the nearest-rank
p95 is the maximum. Treat these as prompts to repeat a measurement on matched
hardware. Keep automation off until repeated regressions are traced to the
operation responsible.

| Action         | Host |   n |    Median / p95 ms |     Bytes | RPC / sub |       CPU ms |  Peak MiB |          Half p95s | Review ms |
| -------------- | ---- | --: | -----------------: | --------: | --------: | -----------: | --------: | -----------------: | --------: |
| boot           | RS   |   8 |      34.92 / 60.93 |         0 |     0 / 0 |    180 / 170 |  57 / 391 |      60.93 / 34.92 |      87.0 |
| boot           | TS   |   8 | 9073.51 / 15780.23 |         0 |     0 / 0 | 96860 / 9620 | 755 / 394 | 15780.23 / 8959.34 |   22601.2 |
| burst          | RS   |  16 |    192.84 / 797.01 | 2,097,450 |     1 / 0 |   6810 / 700 | 216 / 393 |    797.01 / 275.99 |    1318.1 |
| burst          | TS   |  16 |   242.38 / 1163.85 | 2,097,468 |     0 / 0 |  1260 / 1820 | 768 / 398 |   1163.85 / 380.63 |    1947.1 |
| cold-attach    | RS   |   8 |       4.61 / 11.38 |       220 |     0 / 1 |      30 / 20 | 131 / 391 |       11.38 / 6.84 |      16.0 |
| cold-attach    | TS   |   8 |      17.87 / 32.32 |       539 |     0 / 1 |      80 / 70 | 767 / 397 |      32.32 / 17.96 |      46.7 |
| cold-create    | RS   |   8 |     51.11 / 106.19 |       497 |     1 / 0 |    1820 / 50 | 129 / 391 |     106.19 / 60.32 |     152.1 |
| cold-create    | TS   |   8 |  1341.93 / 1631.60 |       954 |     1 / 0 |     390 / 60 | 767 / 397 |  1631.60 / 1517.88 |    1745.4 |
| cold-open      | RS   |   8 |       9.45 / 22.34 |       425 |     0 / 3 |      50 / 30 | 124 / 391 |       22.34 / 9.71 |      35.0 |
| cold-open      | TS   |   8 |      16.81 / 30.53 |       365 |     0 / 1 |     110 / 80 | 767 / 397 |      30.53 / 22.98 |      38.1 |
| cold-reconnect | RS   |   8 |        6.06 / 7.81 |       569 |     0 / 3 |      60 / 10 | 131 / 391 |        7.71 / 7.81 |       8.0 |
| cold-reconnect | TS   |   8 |        2.85 / 3.79 |       570 |     0 / 1 |        0 / 0 | 767 / 397 |        3.79 / 3.10 |       4.5 |
| echo           | RS   | 800 |        5.68 / 9.04 |       113 |     1 / 0 |  6170 / 1000 | 202 / 392 |        9.41 / 8.90 |      10.0 |
| echo           | TS   | 800 |        8.87 / 9.81 |       147 |     0 / 0 |  2630 / 1560 | 768 / 399 |       10.30 / 9.60 |      11.1 |
| pages          | RS   |  40 |     89.50 / 160.01 | 1,147,651 |    14 / 0 |  3430 / 1560 | 225 / 422 |    210.28 / 132.78 |     287.8 |
| pages          | TS   |  40 |      22.40 / 67.61 | 1,100,579 |     4 / 0 |   760 / 1250 | 812 / 398 |      93.84 / 23.99 |     163.7 |
| timeline       | RS   |  80 |     56.31 / 114.29 | 1,060,824 |     1 / 0 |   4660 / 540 | 226 / 412 |     121.95 / 67.23 |     176.7 |
| timeline       | TS   |  80 |      21.70 / 57.74 | 1,056,513 |     1 / 0 |  3500 / 2980 | 797 / 398 |      60.22 / 45.46 |      75.0 |
| warm-attach    | RS   |   8 |        1.01 / 7.46 |       220 |     0 / 1 |        0 / 0 | 202 / 392 |        7.46 / 1.18 |      13.8 |
| warm-attach    | TS   |   8 |       7.56 / 32.25 |       539 |     0 / 1 |     120 / 20 | 768 / 397 |       32.25 / 8.34 |      56.2 |
| warm-create    | RS   |   8 |      16.62 / 24.30 |       497 |     1 / 0 |     1700 / 0 | 202 / 392 |      21.99 / 24.30 |      26.7 |
| warm-create    | TS   |   8 |     88.35 / 141.73 |       954 |     1 / 0 |      60 / 40 | 768 / 397 |     141.73 / 90.87 |     192.6 |
| warm-open      | RS   |   8 |        2.48 / 3.41 |       425 |     0 / 3 |      20 / 10 | 202 / 392 |        2.76 / 3.41 |       4.1 |
| warm-open      | TS   |   8 |        2.08 / 4.70 |       365 |     0 / 1 |      20 / 10 | 768 / 397 |        4.70 / 2.07 |       7.4 |
| warm-reconnect | RS   |   8 |        2.12 / 6.20 |       569 |     0 / 3 |      30 / 40 | 202 / 392 |        6.20 / 2.70 |       9.7 |
| warm-reconnect | TS   |   8 |       2.52 / 27.86 |       570 |     0 / 1 |      70 / 40 | 768 / 397 |       27.86 / 2.55 |      53.2 |

## What to investigate

- The RS timeline read p95 exceeded TS in both halves even for one RPC with
  similar bytes. Profile `agent.timeline.get` before attributing that cost to
  decoding or storage. The 64-turn walk also took 14 `agent.timeline.page`
  calls versus four TS fetches. Providers emitted different row counts, so
  compare equal row counts before changing page sizes.
- Both echo p95s exceeded the [historical L0 result](../terminal-performance.md).
  This run checks a non-editing Bash PTY and includes any input RPC response.
  Recheck input through `terminal.input` on RS and the TS terminal stream on
  an idle host before calling this a regression.
- The TS test daemon starts its terminal worker lazily. Cold create includes
  that startup. Separate worker CPU and memory are outside the main process
  measurements, so avoid comparing total terminal resource use from these rows.
