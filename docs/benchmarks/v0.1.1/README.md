# Baseline before the fixes for 0.2.0

The library is 0.1.1. Only tests and benchmarks are newer. Later versions are compared with these numbers.

| | |
| --- | --- |
| Revision | `0b3fdd9`, no change in the source of any crate since `c2fe62b` |
| Date | 2026-12-31 |
| Toolchain | Rust 1.101.0 (4fe83d837 2026-12-22) |
| Dependencies | [`Cargo.lock.txt`](Cargo.lock.txt) |
| Computer | Apple M5 Pro, 18 cores, macOS 27.3, on mains power |
| Runtime | Tokio with a thread for each core |
| Network | Loopback, server and clients in one process |
| Samples | Five runs of everything, one after another. A run has all workloads once |
| Core | 0.5 s for each sample, no warm-up |
| Throughput, latency | 0.5 s of warm-up, then 1.5 s. For latency, one more second for late objects |

The raw samples are next to this file: [`session.txt`](session.txt), [`throughput.txt`](throughput.txt),
[`latency.txt`](latency.txt), [`stalled.txt`](stalled.txt). They come from these commands. The third one sends at
half of the median throughput of the second one. Use this same `throughput.txt` again for later versions, so
that the rate stays the same.

```bash
cargo bench -p moqp --bench session -- --runs 5
```

```bash
cargo bench -p moqt --all-features --bench throughput -- --runs 5
```

```bash
cargo bench -p moqt --all-features --bench throughput -- --runs 5 --half-of "$PWD/docs/benchmarks/v0.1.1/throughput.txt"
```

```bash
cargo test --release -p moqt --all-features --test relay_test stalled -- --nocapture --test-threads=1
```

[`summary.py`](../summary.py) made the tables below.

## How far to trust these numbers

- **Core, stable:** at most 5 percent from the median.
- **Throughput, not stable on this computer.** It changes for all workloads at once, also for plain `quinn`
  without MOQT. In the fifth run, objects of 10,000 bytes were up to 1.7 times as fast as the median. Under load from
  UDP, the system service `dznd` of macOS takes 60 to 85 percent of a core, which is the likely reason.
- **So compare the share of plain `quinn` in the same run,** and run the old and the new version in turns, not
  days apart. With 1 or 4 clients and 1 MiB, this share is at most 11 percent from its median. With 10,000
  bytes it is up to 29 percent, and with 16 clients up to 84 percent. Those workloads need a quieter computer, for
  example with Linux, before they can decide anything.
- **p50 latency:** at most 5 percent from the median with 10,000 bytes, with one exception. In the first run of
  `draft22/quiche/1/10000` it was 445 ms. That did not come back in 20 more runs, and its cause is not known.
- **p99 latency, not stable** with 1 or 4 clients. With 1 MiB a run has at most 100 objects, so p99 is nearly the
  slowest one.
- **No object was dropped,** and the fast subscriber next to the stalled one got all 3,000 groups every time.

## Core

| Draft/tracks/objects per stream/bytes | ns per object | Spread |
| --- | --- | --- |
| draft18/1/1/100 | 1862 | 1 % |
| draft18/1/1/1200 | 1867 | 2 % |
| draft18/1/1/16000 | 1866 | 0 % |
| draft18/1/1000/100 | 605 | 2 % |
| draft18/1/1000/1200 | 604 | 2 % |
| draft18/1/1000/16000 | 605 | 1 % |
| draft18/100/1/100 | 2434 | 2 % |
| draft18/100/1/1200 | 2403 | 2 % |
| draft18/100/1/16000 | 2388 | 2 % |
| draft18/100/1000/100 | 723 | 4 % |
| draft18/100/1000/1200 | 722 | 4 % |
| draft18/100/1000/16000 | 724 | 2 % |
| draft22/1/1/100 | 1867 | 0 % |
| draft22/1/1/1200 | 1867 | 2 % |
| draft22/1/1/16000 | 1865 | 1 % |
| draft22/1/1000/100 | 603 | 1 % |
| draft22/1/1000/1200 | 604 | 1 % |
| draft22/1/1000/16000 | 603 | 1 % |
| draft22/100/1/100 | 2426 | 1 % |
| draft22/100/1/1200 | 2415 | 5 % |
| draft22/100/1/16000 | 2402 | 2 % |
| draft22/100/1000/100 | 723 | 1 % |
| draft22/100/1000/1200 | 721 | 0 % |
| draft22/100/1000/16000 | 722 | 3 % |

## Throughput

| Draft/transport/clients/bytes | Gbit/s | Spread | Of plain quinn | Spread |
| --- | --- | --- | --- | --- |
| without-moqt/1/1048576 | 1.091 | 13 % | 1.00 | 0 % |
| draft18/quinn/1/1048576 | 1.106 | 12 % | 1.01 | 7 % |
| draft18/quiche/1/1048576 | 1.000 | 17 % | 0.92 | 5 % |
| draft18/web-quinn/1/1048576 | 1.110 | 10 % | 1.03 | 3 % |
| draft18/web-quiche/1/1048576 | 0.991 | 19 % | 0.94 | 11 % |
| draft22/quinn/1/1048576 | 1.122 | 11 % | 1.04 | 2 % |
| draft22/quiche/1/1048576 | 1.009 | 13 % | 0.93 | 2 % |
| draft22/web-quinn/1/1048576 | 1.087 | 10 % | 1.03 | 4 % |
| draft22/web-quiche/1/1048576 | 1.001 | 11 % | 0.93 | 3 % |
| without-moqt/4/1048576 | 0.907 | 11 % | 1.00 | 0 % |
| draft18/quinn/4/1048576 | 0.909 | 14 % | 1.00 | 4 % |
| draft18/quiche/4/1048576 | 0.803 | 13 % | 0.87 | 3 % |
| draft18/web-quinn/4/1048576 | 0.881 | 9 % | 0.98 | 4 % |
| draft18/web-quiche/4/1048576 | 0.767 | 11 % | 0.88 | 4 % |
| draft22/quinn/4/1048576 | 0.927 | 14 % | 1.02 | 4 % |
| draft22/quiche/4/1048576 | 0.804 | 16 % | 0.87 | 7 % |
| draft22/web-quinn/4/1048576 | 0.932 | 15 % | 1.00 | 3 % |
| draft22/web-quiche/4/1048576 | 0.823 | 15 % | 0.88 | 4 % |
| without-moqt/16/1048576 | 0.632 | 3 % | 1.00 | 0 % |
| draft18/quinn/16/1048576 | 0.483 | 24 % | 0.77 | 23 % |
| draft18/quiche/16/1048576 | 0.593 | 13 % | 0.91 | 11 % |
| draft18/web-quinn/16/1048576 | 0.575 | 33 % | 0.92 | 33 % |
| draft18/web-quiche/16/1048576 | 0.582 | 69 % | 0.89 | 76 % |
| draft22/quinn/16/1048576 | 0.566 | 13 % | 0.91 | 12 % |
| draft22/quiche/16/1048576 | 0.607 | 69 % | 0.94 | 73 % |
| draft22/web-quinn/16/1048576 | 0.507 | 23 % | 0.79 | 26 % |
| draft22/web-quiche/16/1048576 | 0.601 | 70 % | 0.92 | 77 % |
| without-moqt/1/10000 | 1.129 | 50 % | 1.00 | 0 % |
| draft18/quinn/1/10000 | 1.054 | 45 % | 0.93 | 8 % |
| draft18/quiche/1/10000 | 0.957 | 52 % | 0.85 | 7 % |
| draft18/web-quinn/1/10000 | 1.062 | 43 % | 0.94 | 8 % |
| draft18/web-quiche/1/10000 | 0.871 | 66 % | 0.84 | 16 % |
| draft22/quinn/1/10000 | 1.057 | 44 % | 0.90 | 8 % |
| draft22/quiche/1/10000 | 0.864 | 70 % | 0.84 | 16 % |
| draft22/web-quinn/1/10000 | 0.917 | 65 % | 0.91 | 29 % |
| draft22/web-quiche/1/10000 | 0.833 | 73 % | 0.85 | 24 % |
| without-moqt/4/10000 | 0.911 | 59 % | 1.00 | 0 % |
| draft18/quinn/4/10000 | 0.861 | 61 % | 0.95 | 5 % |
| draft18/quiche/4/10000 | 0.703 | 43 % | 0.79 | 12 % |
| draft18/web-quinn/4/10000 | 0.793 | 58 % | 0.93 | 12 % |
| draft18/web-quiche/4/10000 | 0.676 | 26 % | 0.79 | 25 % |
| draft22/quinn/4/10000 | 0.835 | 23 % | 0.95 | 25 % |
| draft22/quiche/4/10000 | 0.743 | 14 % | 0.82 | 29 % |
| draft22/web-quinn/4/10000 | 0.837 | 19 % | 0.95 | 27 % |
| draft22/web-quiche/4/10000 | 0.698 | 19 % | 0.79 | 28 % |
| without-moqt/16/10000 | 0.641 | 5 % | 1.00 | 0 % |
| draft18/quinn/16/10000 | 0.509 | 56 % | 0.79 | 49 % |
| draft18/quiche/16/10000 | 0.468 | 17 % | 0.71 | 21 % |
| draft18/web-quinn/16/10000 | 0.512 | 20 % | 0.80 | 21 % |
| draft18/web-quiche/16/10000 | 0.444 | 23 % | 0.66 | 29 % |
| draft22/quinn/16/10000 | 0.459 | 76 % | 0.69 | 84 % |
| draft22/quiche/16/10000 | 0.504 | 23 % | 0.78 | 23 % |
| draft22/web-quinn/16/10000 | 0.577 | 26 % | 0.86 | 33 % |
| draft22/web-quiche/16/10000 | 0.442 | 21 % | 0.70 | 19 % |

## Latency at half of that

| Draft/transport/clients/bytes | Offered Gbit/s | Achieved | Delivered | Dropped | p50 ms | Spread | p99 ms | Spread |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| draft18/quinn/1/1048576 | 0.5530 | 0.5536 | 495 | 0 | 6.649 | 10 % | 12.033 | 64 % |
| draft18/quiche/1/1048576 | 0.5000 | 0.5019 | 450 | 0 | 7.019 | 7 % | 11.651 | 129 % |
| draft18/web-quinn/1/1048576 | 0.5550 | 0.5530 | 495 | 0 | 6.395 | 6 % | 11.511 | 144 % |
| draft18/web-quiche/1/1048576 | 0.4955 | 0.4962 | 445 | 0 | 7.154 | 5 % | 21.790 | 51 % |
| draft22/quinn/1/1048576 | 0.5610 | 0.5592 | 500 | 0 | 6.125 | 9 % | 14.338 | 47 % |
| draft22/quiche/1/1048576 | 0.5045 | 0.5024 | 450 | 0 | 6.632 | 10 % | 10.373 | 178 % |
| draft22/web-quinn/1/1048576 | 0.5435 | 0.5425 | 485 | 0 | 6.667 | 11 % | 9.309 | 129 % |
| draft22/web-quiche/1/1048576 | 0.5005 | 0.5026 | 450 | 0 | 7.030 | 6 % | 14.323 | 104 % |
| draft18/quinn/4/1048576 | 0.4545 | 0.4527 | 405 | 0 | 7.538 | 8 % | 9.608 | 108 % |
| draft18/quiche/4/1048576 | 0.4015 | 0.4027 | 360 | 0 | 8.810 | 8 % | 13.118 | 58 % |
| draft18/web-quinn/4/1048576 | 0.4405 | 0.4395 | 395 | 0 | 7.799 | 10 % | 9.277 | 173 % |
| draft18/web-quiche/4/1048576 | 0.3835 | 0.3859 | 345 | 0 | 9.197 | 7 % | 12.369 | 67 % |
| draft22/quinn/4/1048576 | 0.4635 | 0.4642 | 415 | 0 | 7.632 | 7 % | 9.919 | 177 % |
| draft22/quiche/4/1048576 | 0.4020 | 0.4027 | 360 | 0 | 8.864 | 4 % | 11.316 | 90 % |
| draft22/web-quinn/4/1048576 | 0.4660 | 0.4681 | 420 | 0 | 7.332 | 4 % | 9.849 | 185 % |
| draft22/web-quiche/4/1048576 | 0.4115 | 0.4122 | 370 | 0 | 8.940 | 5 % | 14.565 | 36 % |
| draft18/quinn/16/1048576 | 0.2415 | 0.2405 | 215 | 0 | 11.854 | 21 % | 13.052 | 9 % |
| draft18/quiche/16/1048576 | 0.2965 | 0.2964 | 265 | 0 | 11.341 | 15 % | 12.144 | 8 % |
| draft18/web-quinn/16/1048576 | 0.2875 | 0.2852 | 255 | 0 | 10.840 | 18 % | 11.853 | 4 % |
| draft18/web-quiche/16/1048576 | 0.2910 | 0.2908 | 260 | 0 | 11.379 | 16 % | 12.205 | 10 % |
| draft22/quinn/16/1048576 | 0.2830 | 0.2852 | 255 | 0 | 10.897 | 19 % | 11.938 | 13 % |
| draft22/quiche/16/1048576 | 0.3035 | 0.3019 | 270 | 0 | 11.086 | 14 % | 12.363 | 11 % |
| draft22/web-quinn/16/1048576 | 0.2535 | 0.2517 | 225 | 0 | 11.425 | 12 % | 12.733 | 4 % |
| draft22/web-quiche/16/1048576 | 0.3005 | 0.3020 | 270 | 0 | 11.383 | 17 % | 12.165 | 12 % |
| draft18/quinn/1/10000 | 0.5270 | 0.5270 | 49405 | 0 | 0.080 | 1 % | 1.343 | 768 % |
| draft18/quiche/1/10000 | 0.4785 | 0.4785 | 44860 | 0 | 0.078 | 1 % | 0.189 | 6688 % |
| draft18/web-quinn/1/10000 | 0.5310 | 0.5310 | 49785 | 0 | 0.081 | 2 % | 2.002 | 708 % |
| draft18/web-quiche/1/10000 | 0.4355 | 0.4355 | 40830 | 0 | 0.081 | 2 % | 0.207 | 2974 % |
| draft22/quinn/1/10000 | 0.5285 | 0.5285 | 49545 | 0 | 0.079 | 1 % | 1.799 | 606 % |
| draft22/quiche/1/10000 | 0.4320 | 0.4320 | 40500 | 0 | 0.080 | 556339 % | 5.340 | 13698 % |
| draft22/web-quinn/1/10000 | 0.4585 | 0.4585 | 42985 | 0 | 0.083 | 5 % | 0.166 | 3170 % |
| draft22/web-quiche/1/10000 | 0.4165 | 0.4165 | 39045 | 0 | 0.082 | 5 % | 0.242 | 1908 % |
| draft18/quinn/4/10000 | 0.4305 | 0.4305 | 40360 | 0 | 0.083 | 2 % | 0.189 | 1541 % |
| draft18/quiche/4/10000 | 0.3515 | 0.3515 | 32955 | 0 | 0.082 | 0 % | 0.104 | 49 % |
| draft18/web-quinn/4/10000 | 0.3965 | 0.3965 | 37170 | 0 | 0.083 | 2 % | 0.182 | 1164 % |
| draft18/web-quiche/4/10000 | 0.3380 | 0.3380 | 31690 | 0 | 0.083 | 1 % | 0.114 | 2768 % |
| draft22/quinn/4/10000 | 0.4175 | 0.4175 | 39140 | 0 | 0.083 | 2 % | 0.111 | 2847 % |
| draft22/quiche/4/10000 | 0.3715 | 0.3715 | 34830 | 0 | 0.082 | 1 % | 0.111 | 441 % |
| draft22/web-quinn/4/10000 | 0.4185 | 0.4185 | 39235 | 0 | 0.084 | 2 % | 0.180 | 1657 % |
| draft22/web-quiche/4/10000 | 0.3490 | 0.3490 | 32720 | 0 | 0.083 | 1 % | 0.106 | 4403 % |
| draft18/quinn/16/10000 | 0.2545 | 0.2545 | 23860 | 0 | 0.104 | 3 % | 0.125 | 16 % |
| draft18/quiche/16/10000 | 0.2340 | 0.2340 | 21940 | 0 | 0.103 | 3 % | 0.126 | 14 % |
| draft18/web-quinn/16/10000 | 0.2560 | 0.2560 | 24000 | 0 | 0.105 | 2 % | 0.124 | 6 % |
| draft18/web-quiche/16/10000 | 0.2220 | 0.2220 | 20815 | 0 | 0.104 | 2 % | 0.126 | 2 % |
| draft22/quinn/16/10000 | 0.2295 | 0.2295 | 21515 | 0 | 0.105 | 2 % | 0.123 | 17 % |
| draft22/quiche/16/10000 | 0.2520 | 0.2520 | 23625 | 0 | 0.103 | 1 % | 0.126 | 9 % |
| draft22/web-quinn/16/10000 | 0.2885 | 0.2885 | 27045 | 0 | 0.106 | 2 % | 0.125 | 4 % |
| draft22/web-quiche/16/10000 | 0.2210 | 0.2210 | 20715 | 0 | 0.104 | 1 % | 0.125 | 2 % |

## Stalled subscriber

| Draft, client, server | Fewest of 3,000 groups | ms | Spread | Most bytes in the relay |
| --- | --- | --- | --- | --- |
| moqt-18 Quiche to Quiche | 3000 | 1200 | 12 % | 16777216 |
| moqt-18 Quiche to QuicheWeb | 3000 | 1205 | 3 % | 16777216 |
| moqt-18 Quiche to Quinn | 3000 | 1050 | 12 % | 16777187 |
| moqt-18 QuicheWeb to QuicheWeb | 3000 | 1210 | 7 % | 16777216 |
| moqt-18 QuicheWeb to QuinnWeb | 3000 | 1069 | 4 % | 16777204 |
| moqt-18 Quinn to Quiche | 3000 | 1117 | 15 % | 16777211 |
| moqt-18 Quinn to Quinn | 3000 | 987 | 16 % | 16777207 |
| moqt-18 Quinn to QuinnWeb | 3000 | 982 | 5 % | 16777209 |
| moqt-18 QuinnWeb to QuicheWeb | 3000 | 1115 | 2 % | 16777212 |
| moqt-18 QuinnWeb to QuinnWeb | 3000 | 979 | 5 % | 16777191 |
| moqt-22 Quiche to Quiche | 3000 | 1188 | 11 % | 16777166 |
| moqt-22 Quiche to QuicheWeb | 3000 | 1188 | 4 % | 16777210 |
| moqt-22 Quiche to Quinn | 3000 | 1062 | 16 % | 16777213 |
| moqt-22 QuicheWeb to QuicheWeb | 3000 | 1211 | 7 % | 16777216 |
| moqt-22 QuicheWeb to QuinnWeb | 3000 | 1069 | 1 % | 16777209 |
| moqt-22 Quinn to Quiche | 3000 | 1120 | 14 % | 16777204 |
| moqt-22 Quinn to Quinn | 3000 | 984 | 9 % | 16777207 |
| moqt-22 Quinn to QuinnWeb | 3000 | 998 | 7 % | 16777175 |
| moqt-22 QuinnWeb to QuicheWeb | 3000 | 1117 | 1 % | 16777200 |
| moqt-22 QuinnWeb to QuinnWeb | 3000 | 997 | 26 % | 16777150 |
