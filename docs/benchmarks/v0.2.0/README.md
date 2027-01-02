# 0.2.0 against 0.1.1

Both versions ran on the same day, in turns. The same benchmarks were built with the source of each version.

| | |
| --- | --- |
| Revision | `2f1b714`, which is the code of `962aa95`, with the benchmarks of `77e8a25` |
| Revision for the relay | `d84adf4`, which joins small pieces. `0e7ef2f` only skips that where there is nothing to join |
| 0.1.1 | The source of the crates at `c2fe62b`, with the benchmarks of `0db8d38` |
| Date | 2027-01-01 |
| Toolchain | Rust 1.101.0 (4fe83d837 2026-12-22) |
| Dependencies | [`Cargo.lock.txt`](Cargo.lock.txt) |
| Computer | Apple M5 Pro, 18 cores, macOS 27.3, on mains power |
| Runtime, network | Tokio with a thread for each core. Loopback, server and clients in one process |
| Samples | Three of everything, in turns. One of the stalled subscriber |

The commands are those of [the baseline](../v0.1.1/README.md), which also says how far to trust the numbers. Since
then, `relay_test` of `moqt` has become the test `relay` of `interop`. Latency
was measured at the rates of the baseline, for both versions. The relay has a benchmark of its own, whose workloads are
described in [`relay_bench.rs`](../../../interop/relay/relay_bench.rs):

```bash
cargo bench -p interop --bench relay -- --runs 3
```

The raw samples of 0.2.0 are next to this file, and those of 0.1.1 from the same day are in [`v0.1.1`](v0.1.1). The relay was
also measured at three revisions on the way to 0.2.0: [`before-turns`](before-turns), [`before-limit`](before-limit) and
[`before-joining`](before-joining), which is `2f1b714`. In
`relay.txt` of these folders, a panic with `JoinError::Cancelled` is the end of a measurement, and nothing went wrong there.

**Only one computer with macOS was measured, over loopback.** Nothing here says how 0.2.0 does on Linux, or on a
real network.

## What has changed

- **The core takes longer for each object,** by 19 to 53 percent. That is 0.14 to 0.8 µs. There are two
  reasons. Each request has queues of its own, so a host can read one without the others. And what the core
  hands out is a copy, so a small object no longer keeps a large buffer alive. That is why objects of 16,000
  bytes cost the most.
- **Throughput is as before, or a little less.** In Gbit/s, no workload with 1 or 4 clients differs by more than 6 percent.
  As the share of plain `quinn`, 0.2.0 has up to 4 percent less with one client and 1 MiB, and 3 to 8 percent less with
  four. With 10,000 bytes, it is from 1 percent more to 11 percent less. The turns of the driver are shorter now, so it is
  polled more often. With 16 clients, the computer is too busy for a comparison.
- **The median of the latency is 3 to 10 µs higher with 10,000 bytes,** which is 4 to 11 percent, in every workload.
  With 1 MiB and up to 4 clients it is from 7 percent less to 9 percent more, which is within what it changes from run to
  run. With 16 clients it is 2 to 19 percent more, but one version alone varies by up to 22 percent there.
- **Two runs were far off,** one of each version: a median of 51 ms for `draft22/web-quinn/1/1048576` with
  0.1.1, and of 65 ms for `draft22/quiche/4/10000` with 0.2.0. The baseline had such a run too. The cause is
  not known.
- **No object was dropped.** The fast subscriber next to a stalled one got all 3,000 groups every time.

For the relay:

- **Live objects no longer wait for the FETCHes of others.** Next to four FETCHes of 40,000 objects of one byte, the median
  was 1.8 s, and is 1 ms now.
- **A session with much to read lets others run sooner.** With 16 FETCHes in the session of a live subscriber, 1 percent
  of its objects were 94 ms late or more, and now it is 39 ms.
- **Namespaces that come and go hold up live objects much less.** With 4 sessions that publish and end them as fast
  as they can, and 32 that hear of each, the median was 38 ms, and is 5 ms now. With 16 such sessions, it is still 21 ms.
- **Very many tiny objects no longer block a connection.** With one FETCH of 40,000 objects of one byte, 1 percent of
  the turns of a driver took 0.1 s or more, and now it is 0.1 ms. With 16 such FETCHes, live objects were 165 ms late in the
  median, and are 1 ms late now. `quinn` kept a list of up to 50,000 pieces, and went through it from the beginning for each
  piece that it sent. Small pieces are joined now before `quinn` gets them.
- **Joining costs large objects nothing that we could measure.** One client and 1 MiB, eight runs in turns: a median of
  1.16 and 1.17 Gbit/s before, for the same program twice, and 1.20 after. Some earlier runs had 2 to 4 percent less after, but
  that did not come back. The samples are in [`before-joining/throughput.txt`](before-joining/throughput.txt), where `second` is
  the code of 0.2.0.

### Core

| Draft/tracks/objects per stream/bytes | 0.1.1, ns | 0.2.0, ns | Change |
| --- | --- | --- | --- |
| draft18/1/1/100 | 1887 | 2285 | +21 % |
| draft18/1/1/1200 | 1877 | 2240 | +19 % |
| draft18/1/1/16000 | 1871 | 2413 | +29 % |
| draft18/1/1000/100 | 615 | 758 | +23 % |
| draft18/1/1000/1200 | 614 | 773 | +26 % |
| draft18/1/1000/16000 | 615 | 913 | +48 % |
| draft18/100/1/100 | 2518 | 3134 | +24 % |
| draft18/100/1/1200 | 2483 | 3029 | +22 % |
| draft18/100/1/16000 | 2473 | 3246 | +31 % |
| draft18/100/1000/100 | 740 | 917 | +24 % |
| draft18/100/1000/1200 | 741 | 921 | +24 % |
| draft18/100/1000/16000 | 742 | 1075 | +45 % |
| draft22/1/1/100 | 1914 | 2289 | +20 % |
| draft22/1/1/1200 | 1916 | 2313 | +21 % |
| draft22/1/1/16000 | 1904 | 2578 | +35 % |
| draft22/1/1000/100 | 616 | 772 | +25 % |
| draft22/1/1000/1200 | 616 | 787 | +28 % |
| draft22/1/1000/16000 | 618 | 947 | +53 % |
| draft22/100/1/100 | 2514 | 3077 | +22 % |
| draft22/100/1/1200 | 2478 | 3055 | +23 % |
| draft22/100/1/16000 | 2470 | 3232 | +31 % |
| draft22/100/1000/100 | 741 | 923 | +25 % |
| draft22/100/1000/1200 | 737 | 924 | +25 % |
| draft22/100/1000/16000 | 740 | 1098 | +48 % |

### Throughput, as the share of plain `quinn` in the same run

Without the workloads for 16 clients.

| Draft/transport/clients/bytes | 0.1.1 | 0.2.0 |
| --- | --- | --- |
| draft18/quinn/1/1048576 | 1.01 | 1.01 |
| draft18/quiche/1/1048576 | 0.89 | 0.88 |
| draft18/web-quinn/1/1048576 | 1.03 | 1.02 |
| draft18/web-quiche/1/1048576 | 0.90 | 0.89 |
| draft22/quinn/1/1048576 | 1.01 | 1.01 |
| draft22/quiche/1/1048576 | 0.89 | 0.88 |
| draft22/web-quinn/1/1048576 | 1.03 | 0.99 |
| draft22/web-quiche/1/1048576 | 0.91 | 0.88 |
| draft18/quinn/4/1048576 | 1.08 | 1.01 |
| draft18/quiche/4/1048576 | 0.95 | 0.90 |
| draft18/web-quinn/4/1048576 | 1.05 | 1.00 |
| draft18/web-quiche/4/1048576 | 0.92 | 0.89 |
| draft22/quinn/4/1048576 | 1.07 | 0.99 |
| draft22/quiche/4/1048576 | 0.95 | 0.90 |
| draft22/web-quinn/4/1048576 | 1.06 | 0.99 |
| draft22/web-quiche/4/1048576 | 0.97 | 0.89 |
| draft18/quinn/1/10000 | 0.98 | 0.92 |
| draft18/quiche/1/10000 | 0.83 | 0.83 |
| draft18/web-quinn/1/10000 | 0.97 | 0.91 |
| draft18/web-quiche/1/10000 | 0.85 | 0.83 |
| draft22/quinn/1/10000 | 0.96 | 0.94 |
| draft22/quiche/1/10000 | 0.83 | 0.84 |
| draft22/web-quinn/1/10000 | 0.96 | 0.95 |
| draft22/web-quiche/1/10000 | 0.83 | 0.84 |
| draft18/quinn/4/10000 | 0.96 | 0.94 |
| draft18/quiche/4/10000 | 0.86 | 0.83 |
| draft18/web-quinn/4/10000 | 0.95 | 0.93 |
| draft18/web-quiche/4/10000 | 0.82 | 0.83 |
| draft22/quinn/4/10000 | 0.97 | 0.91 |
| draft22/quiche/4/10000 | 0.84 | 0.83 |
| draft22/web-quinn/4/10000 | 0.99 | 0.88 |
| draft22/web-quiche/4/10000 | 0.86 | 0.82 |

### Median of the latency

The median of three runs.

| Draft/transport/clients/bytes | 0.1.1, ms | Spread | 0.2.0, ms | Spread |
| --- | --- | --- | --- | --- |
| draft18/quinn/1/1048576 | 6.373 | 7 % | 6.845 | 8 % |
| draft18/quiche/1/1048576 | 7.147 | 10 % | 7.410 | 2 % |
| draft18/web-quinn/1/1048576 | 6.270 | 7 % | 6.618 | 10 % |
| draft18/web-quiche/1/1048576 | 7.380 | 8 % | 7.422 | 1 % |
| draft22/quinn/1/1048576 | 6.425 | 9 % | 6.618 | 6 % |
| draft22/quiche/1/1048576 | 7.343 | 12 % | 7.149 | 5 % |
| draft22/web-quinn/1/1048576 | 6.987 | 636 % | 6.609 | 5 % |
| draft22/web-quiche/1/1048576 | 7.074 | 9 % | 7.123 | 5 % |
| draft18/quinn/4/1048576 | 7.462 | 5 % | 7.914 | 6 % |
| draft18/quiche/4/1048576 | 9.118 | 6 % | 8.623 | 10 % |
| draft18/web-quinn/4/1048576 | 8.355 | 10 % | 7.804 | 9 % |
| draft18/web-quiche/4/1048576 | 8.690 | 10 % | 9.467 | 7 % |
| draft22/quinn/4/1048576 | 7.194 | 5 % | 7.496 | 2 % |
| draft22/quiche/4/1048576 | 9.178 | 10 % | 9.259 | 6 % |
| draft22/web-quinn/4/1048576 | 7.748 | 9 % | 7.780 | 4 % |
| draft22/web-quiche/4/1048576 | 9.107 | 9 % | 8.831 | 3 % |
| draft18/quinn/16/1048576 | 10.097 | 5 % | 11.375 | 5 % |
| draft18/quiche/16/1048576 | 10.027 | 9 % | 10.612 | 11 % |
| draft18/web-quinn/16/1048576 | 10.122 | 16 % | 10.905 | 18 % |
| draft18/web-quiche/16/1048576 | 10.531 | 17 % | 11.244 | 18 % |
| draft22/quinn/16/1048576 | 9.433 | 9 % | 11.221 | 22 % |
| draft22/quiche/16/1048576 | 9.697 | 11 % | 9.916 | 11 % |
| draft22/web-quinn/16/1048576 | 10.664 | 10 % | 11.166 | 22 % |
| draft22/web-quiche/16/1048576 | 10.630 | 12 % | 11.012 | 14 % |
| draft18/quinn/1/10000 | 0.076 | 3 % | 0.082 | 2 % |
| draft18/quiche/1/10000 | 0.075 | 3 % | 0.079 | 1 % |
| draft18/web-quinn/1/10000 | 0.076 | 4 % | 0.082 | 2 % |
| draft18/web-quiche/1/10000 | 0.075 | 3 % | 0.081 | 1 % |
| draft22/quinn/1/10000 | 0.078 | 3 % | 0.081 | 1 % |
| draft22/quiche/1/10000 | 0.076 | 4 % | 0.082 | 2 % |
| draft22/web-quinn/1/10000 | 0.078 | 3 % | 0.086 | 3 % |
| draft22/web-quiche/1/10000 | 0.077 | 3 % | 0.082 | 2 % |
| draft18/quinn/4/10000 | 0.077 | 3 % | 0.084 | 4 % |
| draft18/quiche/4/10000 | 0.076 | 4 % | 0.084 | 2 % |
| draft18/web-quinn/4/10000 | 0.080 | 6 % | 0.087 | 5 % |
| draft18/web-quiche/4/10000 | 0.079 | 6 % | 0.082 | 2 % |
| draft22/quinn/4/10000 | 0.080 | 4 % | 0.085 | 2 % |
| draft22/quiche/4/10000 | 0.080 | 4 % | 0.086 | 75759 % |
| draft22/web-quinn/4/10000 | 0.081 | 2 % | 0.084 | 4 % |
| draft22/web-quiche/4/10000 | 0.078 | 5 % | 0.083 | 1 % |
| draft18/quinn/16/10000 | 0.094 | 7 % | 0.101 | 2 % |
| draft18/quiche/16/10000 | 0.093 | 6 % | 0.102 | 2 % |
| draft18/web-quinn/16/10000 | 0.097 | 4 % | 0.105 | 2 % |
| draft18/web-quiche/16/10000 | 0.095 | 5 % | 0.104 | 3 % |
| draft22/quinn/16/10000 | 0.095 | 6 % | 0.105 | 2 % |
| draft22/quiche/16/10000 | 0.093 | 6 % | 0.101 | 2 % |
| draft22/web-quinn/16/10000 | 0.095 | 6 % | 0.104 | 3 % |
| draft22/web-quiche/16/10000 | 0.094 | 6 % | 0.102 | 3 % |

### Relay, with many FETCHes

Before: `191f35d`, without turns for the sessions and with the longer turns of the driver.

| Workload | Late p50 before, ms | After | Late p99 before, ms | After | Driver p99 before, ms | After |
| --- | --- | --- | --- | --- | --- | --- |
| fetch/1 | 3.4 | 3.8 | 24.7 | 22.3 | 2.5 | 2.0 |
| fetch/4 | 13.9 | 14.8 | 37.5 | 34.0 | 0.1 | 0.1 |
| fetch/16 | 17.8 | 17.5 | 43.0 | 36.2 | 0.0 | 0.0 |
| same/1 | 4.6 | 3.9 | 25.3 | 13.8 | 2.5 | 2.1 |
| same/4 | 9.1 | 5.5 | 32.6 | 28.3 | 9.0 | 3.4 |
| same/16 | 26.1 | 16.7 | 93.5 | 38.5 | 19.7 | 4.4 |
| tiny/1 | 0.4 | 0.7 | 5.6 | 1.3 | 131.9 | 0.1 |
| tiny/4 | 1835.7 | 0.9 | 2362.7 | 1.7 | 2.7 | 0.0 |
| tiny/16 | 1265.0 | 1.0 | 1610.4 | 2.0 | 0.2 | 0.1 |

### Relay, with namespaces that come and go

Before: `cbcb5d1`, without a limit for the commands.

| Workload | Late p50 before, ms | After | Late p99 before, ms | After | Namespaces/s before | After |
| --- | --- | --- | --- | --- | --- | --- |
| names/1 | 1.6 | 0.9 | 8.4 | 3.3 | 10581 | 23477 |
| names/4 | 38.1 | 4.5 | 144.6 | 7.7 | 17077 | 26251 |
| names/16 | 34.0 | 20.8 | 119.4 | 31.8 | 17408 | 23616 |

# All numbers of 0.2.0

## Core

| Draft/tracks/objects per stream/bytes | ns per object | Spread |
| --- | --- | --- |
| draft18/1/1/100 | 2285 | 1 % |
| draft18/1/1/1200 | 2240 | 1 % |
| draft18/1/1/16000 | 2413 | 2 % |
| draft18/1/1000/100 | 758 | 1 % |
| draft18/1/1000/1200 | 773 | 3 % |
| draft18/1/1000/16000 | 913 | 1 % |
| draft18/100/1/100 | 3134 | 0 % |
| draft18/100/1/1200 | 3029 | 2 % |
| draft18/100/1/16000 | 3246 | 2 % |
| draft18/100/1000/100 | 917 | 1 % |
| draft18/100/1000/1200 | 921 | 1 % |
| draft18/100/1000/16000 | 1075 | 1 % |
| draft22/1/1/100 | 2289 | 1 % |
| draft22/1/1/1200 | 2313 | 1 % |
| draft22/1/1/16000 | 2578 | 2 % |
| draft22/1/1000/100 | 772 | 2 % |
| draft22/1/1000/1200 | 787 | 3 % |
| draft22/1/1000/16000 | 947 | 3 % |
| draft22/100/1/100 | 3077 | 2 % |
| draft22/100/1/1200 | 3055 | 1 % |
| draft22/100/1/16000 | 3232 | 2 % |
| draft22/100/1000/100 | 923 | 2 % |
| draft22/100/1000/1200 | 924 | 1 % |
| draft22/100/1000/16000 | 1098 | 3 % |
| pieces/10000/1 | 1940200 | 2 % |
| pieces/10000/10 | 197878 | 2 % |
| pieces/10000/100 | 23001 | 1 % |
| pieces/10000/1200 | 4544 | 3 % |
| pieces/10000/16000 | 2550 | 1 % |
| pieces/10000/whole | 2487 | 1 % |
| pieces/100000/1 | 19091956 | 1 % |
| pieces/100000/10 | 1939950 | 2 % |
| pieces/100000/100 | 207816 | 2 % |
| pieces/100000/1200 | 24767 | 3 % |
| pieces/100000/16000 | 9628 | 1 % |
| pieces/100000/whole | 8198 | 3 % |
| pieces/1000000/1 | 191451000 | 1 % |
| pieces/1000000/10 | 19337096 | 2 % |
| pieces/1000000/100 | 2048141 | 1 % |
| pieces/1000000/1200 | 213519 | 4 % |
| pieces/1000000/16000 | 63094 | 2 % |
| pieces/1000000/whole | 55995 | 1 % |

## Throughput

| Draft/transport/clients/bytes | Gbit/s | Spread | Of plain quinn | Spread |
| --- | --- | --- | --- | --- |
| without-moqt/1/1048576 | 1.184 | 8 % | 1.00 | 0 % |
| draft18/quinn/1/1048576 | 1.192 | 5 % | 1.01 | 4 % |
| draft18/quiche/1/1048576 | 1.040 | 4 % | 0.88 | 7 % |
| draft18/web-quinn/1/1048576 | 1.162 | 8 % | 1.02 | 4 % |
| draft18/web-quiche/1/1048576 | 1.051 | 4 % | 0.89 | 4 % |
| draft22/quinn/1/1048576 | 1.176 | 6 % | 1.01 | 2 % |
| draft22/quiche/1/1048576 | 1.027 | 6 % | 0.88 | 5 % |
| draft22/web-quinn/1/1048576 | 1.159 | 7 % | 0.99 | 1 % |
| draft22/web-quiche/1/1048576 | 1.039 | 4 % | 0.88 | 5 % |
| without-moqt/4/1048576 | 0.973 | 5 % | 1.00 | 0 % |
| draft18/quinn/4/1048576 | 0.983 | 7 % | 1.01 | 1 % |
| draft18/quiche/4/1048576 | 0.879 | 7 % | 0.90 | 1 % |
| draft18/web-quinn/4/1048576 | 0.964 | 4 % | 1.00 | 1 % |
| draft18/web-quiche/4/1048576 | 0.875 | 8 % | 0.89 | 2 % |
| draft22/quinn/4/1048576 | 0.965 | 6 % | 0.99 | 1 % |
| draft22/quiche/4/1048576 | 0.871 | 9 % | 0.90 | 3 % |
| draft22/web-quinn/4/1048576 | 0.971 | 6 % | 0.99 | 1 % |
| draft22/web-quiche/4/1048576 | 0.876 | 13 % | 0.89 | 7 % |
| without-moqt/16/1048576 | 0.658 | 2 % | 1.00 | 0 % |
| draft18/quinn/16/1048576 | 0.742 | 28 % | 1.14 | 29 % |
| draft18/quiche/16/1048576 | 0.608 | 5 % | 0.91 | 6 % |
| draft18/web-quinn/16/1048576 | 0.552 | 28 % | 0.85 | 29 % |
| draft18/web-quiche/16/1048576 | 0.619 | 5 % | 0.93 | 7 % |
| draft22/quinn/16/1048576 | 0.695 | 30 % | 1.04 | 29 % |
| draft22/quiche/16/1048576 | 0.618 | 2 % | 0.92 | 3 % |
| draft22/web-quinn/16/1048576 | 0.571 | 29 % | 0.87 | 27 % |
| draft22/web-quiche/16/1048576 | 0.618 | 4 % | 0.95 | 3 % |
| without-moqt/1/10000 | 1.165 | 4 % | 1.00 | 0 % |
| draft18/quinn/1/10000 | 1.079 | 4 % | 0.92 | 4 % |
| draft18/quiche/1/10000 | 0.931 | 5 % | 0.83 | 10 % |
| draft18/web-quinn/1/10000 | 1.078 | 6 % | 0.91 | 6 % |
| draft18/web-quiche/1/10000 | 0.980 | 5 % | 0.83 | 1 % |
| draft22/quinn/1/10000 | 1.100 | 2 % | 0.94 | 1 % |
| draft22/quiche/1/10000 | 0.978 | 2 % | 0.84 | 1 % |
| draft22/web-quinn/1/10000 | 1.106 | 3 % | 0.95 | 1 % |
| draft22/web-quiche/1/10000 | 0.978 | 4 % | 0.84 | 3 % |
| without-moqt/4/10000 | 0.951 | 4 % | 1.00 | 0 % |
| draft18/quinn/4/10000 | 0.890 | 3 % | 0.94 | 1 % |
| draft18/quiche/4/10000 | 0.794 | 4 % | 0.83 | 0 % |
| draft18/web-quinn/4/10000 | 0.881 | 5 % | 0.93 | 2 % |
| draft18/web-quiche/4/10000 | 0.804 | 5 % | 0.83 | 2 % |
| draft22/quinn/4/10000 | 0.865 | 7 % | 0.91 | 3 % |
| draft22/quiche/4/10000 | 0.783 | 4 % | 0.83 | 0 % |
| draft22/web-quinn/4/10000 | 0.864 | 3 % | 0.88 | 8 % |
| draft22/web-quiche/4/10000 | 0.776 | 3 % | 0.82 | 3 % |
| without-moqt/16/10000 | 0.633 | 6 % | 1.00 | 0 % |
| draft18/quinn/16/10000 | 0.604 | 35 % | 0.97 | 36 % |
| draft18/quiche/16/10000 | 0.514 | 20 % | 0.79 | 31 % |
| draft18/web-quinn/16/10000 | 0.496 | 34 % | 0.83 | 38 % |
| draft18/web-quiche/16/10000 | 0.478 | 16 % | 0.80 | 7 % |
| draft22/quinn/16/10000 | 0.424 | 30 % | 0.67 | 38 % |
| draft22/quiche/16/10000 | 0.480 | 3 % | 0.74 | 11 % |
| draft22/web-quinn/16/10000 | 0.481 | 17 % | 0.74 | 28 % |
| draft22/web-quiche/16/10000 | 0.498 | 10 % | 0.79 | 16 % |

## Latency at half of that

| Draft/transport/clients/bytes | Offered Gbit/s | Achieved | Delivered | Dropped | p50 ms | Spread | p99 ms | Spread |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| draft18/quinn/1/1048576 | 0.5530 | 0.5536 | 297 | 0 | 6.845 | 8 % | 7.691 | 99 % |
| draft18/quiche/1/1048576 | 0.5000 | 0.5018 | 270 | 0 | 7.410 | 2 % | 9.104 | 150 % |
| draft18/web-quinn/1/1048576 | 0.5550 | 0.5530 | 297 | 0 | 6.618 | 10 % | 9.792 | 148 % |
| draft18/web-quiche/1/1048576 | 0.4955 | 0.4960 | 267 | 0 | 7.422 | 1 % | 10.602 | 1137 % |
| draft22/quinn/1/1048576 | 0.5610 | 0.5592 | 300 | 0 | 6.618 | 6 % | 10.981 | 51 % |
| draft22/quiche/1/1048576 | 0.5045 | 0.5024 | 270 | 0 | 7.149 | 5 % | 10.811 | 164 % |
| draft22/web-quinn/1/1048576 | 0.5435 | 0.5425 | 291 | 0 | 6.609 | 5 % | 11.858 | 72 % |
| draft22/web-quiche/1/1048576 | 0.5005 | 0.5029 | 270 | 0 | 7.123 | 5 % | 12.302 | 44 % |
| draft18/quinn/4/1048576 | 0.4545 | 0.4527 | 243 | 0 | 7.914 | 6 % | 8.834 | 27 % |
| draft18/quiche/4/1048576 | 0.4015 | 0.4027 | 216 | 0 | 8.623 | 10 % | 11.023 | 31 % |
| draft18/web-quinn/4/1048576 | 0.4405 | 0.4395 | 237 | 0 | 7.804 | 9 % | 9.277 | 11 % |
| draft18/web-quiche/4/1048576 | 0.3835 | 0.3859 | 207 | 0 | 9.467 | 7 % | 10.456 | 38 % |
| draft22/quinn/4/1048576 | 0.4635 | 0.4642 | 249 | 0 | 7.496 | 2 % | 8.627 | 12 % |
| draft22/quiche/4/1048576 | 0.4020 | 0.4027 | 216 | 0 | 9.259 | 6 % | 10.269 | 1905 % |
| draft22/web-quinn/4/1048576 | 0.4660 | 0.4680 | 252 | 0 | 7.780 | 4 % | 8.808 | 20 % |
| draft22/web-quiche/4/1048576 | 0.4115 | 0.4120 | 222 | 0 | 8.831 | 3 % | 10.473 | 21 % |
| draft18/quinn/16/1048576 | 0.2415 | 0.2405 | 129 | 0 | 11.375 | 5 % | 12.763 | 6 % |
| draft18/quiche/16/1048576 | 0.2965 | 0.2964 | 159 | 0 | 10.612 | 11 % | 12.137 | 18 % |
| draft18/web-quinn/16/1048576 | 0.2875 | 0.2852 | 153 | 0 | 10.905 | 18 % | 12.410 | 4 % |
| draft18/web-quiche/16/1048576 | 0.2910 | 0.2908 | 156 | 0 | 11.244 | 18 % | 12.143 | 14 % |
| draft22/quinn/16/1048576 | 0.2830 | 0.2852 | 153 | 0 | 11.221 | 22 % | 11.772 | 7 % |
| draft22/quiche/16/1048576 | 0.3035 | 0.3018 | 162 | 0 | 9.916 | 11 % | 11.810 | 1 % |
| draft22/web-quinn/16/1048576 | 0.2535 | 0.2517 | 135 | 0 | 11.166 | 22 % | 12.672 | 4 % |
| draft22/web-quiche/16/1048576 | 0.3005 | 0.3020 | 162 | 0 | 11.012 | 14 % | 11.814 | 20 % |
| draft18/quinn/1/10000 | 0.5270 | 0.5270 | 29643 | 0 | 0.082 | 2 % | 0.169 | 3015 % |
| draft18/quiche/1/10000 | 0.4785 | 0.4785 | 26916 | 0 | 0.079 | 1 % | 4.007 | 97 % |
| draft18/web-quinn/1/10000 | 0.5310 | 0.5310 | 29871 | 0 | 0.082 | 2 % | 0.480 | 1000 % |
| draft18/web-quiche/1/10000 | 0.4355 | 0.4355 | 24498 | 0 | 0.081 | 1 % | 0.209 | 737 % |
| draft22/quinn/1/10000 | 0.5285 | 0.5285 | 29727 | 0 | 0.081 | 1 % | 0.448 | 1098 % |
| draft22/quiche/1/10000 | 0.4320 | 0.4320 | 24300 | 0 | 0.082 | 2 % | 0.464 | 208 % |
| draft22/web-quinn/1/10000 | 0.4585 | 0.4585 | 25791 | 0 | 0.086 | 3 % | 0.425 | 1023 % |
| draft22/web-quiche/1/10000 | 0.4165 | 0.4165 | 23427 | 0 | 0.082 | 2 % | 0.187 | 210 % |
| draft18/quinn/4/10000 | 0.4305 | 0.4305 | 24216 | 0 | 0.084 | 4 % | 0.281 | 532 % |
| draft18/quiche/4/10000 | 0.3515 | 0.3515 | 19773 | 0 | 0.084 | 2 % | 0.130 | 55 % |
| draft18/web-quinn/4/10000 | 0.3965 | 0.3965 | 22302 | 0 | 0.087 | 5 % | 0.398 | 705 % |
| draft18/web-quiche/4/10000 | 0.3380 | 0.3380 | 19014 | 0 | 0.082 | 2 % | 0.139 | 90 % |
| draft22/quinn/4/10000 | 0.4175 | 0.4175 | 23484 | 0 | 0.085 | 2 % | 0.207 | 36457 % |
| draft22/quiche/4/10000 | 0.3715 | 0.3715 | 20898 | 0 | 0.086 | 75759 % | 1.632 | 27780 % |
| draft22/web-quinn/4/10000 | 0.4185 | 0.4185 | 23541 | 0 | 0.084 | 4 % | 0.184 | 12 % |
| draft22/web-quiche/4/10000 | 0.3490 | 0.3490 | 19632 | 0 | 0.083 | 1 % | 0.123 | 68 % |
| draft18/quinn/16/10000 | 0.2545 | 0.2545 | 14316 | 0 | 0.101 | 2 % | 0.120 | 51 % |
| draft18/quiche/16/10000 | 0.2340 | 0.2340 | 13164 | 0 | 0.102 | 2 % | 0.127 | 129 % |
| draft18/web-quinn/16/10000 | 0.2560 | 0.2560 | 14400 | 0 | 0.105 | 2 % | 0.127 | 51 % |
| draft18/web-quiche/16/10000 | 0.2220 | 0.2220 | 12489 | 0 | 0.104 | 3 % | 0.124 | 31 % |
| draft22/quinn/16/10000 | 0.2295 | 0.2295 | 12909 | 0 | 0.105 | 2 % | 0.136 | 61 % |
| draft22/quiche/16/10000 | 0.2520 | 0.2520 | 14175 | 0 | 0.101 | 2 % | 0.125 | 52 % |
| draft22/web-quinn/16/10000 | 0.2885 | 0.2885 | 16227 | 0 | 0.104 | 3 % | 0.170 | 58 % |
| draft22/web-quiche/16/10000 | 0.2210 | 0.2210 | 12429 | 0 | 0.102 | 3 % | 0.128 | 66662 % |

## Stalled subscriber

| Draft, client, server | Fewest of 3,000 groups | ms | Spread | Most bytes in the relay |
| --- | --- | --- | --- | --- |
| moqt-22 Quiche to Quiche | 3000 | 1296 | 0 % | 16777213 |
| moqt-22 Quiche to QuicheWeb | 3000 | 1291 | 0 % | 16777098 |
| moqt-22 Quiche to Quinn | 3000 | 1166 | 0 % | 16777184 |
| moqt-22 QuicheWeb to QuicheWeb | 3000 | 1254 | 0 % | 16777216 |
| moqt-22 QuicheWeb to QuinnWeb | 3000 | 1187 | 0 % | 16777198 |
| moqt-22 Quinn to Quiche | 3000 | 1218 | 0 % | 16777184 |
| moqt-22 Quinn to Quinn | 3000 | 1263 | 0 % | 16777194 |
| moqt-22 Quinn to QuinnWeb | 3000 | 1154 | 0 % | 16777114 |
| moqt-22 QuinnWeb to QuicheWeb | 3000 | 1176 | 0 % | 16777184 |
| moqt-22 QuinnWeb to QuinnWeb | 3000 | 1097 | 0 % | 16777210 |

## Relay

| Workload | Runs | Late p50, ms | p99 | Driver p99, ms | Longest | Relay p99, ms | Namespaces/s | Gbit/s of FETCH |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| video/1/1 | 3 | 1.1 | 2.0 | 0.4 | 1.1 | 0.1 | 0 | 0.000 |
| video/1/10 | 3 | 2.8 | 6.0 | 0.5 | 3.5 | 0.4 | 0 | 0.000 |
| video/1/50 | 3 | 6.1 | 9.9 | 0.0 | 0.8 | 0.3 | 0 | 0.000 |
| video/10/1 | 3 | 0.8 | 1.8 | 0.3 | 1.4 | 0.1 | 0 | 0.000 |
| video/50/1 | 3 | 1.0 | 5.5 | 0.2 | 7.5 | 0.0 | 0 | 0.000 |
| audio/1/1 | 3 | 0.5 | 0.8 | 0.0 | 0.1 | 0.1 | 0 | 0.000 |
| audio/1/100 | 3 | 1.5 | 4.3 | 0.0 | 1.8 | 0.9 | 0 | 0.000 |
| audio/1/300 | 3 | 2.9 | 7.0 | 0.0 | 1.7 | 1.4 | 0 | 0.000 |
| audio/1/1000 | 3 | 6.3 | 16.5 | 0.0 | 0.4 | 0.8 | 0 | 0.000 |
| audio/100/1 | 3 | 0.4 | 0.9 | 0.0 | 0.7 | 0.2 | 0 | 0.000 |
| audio/300/1 | 3 | 0.7 | 1.6 | 0.1 | 1.9 | 0.3 | 0 | 0.000 |
| fetch/1 | 3 | 3.8 | 22.3 | 2.0 | 17.3 | 0.1 | 0 | 0.524 |
| fetch/4 | 3 | 14.8 | 34.0 | 0.1 | 4.5 | 0.0 | 0 | 0.431 |
| fetch/16 | 3 | 17.5 | 36.2 | 0.0 | 1.5 | 0.0 | 0 | 0.323 |
| same/1 | 3 | 3.9 | 13.8 | 2.1 | 17.0 | 0.1 | 0 | 0.531 |
| same/4 | 3 | 5.5 | 28.3 | 3.4 | 20.3 | 0.1 | 0 | 0.524 |
| same/16 | 3 | 16.7 | 38.5 | 4.4 | 20.6 | 0.1 | 0 | 0.505 |
| tiny/1 | 3 | 0.7 | 1.3 | 0.1 | 4.8 | 0.5 | 0 | 0.014 |
| tiny/4 | 3 | 0.9 | 1.7 | 0.0 | 1.9 | 0.9 | 0 | 0.013 |
| tiny/16 | 3 | 1.0 | 2.0 | 0.1 | 1.2 | 0.7 | 0 | 0.013 |
| stuck/1 | 3 | 1.2 | 1.6 | 0.4 | 0.8 | 0.1 | 0 | 0.000 |
| stuck/4 | 3 | 1.2 | 1.7 | 0.4 | 0.6 | 0.1 | 0 | 0.000 |
| stuck/16 | 3 | 1.2 | 1.8 | 0.4 | 0.5 | 0.1 | 0 | 0.000 |
| names/1 | 3 | 0.9 | 3.3 | 0.1 | 0.6 | 0.8 | 23477 | 0.000 |
| names/4 | 3 | 4.5 | 7.7 | 0.0 | 0.7 | 2.2 | 26251 | 0.000 |
| names/16 | 3 | 20.8 | 31.8 | 0.0 | 0.4 | 2.2 | 23616 | 0.000 |
