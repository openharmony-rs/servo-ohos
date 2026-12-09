#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import argparse
import csv
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from statistics import median
from urllib.parse import urlencode

from compare import affinity_command, paired_statistics, read_samples, select_benchmark_cases
from materialize_stats_probe import require_stats_disabled


INSTRUCTIONS = "instructions:u"
CPU_EVENTS = ("task-clock", "cycles:u", "context-switches")
CACHE_REFERENCES = "cache-references:u"
CACHE_MISSES = "cache-misses:u"
CACHE_EVENTS = (CACHE_REFERENCES, CACHE_MISSES)
CACHE_MISS_RATE = "cache_miss_rate (%)"


def read_counters(path, events):
    counts = {}
    with path.open(encoding="utf-8") as output:
        for row in csv.reader(output):
            if len(row) < 3:
                continue
            value, _, event = row[:3]
            # perf can add :u to software events when kernel counters are restricted.
            if event in ("task-clock:u", "context-switches:u"):
                event = event.removesuffix(":u")
            if event not in events:
                continue
            try:
                count = float(value) if event == "task-clock" else int(value)
            except ValueError as error:
                raise SystemExit(f"{path}: invalid {event} count: {value}") from error
            if event in counts or count < 0 or (event == INSTRUCTIONS and count == 0):
                raise SystemExit(f"{path}: invalid or duplicate {event} count: {value}")
            counts[event] = count
    if counts.keys() != set(events):
        raise SystemExit(f"{path}: missing counters: {set(events) - counts.keys()}")
    return counts


def analyzer_cpu_seconds():
    processes = subprocess.run(
        ["ps", "-C", "rust-analyzer", "-o", "pid=,times="],
        capture_output=True, text=True,
    )
    if processes.returncode not in (0, 1):
        raise SystemExit(f"ps failed: {processes.stderr.strip()}")
    return dict(line.split() for line in processes.stdout.splitlines())


def measure_case(case, url, logs, binaries, environments, perf, events, index, runs, timeout, affinity):
    logs.mkdir()
    labels = list(binaries)
    samples = {label: [] for label in labels}
    event_groups = [event for event in events if event not in CACHE_EVENTS]
    if CACHE_REFERENCES in events:
        # Measure both sides of the ratio over the same scheduling intervals.
        event_groups.append("{" + ",".join(CACHE_EVENTS) + "}")
    with (logs / "runs.jsonl").open("w", encoding="utf-8") as trace:
        for run in range(1, runs + 1):
            order = labels if (index + run) % 2 == 0 else reversed(labels)
            for label in order:
                log = logs / f"{label}-{run}.log"
                command = [str(binaries[label]), "-z", "--exit", url]
                if events:
                    stat = log.with_suffix(".stat")
                    command = [
                        perf, "stat", "-x", ",", "--no-big-num", "-e", ",".join(event_groups),
                        "-o", str(stat), "--", *command,
                    ]
                command = [*affinity, *command]
                record = {
                    "pair": run, "build": label, "command": command,
                    "started": datetime.now().astimezone().isoformat(timespec="milliseconds"),
                    "loadavg": os.getloadavg(),
                    "rust_analyzer_cpu_seconds": analyzer_cpu_seconds(),
                }
                trace.write(json.dumps(record) + "\n")
                trace.flush()
                with log.open("w", encoding="utf-8") as output:
                    try:
                        subprocess.run(
                            command, env=environments[label], stdout=output, stderr=subprocess.STDOUT,
                            timeout=timeout, check=True,
                        )
                    except (OSError, subprocess.SubprocessError) as error:
                        raise SystemExit(f"{log}: {error}") from error
                values = {"page_ms": read_samples(log, [case])[case]}
                if events:
                    values.update(read_counters(stat, events))
                    if values.get(CACHE_REFERENCES, 0) > 0:
                        values[CACHE_MISS_RATE] = 100 * values[CACHE_MISSES] / values[CACHE_REFERENCES]
                samples[label].append(values)
    return tuple(samples.values())


def summarize_samples(before, after, key, scale=1):
    baseline = [sample[key] for sample in before]
    candidate = [sample[key] for sample in after]
    extra = median(b - a for a, b in zip(baseline, candidate)) / scale
    return (
        median(baseline) / scale, median(candidate) / scale, extra,
        *paired_statistics(baseline, candidate),
    )


def summarize_cache_samples(baseline, candidate):
    pairs = [
        (before, after)
        for before, after in zip(baseline, candidate, strict=True)
        if CACHE_MISS_RATE in before and CACHE_MISS_RATE in after
    ]
    if not pairs:
        return (0, "n/a", "n/a", "n/a", "n/a", "n/a", "n/a", "n/a")
    before, after = zip(*pairs)
    return (len(pairs), *summarize_samples(before, after, CACHE_MISS_RATE))


def write_summary(path, rows, labels, unit):
    with path.open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output)
        writer.writerow([
            "case", f"{labels[0]}_median_{unit}", f"{labels[1]}_median_{unit}",
            f"median_paired_extra_{unit}", "median_paired_delta (%)",
            "paired_mean_ci95_lower (%)", "paired_mean_ci95_upper (%)", "paired_t_test_p",
        ])
        writer.writerows(rows)


@dataclass(frozen=True)
class RunConfig:
    args: argparse.Namespace
    metrics: tuple[str, ...]
    events: tuple[str, ...]
    perf: str | None
    binaries: dict[str, Path]
    affinity: list[str]
    cases: list[str]


def parse_args(root, default_page):
    parser = argparse.ArgumentParser(description="Compare eager Servo builds by elapsed time or perf instructions:u.")
    parser.add_argument("--baseline-binary", type=Path, default=root / "target/dom-stub-ab/false")
    parser.add_argument("--binary", type=Path, default=root / "target/dom-stub-ab/real")
    parser.add_argument(
        "--metric", choices=("instructions", "time", "both"), default="instructions",
        help="collect both metrics in separate processes when using both",
    )
    parser.add_argument(
        "--cpu-stats", action="store_true",
        help="also collect task-clock, user cycles, and context switches with perf",
    )
    parser.add_argument(
        "--cache-stats", action="store_true",
        help="also compare the user-space cache miss rate from perf cache events",
    )
    parser.add_argument("--runs", type=int, default=15, help="paired runs per case (default: 15)")
    parser.add_argument("--page", type=Path, default=default_page, help="benchmark HTML page")
    parser.add_argument(
        "--case", action="append",
        help="run this case, repeat to select more than one (default: all cases)",
    )
    parser.add_argument("--cpus", help="taskset CPU list (default: current affinity when supported)")
    parser.add_argument("--output-dir", type=Path, help="new directory for this comparison")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per process")
    args = parser.parse_args()
    if args.runs < 1 or args.timeout < 1:
        parser.error("--runs and --timeout must be positive")

    metrics = ("time", "instructions") if args.metric == "both" else (args.metric,)
    if args.cpu_stats and "instructions" not in metrics:
        parser.error("--cpu-stats requires --metric instructions or both")
    if args.cache_stats and "instructions" not in metrics:
        parser.error("--cache-stats requires --metric instructions or both")
    events = (INSTRUCTIONS,)
    if args.cpu_stats:
        events += CPU_EVENTS
    if args.cache_stats:
        events += CACHE_EVENTS
    perf = shutil.which("perf") if "instructions" in metrics else None
    if "instructions" in metrics and perf is None:
        parser.error("perf is required")
    binaries = {"baseline": args.baseline_binary.resolve(), "candidate": args.binary.resolve()}
    for binary in binaries.values():
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"binary is not executable: {binary}")
    labels = list(binaries)
    if binaries[labels[0]].samefile(binaries[labels[1]]):
        parser.error("pass two different binaries")

    args.page = args.page.resolve()
    selected = select_benchmark_cases(parser, args.page, args.case)
    affinity = affinity_command(parser, args.cpus, required=False)
    return RunConfig(args, metrics, events, perf, binaries, affinity, selected)


def prepare_run(root, page, config, environments):
    args = config.args
    started = datetime.now().astimezone()
    logs = (
        args.output_dir.resolve() if args.output_dir else
        root / "local-debug/logs/eager-check-ablation" / f"{started:%Y%m%d-%H%M%S}-instructions"
    )
    try:
        logs.mkdir(parents=True)
    except FileExistsError as error:
        raise SystemExit(f"{logs}: batch directory already exists") from error
    print(f"Results: {logs}", flush=True)
    command = shlex.join([sys.executable, *sys.orig_argv[1:]])
    for name in ("TZ", "BENCH_BASELINE_KIND"):
        if name in os.environ:
            command = f"{name}={shlex.quote(os.environ[name])} {command}"
    (logs / "command.sh").write_text(
        "#!/bin/sh\ncd " + shlex.quote(str(Path.cwd())) + " || exit 1\n" + command + "\n",
        encoding="utf-8",
    )
    metadata = {
        "started": started.isoformat(timespec="seconds"),
        "baseline_kind": os.environ.get("BENCH_BASELINE_KIND"),
        "environment": {
            label: {name: env.get(name) for name in ("LC_ALL",)}
            for label, env in environments.items()
        },
        "metrics": config.metrics,
        "affinity_command": config.affinity,
        "page": str(page),
        "events": config.events if config.perf else (),
        "script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "page_sha256": hashlib.sha256(page.read_bytes()).hexdigest(),
        "binary_sha256": {
            label: hashlib.sha256(binary.read_bytes()).hexdigest()
            for label, binary in config.binaries.items()
        },
        "perf": config.perf,
        "binaries": {label: str(binary) for label, binary in config.binaries.items()},
        "cases": config.cases,
        "runs": args.runs,
        "timeout": args.timeout,
        "order": "Alternating within each case and across case starts",
    }
    (logs / "meta.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
    for label, binary in config.binaries.items():
        require_stats_disabled(
            {label: binary}, root / "resources/wpt-prefs.json", logs,
            timeout=args.timeout, env=environments[label],
        )

    return logs


def run_benchmarks(page, logs, config, environments):
    args = config.args
    metrics = config.metrics
    labels = list(config.binaries)
    rows = {metric: [] for metric in metrics}
    cpu_rows = []
    cache_rows = []
    for index, case in enumerate(config.cases, 1):
        print(f"{index}/{len(config.cases)} {case}", flush=True)
        case_logs = logs / case
        if len(metrics) > 1:
            case_logs.mkdir()
        url = page.as_uri() + "?" + urlencode({"case": case, "exact": "1"})
        for metric in metrics:
            metric_logs = case_logs / metric if len(metrics) > 1 else case_logs
            perf_events = config.events if metric == "instructions" else ()
            baseline, candidate = measure_case(
                case, url, metric_logs, config.binaries, environments, config.perf,
                perf_events, index, args.runs, args.timeout, config.affinity,
            )
            key, scale, unit = (
                ("page_ms", 1000, "ms") if metric == "time"
                else (INSTRUCTIONS, 1, "instructions")
            )
            result = summarize_samples(baseline, candidate, key, scale)
            rows[metric].append((case, *result))
            name = f"summary-{metric}.csv" if len(metrics) > 1 else "summary.csv"
            write_summary(logs / name, rows[metric], labels, unit)
            if perf_events and args.cpu_stats:
                cpu_rows.extend(
                    (case, event, *summarize_samples(
                        baseline, candidate, event, 1000 if event == "page_ms" else 1,
                    ))
                    for event in ("page_ms", INSTRUCTIONS, *CPU_EVENTS)
                )
                write_cpu_summary(logs / "summary-cpu.csv", cpu_rows, labels)
            if CACHE_REFERENCES in perf_events:
                cache_rows.append((case, *summarize_cache_samples(baseline, candidate)))
                write_cache_summary(logs / "summary-cache.csv", cache_rows, labels)
            print(f"  {result[2]:+,.3f} {unit}, {result[3]}% (paired median)", flush=True)
    print(f"Summaries: {logs}", flush=True)


def write_cpu_summary(path, rows, labels):
    with path.open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output)
        writer.writerow([
            "case", "metric", f"{labels[0]}_median", f"{labels[1]}_median",
            "median_paired_extra", "median_paired_delta (%)",
            "paired_mean_ci95_lower (%)", "paired_mean_ci95_upper (%)", "paired_t_test_p",
        ])
        writer.writerows(rows)


def write_cache_summary(path, rows, labels):
    with path.open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output)
        writer.writerow([
            "case", "valid_pairs",
            f"{labels[0]}_median_{CACHE_MISS_RATE}", f"{labels[1]}_median_{CACHE_MISS_RATE}",
            "median_paired_extra_pp", "median_paired_delta (%)",
            "paired_mean_ci95_lower (%)", "paired_mean_ci95_upper (%)", "paired_t_test_p",
        ])
        writer.writerows(rows)


def main():
    directory = Path(__file__).resolve().parent
    root = directory.parents[3]
    config = parse_args(root, directory / "dom-microbenchmark.html")
    page = config.args.page
    environment = dict(os.environ, LC_ALL="C")
    environment.pop("CHECK_COUNT_CSV", None)
    environments = dict.fromkeys(config.binaries, environment)
    logs = prepare_run(root, page, config, environments)
    run_benchmarks(page, logs, config, environments)


if __name__ == "__main__":
    main()
