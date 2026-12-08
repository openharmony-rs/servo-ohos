#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# /// script
# dependencies = ["matplotlib"]
# ///

import argparse
import csv
from collections import Counter
from pathlib import Path
from statistics import median

import matplotlib

matplotlib.use("Agg")
from matplotlib import pyplot as plt
from matplotlib.ticker import FuncFormatter


def read_run(path):
    counts = Counter()
    with path.open(encoding="utf-8", newline="") as source:
        *rows, total = csv.DictReader(source)
    for row in rows:
        site = row["file"], int(row["line"]), int(row["column"])
        counts[site] += int(row["count"])
    if total["file"] != "total" or int(total["count"]) != counts.total():
        raise ValueError(f"{path}: total does not match call-site counts")
    return counts


def read_cases(directory):
    with (directory / "stub-check-counts.csv").open(encoding="utf-8", newline="") as source:
        return {
            row["case"]: [
                read_run(directory / row["case"] / f"count-{run}.csv")
                for run in range(1, int(row["runs"]) + 1)
            ]
            for row in csv.DictReader(source)
        }


def plot_counts(cases, output):
    sites = sorted({site for runs in cases.values() for counts in runs for site in counts})
    if not sites:
        raise ValueError("no call sites found")
    positions = range(len(cases))
    bottoms = [0] * len(cases)
    fig, ax = plt.subplots(figsize=(max(11, 0.65 * len(cases)), 7), layout="constrained")
    colors = plt.get_cmap("tab20" if len(sites) <= 20 else "turbo", len(sites))
    for index, (file, line, column) in enumerate(sites):
        site = file, line, column
        heights = [median(counts[site] for counts in runs) for runs in cases.values()]
        ax.bar(positions, heights, bottom=bottoms, color=colors(index), label=f"{file}:{line}:{column}")
        bottoms = [bottom + height for bottom, height in zip(bottoms, heights)]

    ax.set_title("JS_IsDomStub calls by case and source location")
    ax.set_ylabel("Calls (median across runs, per call site)")
    ax.set_xticks(positions, list(cases), rotation=55, ha="right")
    ax.yaxis.set_major_formatter(FuncFormatter(lambda value, _: f"{value / 1e6:g}M"))
    ax.set_axisbelow(True)
    ax.grid(axis="y", alpha=0.25)
    ax.legend(title="Call site", loc="upper right", fontsize="small")
    fig.savefig(output, dpi=180)
    plt.close(fig)


def main():
    parser = argparse.ArgumentParser(description="Plot stacked median JS_IsDomStub call counts.")
    parser.add_argument("run_dir", type=Path, help="directory with per-run stub-check CSV files")
    parser.add_argument("--output", type=Path, help="output image (default: stub-check-distribution.png in run_dir)")
    args = parser.parse_args()
    output = args.output or args.run_dir / "stub-check-distribution.png"
    plot_counts(read_cases(args.run_dir), output)
    print(output)


if __name__ == "__main__":
    main()
