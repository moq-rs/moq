# 0.2.0 against 0.1.1

Both versions ran on the same day, in turns. The same benchmarks were built with the source of each version.

| | |
| --- | --- |
| Revision | `d02b4f4`. Since then, only the error code for requests to a dropped relay session has changed |
| 0.1.1 | The source of the crates at `c2fe62b`, with the benchmarks of `0db8d38` |
| Date | 2027-01-01 |
| Toolchain | Rust 1.101.0 (4fe83d837 2026-12-22) |
| Dependencies | [`Cargo.lock.txt`](Cargo.lock.txt) |
| Computer | Apple M5 Pro, 18 cores, macOS 27.3, on mains power |
| Runtime, network | Tokio with a thread for each core. Loopback, server and clients in one process |
| Samples | Three of the core and of the throughput, in turns. One of the latency and of the stalled subscriber |

The commands are those of [the baseline](../v0.1.1/README.md), which also says how far to trust the numbers. Latency
was measured at the rates of the baseline, for both versions. The raw samples of 0.2.0 are next to this file, and those of
0.1.1 from the same day are in [`v0.1.1`](v0.1.1).

## What has changed

- **The core takes longer for each object,** by 22 to 60 percent. That is 0.15 to 0.9 µs. There are two
  reasons. Each request has queues of its own, so a host can read one without the others. And what the core
  hands out is a copy, so a small object no longer keeps a large buffer alive. That is why objects of 16,000
  bytes cost the most.
- **On a real connection, this cannot be seen.** With 1 and 4 clients, the share of plain `quinn` is the same as before, within
  what it changes from run to run. With 16 clients, the computer is too busy for a comparison.
- **The median of the latency** is the same with 10,000 bytes, within 4 percent. With 1 MiB it is from 5 percent less to 13
  percent more. That is one sample of at most 100 objects, where the baseline alone had differences of up to 21 percent, so it
  decides nothing.
- **No object was dropped.** The fast subscriber next to a stalled one got all 3,000 groups every time.

### Core

| Draft/tracks/objects per stream/bytes | 0.1.1, ns | 0.2.0, ns | Change |
| --- | --- | --- | --- |
| draft18/1/1/100 | 1890 | 2302 | +22 % |
| draft18/1/1/1200 | 1866 | 2286 | +23 % |
| draft18/1/1/16000 | 1874 | 2493 | +33 % |
| draft18/1/1000/100 | 611 | 761 | +25 % |
| draft18/1/1000/1200 | 611 | 774 | +27 % |
| draft18/1/1000/16000 | 610 | 911 | +49 % |
| draft18/100/1/100 | 2512 | 3118 | +24 % |
| draft18/100/1/1200 | 2464 | 3067 | +24 % |
| draft18/100/1/16000 | 2459 | 3289 | +34 % |
| draft18/100/1000/100 | 736 | 919 | +25 % |
| draft18/100/1000/1200 | 738 | 933 | +26 % |
| draft18/100/1000/16000 | 738 | 1080 | +46 % |
| draft22/1/1/100 | 1900 | 2334 | +23 % |
| draft22/1/1/1200 | 1903 | 2353 | +24 % |
| draft22/1/1/16000 | 1898 | 2615 | +38 % |
| draft22/1/1000/100 | 613 | 781 | +27 % |
| draft22/1/1000/1200 | 613 | 795 | +30 % |
| draft22/1/1000/16000 | 612 | 982 | +60 % |
| draft22/100/1/100 | 2484 | 3110 | +25 % |
| draft22/100/1/1200 | 2475 | 3094 | +25 % |
| draft22/100/1/16000 | 2470 | 3340 | +35 % |
| draft22/100/1000/100 | 735 | 917 | +25 % |
| draft22/100/1000/1200 | 738 | 935 | +27 % |
| draft22/100/1000/16000 | 734 | 1094 | +49 % |

### Throughput, as the share of plain `quinn` in the same run

Without the workloads for 16 clients.

| Draft/transport/clients/bytes | 0.1.1 | 0.2.0 |
| --- | --- | --- |
| draft18/quinn/1/1048576 | 0.99 | 1.03 |
| draft18/quiche/1/1048576 | 0.90 | 0.90 |
| draft18/web-quinn/1/1048576 | 1.01 | 1.02 |
| draft18/web-quiche/1/1048576 | 0.90 | 0.90 |
| draft22/quinn/1/1048576 | 1.04 | 1.04 |
| draft22/quiche/1/1048576 | 0.89 | 0.92 |
| draft22/web-quinn/1/1048576 | 1.06 | 1.02 |
| draft22/web-quiche/1/1048576 | 0.92 | 0.92 |
| draft18/quinn/4/1048576 | 0.99 | 1.00 |
| draft18/quiche/4/1048576 | 0.89 | 0.88 |
| draft18/web-quinn/4/1048576 | 0.92 | 0.99 |
| draft18/web-quiche/4/1048576 | 0.86 | 0.90 |
| draft22/quinn/4/1048576 | 0.99 | 0.96 |
| draft22/quiche/4/1048576 | 0.84 | 0.88 |
| draft22/web-quinn/4/1048576 | 0.91 | 0.95 |
| draft22/web-quiche/4/1048576 | 0.79 | 0.88 |
| draft18/quinn/1/10000 | 0.95 | 0.96 |
| draft18/quiche/1/10000 | 0.82 | 0.81 |
| draft18/web-quinn/1/10000 | 0.95 | 0.94 |
| draft18/web-quiche/1/10000 | 0.83 | 0.82 |
| draft22/quinn/1/10000 | 0.93 | 0.97 |
| draft22/quiche/1/10000 | 0.82 | 0.83 |
| draft22/web-quinn/1/10000 | 0.95 | 0.96 |
| draft22/web-quiche/1/10000 | 0.82 | 0.83 |
| draft18/quinn/4/10000 | 0.95 | 0.92 |
| draft18/quiche/4/10000 | 0.83 | 0.82 |
| draft18/web-quinn/4/10000 | 0.95 | 0.93 |
| draft18/web-quiche/4/10000 | 0.84 | 0.83 |
| draft22/quinn/4/10000 | 0.94 | 0.93 |
| draft22/quiche/4/10000 | 0.83 | 0.85 |
| draft22/web-quinn/4/10000 | 0.93 | 0.90 |
| draft22/web-quiche/4/10000 | 0.83 | 0.83 |

### Median of the latency

| Draft/transport/clients/bytes | 0.1.1, ms | 0.2.0, ms |
| --- | --- | --- |
| draft18/quinn/1/1048576 | 5.826 | 6.091 |
| draft18/quiche/1/1048576 | 6.441 | 6.628 |
| draft18/web-quinn/1/1048576 | 5.934 | 6.044 |
| draft18/web-quiche/1/1048576 | 6.924 | 6.706 |
| draft22/quinn/1/1048576 | 5.963 | 6.658 |
| draft22/quiche/1/1048576 | 6.745 | 7.255 |
| draft22/web-quinn/1/1048576 | 6.492 | 6.519 |
| draft22/web-quiche/1/1048576 | 6.373 | 7.178 |
| draft18/quinn/4/1048576 | 7.609 | 7.926 |
| draft18/quiche/4/1048576 | 8.810 | 9.296 |
| draft18/web-quinn/4/1048576 | 8.084 | 8.020 |
| draft18/web-quiche/4/1048576 | 9.293 | 9.126 |
| draft22/quinn/4/1048576 | 7.412 | 7.445 |
| draft22/quiche/4/1048576 | 8.868 | 9.007 |
| draft22/web-quinn/4/1048576 | 7.283 | 7.597 |
| draft22/web-quiche/4/1048576 | 8.610 | 8.364 |
| draft18/quinn/16/1048576 | 11.570 | 11.313 |
| draft18/quiche/16/1048576 | 11.010 | 10.748 |
| draft18/web-quinn/16/1048576 | 11.061 | 10.742 |
| draft18/web-quiche/16/1048576 | 11.037 | 10.751 |
| draft22/quinn/16/1048576 | 11.075 | 10.535 |
| draft22/quiche/16/1048576 | 11.048 | 10.967 |
| draft22/web-quinn/16/1048576 | 10.897 | 11.115 |
| draft22/web-quiche/16/1048576 | 11.143 | 10.659 |
| draft18/quinn/1/10000 | 0.080 | 0.082 |
| draft18/quiche/1/10000 | 0.079 | 0.079 |
| draft18/web-quinn/1/10000 | 0.081 | 0.082 |
| draft18/web-quiche/1/10000 | 0.081 | 0.082 |
| draft22/quinn/1/10000 | 0.081 | 0.081 |
| draft22/quiche/1/10000 | 0.081 | 0.081 |
| draft22/web-quinn/1/10000 | 0.083 | 0.085 |
| draft22/web-quiche/1/10000 | 0.082 | 0.084 |
| draft18/quinn/4/10000 | 0.084 | 0.085 |
| draft18/quiche/4/10000 | 0.082 | 0.085 |
| draft18/web-quinn/4/10000 | 0.085 | 0.086 |
| draft18/web-quiche/4/10000 | 0.083 | 0.085 |
| draft22/quinn/4/10000 | 0.085 | 0.086 |
| draft22/quiche/4/10000 | 0.083 | 0.084 |
| draft22/web-quinn/4/10000 | 0.085 | 0.087 |
| draft22/web-quiche/4/10000 | 0.084 | 0.085 |
| draft18/quinn/16/10000 | 0.104 | 0.105 |
| draft18/quiche/16/10000 | 0.105 | 0.105 |
| draft18/web-quinn/16/10000 | 0.109 | 0.109 |
| draft18/web-quiche/16/10000 | 0.107 | 0.107 |
| draft22/quinn/16/10000 | 0.108 | 0.108 |
| draft22/quiche/16/10000 | 0.106 | 0.105 |
| draft22/web-quinn/16/10000 | 0.107 | 0.108 |
| draft22/web-quiche/16/10000 | 0.107 | 0.106 |

# All numbers of 0.2.0

## Core

| Draft/tracks/objects per stream/bytes | ns per object | Spread |
| --- | --- | --- |
| draft18/1/1/100 | 2302 | 1 % |
| draft18/1/1/1200 | 2286 | 0 % |
| draft18/1/1/16000 | 2493 | 2 % |
| draft18/1/1000/100 | 761 | 0 % |
| draft18/1/1000/1200 | 774 | 1 % |
| draft18/1/1000/16000 | 911 | 0 % |
| draft18/100/1/100 | 3118 | 0 % |
| draft18/100/1/1200 | 3067 | 2 % |
| draft18/100/1/16000 | 3289 | 1 % |
| draft18/100/1000/100 | 919 | 0 % |
| draft18/100/1000/1200 | 933 | 0 % |
| draft18/100/1000/16000 | 1080 | 1 % |
| draft22/1/1/100 | 2334 | 0 % |
| draft22/1/1/1200 | 2353 | 0 % |
| draft22/1/1/16000 | 2615 | 2 % |
| draft22/1/1000/100 | 781 | 1 % |
| draft22/1/1000/1200 | 795 | 1 % |
| draft22/1/1000/16000 | 982 | 2 % |
| draft22/100/1/100 | 3110 | 3 % |
| draft22/100/1/1200 | 3094 | 2 % |
| draft22/100/1/16000 | 3340 | 1 % |
| draft22/100/1000/100 | 917 | 0 % |
| draft22/100/1000/1200 | 935 | 0 % |
| draft22/100/1000/16000 | 1094 | 3 % |

## Throughput

| Draft/transport/clients/bytes | Gbit/s | Spread | Of plain quinn | Spread |
| --- | --- | --- | --- | --- |
| without-moqt/1/1048576 | 1.129 | 11 % | 1.00 | 0 % |
| draft18/quinn/1/1048576 | 1.220 | 4 % | 1.03 | 6 % |
| draft18/quiche/1/1048576 | 1.067 | 5 % | 0.90 | 6 % |
| draft18/web-quinn/1/1048576 | 1.196 | 4 % | 1.02 | 6 % |
| draft18/web-quiche/1/1048576 | 1.075 | 6 % | 0.90 | 6 % |
| draft22/quinn/1/1048576 | 1.213 | 3 % | 1.04 | 6 % |
| draft22/quiche/1/1048576 | 1.071 | 4 % | 0.92 | 6 % |
| draft22/web-quinn/1/1048576 | 1.214 | 6 % | 1.02 | 7 % |
| draft22/web-quiche/1/1048576 | 1.035 | 3 % | 0.92 | 12 % |
| without-moqt/4/1048576 | 0.990 | 2 % | 1.00 | 0 % |
| draft18/quinn/4/1048576 | 0.989 | 2 % | 1.00 | 0 % |
| draft18/quiche/4/1048576 | 0.866 | 3 % | 0.88 | 2 % |
| draft18/web-quinn/4/1048576 | 0.990 | 5 % | 0.99 | 2 % |
| draft18/web-quiche/4/1048576 | 0.900 | 6 % | 0.90 | 4 % |
| draft22/quinn/4/1048576 | 0.964 | 5 % | 0.96 | 6 % |
| draft22/quiche/4/1048576 | 0.871 | 1 % | 0.88 | 1 % |
| draft22/web-quinn/4/1048576 | 0.945 | 1 % | 0.95 | 3 % |
| draft22/web-quiche/4/1048576 | 0.882 | 4 % | 0.88 | 2 % |
| without-moqt/16/1048576 | 0.624 | 8 % | 1.00 | 0 % |
| draft18/quinn/16/1048576 | 0.494 | 10 % | 0.73 | 15 % |
| draft18/quiche/16/1048576 | 0.627 | 6 % | 1.00 | 13 % |
| draft18/web-quinn/16/1048576 | 0.599 | 20 % | 0.97 | 27 % |
| draft18/web-quiche/16/1048576 | 0.643 | 4 % | 1.04 | 10 % |
| draft22/quinn/16/1048576 | 0.567 | 38 % | 0.88 | 37 % |
| draft22/quiche/16/1048576 | 0.628 | 6 % | 0.98 | 9 % |
| draft22/web-quinn/16/1048576 | 0.548 | 39 % | 0.89 | 44 % |
| draft22/web-quiche/16/1048576 | 0.646 | 4 % | 1.00 | 4 % |
| without-moqt/1/10000 | 1.195 | 5 % | 1.00 | 0 % |
| draft18/quinn/1/10000 | 1.154 | 9 % | 0.96 | 4 % |
| draft18/quiche/1/10000 | 0.970 | 7 % | 0.81 | 4 % |
| draft18/web-quinn/1/10000 | 1.122 | 15 % | 0.94 | 10 % |
| draft18/web-quiche/1/10000 | 0.978 | 7 % | 0.82 | 2 % |
| draft22/quinn/1/10000 | 1.163 | 9 % | 0.97 | 4 % |
| draft22/quiche/1/10000 | 0.981 | 4 % | 0.83 | 1 % |
| draft22/web-quinn/1/10000 | 1.086 | 14 % | 0.96 | 19 % |
| draft22/web-quiche/1/10000 | 0.949 | 5 % | 0.83 | 6 % |
| without-moqt/4/10000 | 0.954 | 5 % | 1.00 | 0 % |
| draft18/quinn/4/10000 | 0.895 | 3 % | 0.92 | 2 % |
| draft18/quiche/4/10000 | 0.819 | 5 % | 0.82 | 4 % |
| draft18/web-quinn/4/10000 | 0.903 | 2 % | 0.93 | 2 % |
| draft18/web-quiche/4/10000 | 0.807 | 1 % | 0.83 | 3 % |
| draft22/quinn/4/10000 | 0.905 | 2 % | 0.93 | 2 % |
| draft22/quiche/4/10000 | 0.843 | 8 % | 0.85 | 5 % |
| draft22/web-quinn/4/10000 | 0.887 | 3 % | 0.90 | 3 % |
| draft22/web-quiche/4/10000 | 0.792 | 6 % | 0.83 | 10 % |
| without-moqt/16/10000 | 0.630 | 24 % | 1.00 | 0 % |
| draft18/quinn/16/10000 | 0.409 | 15 % | 0.65 | 51 % |
| draft18/quiche/16/10000 | 0.486 | 26 % | 0.94 | 18 % |
| draft18/web-quinn/16/10000 | 0.548 | 33 % | 1.03 | 16 % |
| draft18/web-quiche/16/10000 | 0.529 | 11 % | 0.90 | 22 % |
| draft22/quinn/16/10000 | 0.582 | 19 % | 0.94 | 5 % |
| draft22/quiche/16/10000 | 0.499 | 7 % | 0.79 | 41 % |
| draft22/web-quinn/16/10000 | 0.530 | 3 % | 0.84 | 34 % |
| draft22/web-quiche/16/10000 | 0.492 | 2 % | 0.76 | 37 % |

## Latency at half of that

| Draft/transport/clients/bytes | Offered Gbit/s | Achieved | Delivered | Dropped | p50 ms | Spread | p99 ms | Spread |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| draft18/quinn/1/1048576 | 0.5530 | 0.5536 | 99 | 0 | 6.091 | 0 % | 15.525 | 0 % |
| draft18/quiche/1/1048576 | 0.5000 | 0.5011 | 90 | 0 | 6.628 | 0 % | 13.012 | 0 % |
| draft18/web-quinn/1/1048576 | 0.5550 | 0.5534 | 99 | 0 | 6.044 | 0 % | 19.656 | 0 % |
| draft18/web-quiche/1/1048576 | 0.4955 | 0.4960 | 89 | 0 | 6.706 | 0 % | 14.196 | 0 % |
| draft22/quinn/1/1048576 | 0.5610 | 0.5592 | 100 | 0 | 6.658 | 0 % | 11.676 | 0 % |
| draft22/quiche/1/1048576 | 0.5045 | 0.5024 | 90 | 0 | 7.255 | 0 % | 11.502 | 0 % |
| draft22/web-quinn/1/1048576 | 0.5435 | 0.5425 | 97 | 0 | 6.519 | 0 % | 20.745 | 0 % |
| draft22/web-quiche/1/1048576 | 0.5005 | 0.5029 | 90 | 0 | 7.178 | 0 % | 10.942 | 0 % |
| draft18/quinn/4/1048576 | 0.4545 | 0.4525 | 81 | 0 | 7.926 | 0 % | 8.584 | 0 % |
| draft18/quiche/4/1048576 | 0.4015 | 0.4027 | 72 | 0 | 9.296 | 0 % | 10.893 | 0 % |
| draft18/web-quinn/4/1048576 | 0.4405 | 0.4395 | 79 | 0 | 8.020 | 0 % | 10.718 | 0 % |
| draft18/web-quiche/4/1048576 | 0.3835 | 0.3857 | 69 | 0 | 9.126 | 0 % | 10.276 | 0 % |
| draft22/quinn/4/1048576 | 0.4635 | 0.4642 | 83 | 0 | 7.445 | 0 % | 9.030 | 0 % |
| draft22/quiche/4/1048576 | 0.4020 | 0.4027 | 72 | 0 | 9.007 | 0 % | 16.486 | 0 % |
| draft22/web-quinn/4/1048576 | 0.4660 | 0.4678 | 84 | 0 | 7.597 | 0 % | 10.771 | 0 % |
| draft22/web-quiche/4/1048576 | 0.4115 | 0.4114 | 74 | 0 | 8.364 | 0 % | 12.154 | 0 % |
| draft18/quinn/16/1048576 | 0.2415 | 0.2405 | 43 | 0 | 11.313 | 0 % | 12.344 | 0 % |
| draft18/quiche/16/1048576 | 0.2965 | 0.2964 | 53 | 0 | 10.748 | 0 % | 11.837 | 0 % |
| draft18/web-quinn/16/1048576 | 0.2875 | 0.2852 | 51 | 0 | 10.742 | 0 % | 11.791 | 0 % |
| draft18/web-quiche/16/1048576 | 0.2910 | 0.2908 | 52 | 0 | 10.751 | 0 % | 11.843 | 0 % |
| draft22/quinn/16/1048576 | 0.2830 | 0.2852 | 51 | 0 | 10.535 | 0 % | 11.668 | 0 % |
| draft22/quiche/16/1048576 | 0.3035 | 0.3018 | 54 | 0 | 10.967 | 0 % | 11.748 | 0 % |
| draft22/web-quinn/16/1048576 | 0.2535 | 0.2517 | 45 | 0 | 11.115 | 0 % | 12.487 | 0 % |
| draft22/web-quiche/16/1048576 | 0.3005 | 0.3020 | 54 | 0 | 10.659 | 0 % | 12.554 | 0 % |
| draft18/quinn/1/10000 | 0.5270 | 0.5270 | 9881 | 0 | 0.082 | 0 % | 5.172 | 0 % |
| draft18/quiche/1/10000 | 0.4785 | 0.4785 | 8972 | 0 | 0.079 | 0 % | 3.176 | 0 % |
| draft18/web-quinn/1/10000 | 0.5310 | 0.5310 | 9957 | 0 | 0.082 | 0 % | 2.903 | 0 % |
| draft18/web-quiche/1/10000 | 0.4355 | 0.4355 | 8166 | 0 | 0.082 | 0 % | 0.107 | 0 % |
| draft22/quinn/1/10000 | 0.5285 | 0.5285 | 9909 | 0 | 0.081 | 0 % | 4.519 | 0 % |
| draft22/quiche/1/10000 | 0.4320 | 0.4320 | 8100 | 0 | 0.081 | 0 % | 1.628 | 0 % |
| draft22/web-quinn/1/10000 | 0.4585 | 0.4585 | 8597 | 0 | 0.085 | 0 % | 0.125 | 0 % |
| draft22/web-quiche/1/10000 | 0.4165 | 0.4165 | 7809 | 0 | 0.084 | 0 % | 0.112 | 0 % |
| draft18/quinn/4/10000 | 0.4305 | 0.4305 | 8072 | 0 | 0.085 | 0 % | 0.109 | 0 % |
| draft18/quiche/4/10000 | 0.3515 | 0.3515 | 6591 | 0 | 0.085 | 0 % | 0.105 | 0 % |
| draft18/web-quinn/4/10000 | 0.3965 | 0.3965 | 7434 | 0 | 0.086 | 0 % | 0.108 | 0 % |
| draft18/web-quiche/4/10000 | 0.3380 | 0.3380 | 6338 | 0 | 0.085 | 0 % | 0.104 | 0 % |
| draft22/quinn/4/10000 | 0.4175 | 0.4175 | 7828 | 0 | 0.086 | 0 % | 0.109 | 0 % |
| draft22/quiche/4/10000 | 0.3715 | 0.3715 | 6966 | 0 | 0.084 | 0 % | 0.152 | 0 % |
| draft22/web-quinn/4/10000 | 0.4185 | 0.4185 | 7847 | 0 | 0.087 | 0 % | 0.107 | 0 % |
| draft22/web-quiche/4/10000 | 0.3490 | 0.3490 | 6544 | 0 | 0.085 | 0 % | 0.105 | 0 % |
| draft18/quinn/16/10000 | 0.2545 | 0.2545 | 4772 | 0 | 0.105 | 0 % | 0.124 | 0 % |
| draft18/quiche/16/10000 | 0.2340 | 0.2340 | 4388 | 0 | 0.105 | 0 % | 0.125 | 0 % |
| draft18/web-quinn/16/10000 | 0.2560 | 0.2560 | 4800 | 0 | 0.109 | 0 % | 0.128 | 0 % |
| draft18/web-quiche/16/10000 | 0.2220 | 0.2220 | 4163 | 0 | 0.107 | 0 % | 0.127 | 0 % |
| draft22/quinn/16/10000 | 0.2295 | 0.2295 | 4303 | 0 | 0.108 | 0 % | 0.219 | 0 % |
| draft22/quiche/16/10000 | 0.2520 | 0.2520 | 4725 | 0 | 0.105 | 0 % | 0.129 | 0 % |
| draft22/web-quinn/16/10000 | 0.2885 | 0.2885 | 5409 | 0 | 0.108 | 0 % | 0.130 | 0 % |
| draft22/web-quiche/16/10000 | 0.2210 | 0.2210 | 4143 | 0 | 0.106 | 0 % | 0.181 | 0 % |

## Stalled subscriber

| Draft, client, server | Fewest of 3,000 groups | ms | Spread | Most bytes in the relay |
| --- | --- | --- | --- | --- |
| moqt-22 Quiche to Quiche | 3000 | 1245 | 0 % | 16777216 |
| moqt-22 Quiche to QuicheWeb | 3000 | 1283 | 0 % | 16777151 |
| moqt-22 Quiche to Quinn | 3000 | 1158 | 0 % | 16777170 |
| moqt-22 QuicheWeb to QuicheWeb | 3000 | 1233 | 0 % | 16777205 |
| moqt-22 QuicheWeb to QuinnWeb | 3000 | 1187 | 0 % | 16777214 |
| moqt-22 Quinn to Quiche | 3000 | 1151 | 0 % | 16777183 |
| moqt-22 Quinn to Quinn | 3000 | 1049 | 0 % | 16777153 |
| moqt-22 Quinn to QuinnWeb | 3000 | 1083 | 0 % | 16777140 |
| moqt-22 QuinnWeb to QuicheWeb | 3000 | 1156 | 0 % | 16777214 |
| moqt-22 QuinnWeb to QuinnWeb | 3000 | 1086 | 0 % | 16777204 |
