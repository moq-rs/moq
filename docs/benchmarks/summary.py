#!/usr/bin/env python3
"""Medians and spread of the raw samples in a folder, as Markdown.

Spread is the largest distance of a run from the median, in percent of the median. "Of plain
quinn" divides each run by `without-moqt` of the same run, with as many clients and bytes."""

import re
import statistics
import sys

folder = sys.argv[1]


def read(file, pattern):
    """All runs of each workload, in order."""
    found = {}
    with open(f"{folder}/{file}", encoding="utf-8") as lines:
        for match in filter(None, (re.match(pattern, line) for line in lines)):
            name, *numbers = match.groups()
            found.setdefault(name, []).append([float(number) for number in numbers])
    return found


def median(runs, decimals):
    middle = statistics.median(runs)
    far = max(abs(run - middle) for run in runs)
    return f"{middle:.{decimals}f} | {100 * far / middle:.0f} %"


def table(title, *columns):
    print(f"\n## {title}\n\n| {' | '.join(columns)} |\n|{' --- |' * len(columns)}")


table("Core", "Draft/tracks/objects per stream/bytes", "ns per object", "Spread")
for name, runs in read("session.txt", r"(\S+)\s+(\d+) ns per object").items():
    print(f"| {name} | {median([run[0] for run in runs], 0)} |")

table("Throughput", "Draft/transport/clients/bytes", "Gbit/s", "Spread", "Of plain quinn", "Spread")
throughput = read("throughput.txt", r"(\S+)\s+\S+\s+([\d.]+) Gbit/s")
for name, runs in throughput.items():
    runs = [run[0] for run in runs]
    plain = throughput.get("without-moqt/" + "/".join(name.split("/")[-2:]))
    share = [run / other[0] for run, other in zip(runs, plain)] if plain else None
    print(f"| {name} | {median(runs, 3)} | {median(share, 2) if share else '- | -'} |")

table("Latency at half of that", "Draft/transport/clients/bytes", "Offered Gbit/s", "Achieved",
      "Delivered", "Dropped", "p50 ms", "Spread", "p99 ms", "Spread")
latency = read("latency.txt", r"(\S+)\s+\S+\s+offered\s+([\d.]+) achieved\s+([\d.]+) Gbit/s,"
               r"\s+(\d+) delivered\s+(\d+) dropped, p50\s+([\d.]+) p99\s+([\d.]+)")
for name, runs in latency.items():
    offered, achieved, delivered, dropped, p50, p99 = zip(*runs)
    print(f"| {name} | {offered[0]:.4f} | {statistics.median(achieved):.4f} "
          f"| {sum(delivered):.0f} | {sum(dropped):.0f} | {median(p50, 3)} | {median(p99, 3)} |")

table("Stalled subscriber", "Draft, client, server", "Fewest of 3,000 groups", "ms", "Spread",
      "Most bytes in the relay")
stalled = read("stalled.txt", r"(\S+ \S+ to \S+): (\d+) of 3000 groups in (\d+) ms, at most (\d+)")
for name, runs in sorted(stalled.items()):
    groups, time, most = zip(*runs)
    print(f"| {name} | {min(groups):.0f} | {median(time, 0)} | {max(most):.0f} |")
