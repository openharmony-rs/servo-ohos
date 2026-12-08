#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import argparse
import csv
import hashlib
import json
import os
import re
import shutil
import subprocess
from datetime import datetime
from pathlib import Path
from statistics import mean, median
from tempfile import mkdtemp
from urllib.parse import urlencode

from materialize_stats_probe import require_stats_disabled

try:
    from scipy.stats import ttest_rel
except ModuleNotFoundError as error:
    if error.name != "scipy":
        raise
    raise SystemExit('Install SciPy >= 1.10 in the Python environment running this script.') from error


def benchmark_cases(page):
    cases = re.findall(r'^\s*(?:measure|once)\("([^"]+)"', page.read_text(), re.MULTILINE)
    if not cases or len(cases) != len(set(cases)) or any(
        "/" in case or case in {".", ".."} for case in cases
    ):
        raise SystemExit(f"{page}: expected unique case names suitable for log directories")
    return cases


def select_benchmark_cases(parser, page, selected):
    if not page.is_file():
        parser.error(f"benchmark page not found: {page}")
    cases = benchmark_cases(page)
    if selected is None:
        return cases
    if len(set(selected)) != len(selected):
        parser.error("pass each --case only once")
    for case in selected:
        if case not in cases:
            parser.error(f"unknown case {case!r} for {page}; choices: {', '.join(cases)}")
    return selected


def affinity_command(parser, cpus, *, required):
    taskset = shutil.which("taskset")
    if cpus is None and taskset and hasattr(os, "sched_getaffinity"):
        cpus = ",".join(map(str, sorted(os.sched_getaffinity(0))))
    if not taskset or not cpus:
        if required or cpus:
            parser.error("CPU affinity requires taskset and an available CPU list")
        return []
    command = [taskset, "-c", cpus]
    probe = subprocess.run([*command, "true"], capture_output=True, text=True)
    if probe.returncode:
        parser.error(probe.stderr.strip())
    return command


def read_check_count(path):
    try:
        with path.open(newline="") as output:
            *sites, total = csv.DictReader(output)
        count = int(total["count"])
        if total["file"] != "total" or count != sum(int(site["count"]) for site in sites):
            raise ValueError("total does not match call-site counts")
    except (OSError, KeyError, TypeError, ValueError) as error:
        raise SystemExit(f"{path}: invalid stub check count CSV: {error}") from error
    return count


def paired_statistics(baseline, candidate):
    pairs = list(zip(baseline, candidate, strict=True))
    relative_median = "n/a"
    if pairs and all(before != 0 for before, _ in pairs):
        relative_median = f"{median(100 * (after - before) / before for before, after in pairs):+.2f}"
    if len(pairs) < 2:
        return relative_median, "n/a", "n/a", "n/a"

    differences = [after - before for before, after in pairs]
    if all(difference == differences[0] for difference in differences):
        # A constant difference has zero standard error.
        ci_lower = ci_upper = differences[0]
        p_value = 0.0 if differences[0] else None
    else:
        test = ttest_rel(candidate, baseline)
        ci_lower, ci_upper = test.confidence_interval(confidence_level=0.95)
        p_value = test.pvalue

    # Express the interval for the mean paired difference relative to the baseline mean.
    baseline_mean = mean(baseline)
    lower = upper = "n/a"
    if baseline_mean:
        lower = f"{100 * ci_lower / baseline_mean:+.2f}"
        upper = f"{100 * ci_upper / baseline_mean:+.2f}"
    return relative_median, lower, upper, "n/a" if p_value is None else f"{p_value:.6g}"


def repository_version(path, *excluded):
    def git(*args):
        return subprocess.check_output(["git", "-C", path, *args], text=True).strip()

    dirty = git(
        "status", "--porcelain", "--untracked-files=all", "--", ".",
        ":(exclude)local-debug", ":(exclude,glob)**/*.log", *excluded,
    )
    return {
        "branch": git("branch", "--show-current") or None,
        "commit": git("rev-parse", "HEAD"),
        "dirty": dirty.splitlines(),
    }


def read_samples(log, expected_cases=None):
    output = log.read_text(errors="replace")
    rows = re.findall(r"^\[BENCH\] (.+) ([0-9]+\.[0-9]{3})$", output, re.MULTILINE)
    samples = {name: int(elapsed.replace(".", "")) for name, elapsed in rows}
    if (
        not samples
        or len(rows) != len(samples)
        or "[BENCH-END]" not in output
        or (expected_cases is not None and list(samples) != expected_cases)
    ):
        raise SystemExit(f"{log}: incomplete benchmark output or unexpected cases")
    return samples


def write_report(logs, run_count=None):
    metadata = logs / "meta.json"
    if run_count is None and metadata.is_file():
        run_count = json.loads(metadata.read_text()).get("runs")
    run_ids = {}
    for label in ("baseline", "candidate"):
        run_ids[label] = {
            int(match[1])
            for path in logs.glob(f"{label}-*.log")
            if (match := re.fullmatch(rf"{label}-([1-9][0-9]*)\.log", path.name))
        }
    count = run_count if run_count is not None else max(run_ids["baseline"], default=0)
    if count < 1 or any(ids != set(range(1, count + 1)) for ids in run_ids.values()):
        raise SystemExit(f"{logs}: missing or unmatched benchmark runs")

    samples = {label: {} for label in run_ids}
    expected = None
    for run in range(1, count + 1):
        for label in samples:
            values = read_samples(logs / f"{label}-{run}.log", expected)
            if expected is None:
                expected = list(values)
            for name, elapsed in values.items():
                samples[label].setdefault(name, []).append(elapsed)
    rows = [
        (
            "case",
            "base_median_ms",
            "cand_median_ms",
            "delta_of_medians (%)",
            "median_of_pair_delta (%)",
            "paired_mean_ci95_lower (%)",
            "paired_mean_ci95_upper (%)",
            "paired_t_test_p",
        )
    ]
    for name in expected:
        baseline_samples = samples["baseline"][name]
        candidate_samples = samples["candidate"][name]
        baseline = median(baseline_samples)
        candidate = median(candidate_samples)
        change = f"{(candidate / baseline - 1) * 100:+.2f}%" if baseline else "n/a"
        rows.append(
            (
                name,
                f"{baseline / 1000:.3f}",
                f"{candidate / 1000:.3f}",
                change,
                *paired_statistics(baseline_samples, candidate_samples),
            )
        )
    with (logs / "comparison.csv").open("w", encoding="utf-8", newline="") as report:
        csv.writer(report).writerows(rows)
    for row in rows:
        print("\t".join(row))
    return rows


def parse_args(root, default_page):
    parser = argparse.ArgumentParser(description="Compare lazy-binding benchmark times.")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--report-only", type=Path, metavar="RUN_DIR", help="regenerate CSV from saved logs")
    mode.add_argument(
        "--baseline-binary",
        type=Path,
        help="baseline QuickJS build with materialize_stats disabled",
    )
    parser.add_argument(
        "--binary",
        type=Path,
        default=root / "target/release/servoshell",
        help="candidate QuickJS build with materialize_stats disabled",
    )
    mode.add_argument("--count-binary", type=Path, help="collect CHECK_COUNT_CSV from one build")
    parser.add_argument("--cpus", help="taskset CPU list (default: current affinity)")
    parser.add_argument("--output-dir", type=Path, help="new directory for this comparison")
    parser.add_argument("--runs", type=int, default=15, help="process runs per build")
    parser.add_argument("--page", type=Path, default=default_page, help="benchmark HTML page")
    parser.add_argument("--case", action="append", help="exact case, repeat to select several")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per process")
    args = parser.parse_args()
    if args.report_only is not None:
        return args, {}, []
    if args.runs < 1 or args.timeout < 1:
        parser.error("--runs and --timeout must be positive")

    affinity = affinity_command(parser, args.cpus, required=True)
    args.page = args.page.resolve()
    args.case = select_benchmark_cases(parser, args.page, args.case)
    binaries = (
        {"count": args.count_binary.resolve()} if args.count_binary else
        {"baseline": args.baseline_binary.resolve(), "candidate": args.binary.resolve()}
    )
    for binary in binaries.values():
        if not binary.is_file():
            parser.error(f"binary not found: {binary}")

    return args, binaries, affinity


def checkout_versions(root):
    servo_version = repository_version(
        root,
        ":(top,exclude)servo-quickjs",
        ":(top,exclude,literal).gitignore",
        ":(top,exclude,literal)Cargo.lock",
        ":(top,exclude,literal)uv.lock",
        ":(top,exclude,literal)tests/local",
        ":(top,exclude,literal)tests/gc/lazy-binding/perf/README.md",
        ":(top,exclude,literal)tests/gc/lazy-binding/perf/compare.py",
        ":(top,exclude,literal)tests/gc/lazy-binding/perf/compare-instructions.py",
    )
    quickjs = root / "servo-quickjs"
    quickjs_version = repository_version(quickjs) if (quickjs / ".git").exists() else None
    return servo_version, quickjs_version


def prepare_run(root, args, binaries, affinity, environment):
    servo_version, quickjs_version = checkout_versions(root)
    started = datetime.now().astimezone()
    if args.output_dir:
        logs = args.output_dir.resolve()
        logs.mkdir(parents=True)
    else:
        log_root = root / "local-debug/logs/eager-check-ablation"
        log_root.mkdir(parents=True, exist_ok=True)
        logs = Path(mkdtemp(prefix=f"{started:%Y%m%d-%H%M%S}-time-", dir=log_root))
    print(f"Results: {logs}", flush=True)
    prefs = root / "resources/wpt-prefs.json"
    require_stats_disabled(binaries, prefs, logs, timeout=args.timeout, env=environment)
    metadata = {
        "servo": servo_version,
        "servo-quickjs": quickjs_version,
        "baseline_kind": os.environ.get("BENCH_BASELINE_KIND"),
        "run_time_local": started.isoformat(timespec="seconds"),
        "run_time_source": "benchmark runner clock",
        "version_notes": "Git revisions describe the current checkouts. Both binaries passed the feature probe.",
        "binaries": {label: str(binary) for label, binary in binaries.items()},
        "affinity_command": affinity,
        "page": str(args.page),
        "page_sha256": hashlib.sha256(args.page.read_bytes()).hexdigest(),
        "runs": args.runs,
        "cases": args.case,
    }
    (logs / "meta.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
    return logs


def run_case(case, index, page, case_logs, binaries, affinity, environment, runs, timeout):
    case_logs.mkdir()
    url = page.as_uri() + "?" + urlencode({"case": case, "exact": "1"})
    collect_counts = "count" in binaries
    counts = []
    for run in range(1, runs + 1):
        order = binaries if (index + run) % 2 == 0 else reversed(binaries)
        for label in order:
            log = case_logs / f"{label}-{run}.log"
            command = [*affinity, str(binaries[label]), "-z", "--exit", url]
            env = environment
            if collect_counts:
                count_csv = log.with_suffix(".csv")
                env = dict(environment, CHECK_COUNT_CSV=str(count_csv))
            with log.open("w") as output:
                try:
                    subprocess.run(
                        command, env=env, stdout=output, stderr=subprocess.STDOUT,
                        timeout=timeout, check=True,
                    )
                except (OSError, subprocess.SubprocessError) as error:
                    raise SystemExit(f"{log}: {error}") from error
            read_samples(log, [case])
            if collect_counts:
                counts.append(read_check_count(count_csv))
    return counts


def run_benchmarks(root, page, args, binaries, affinity):
    environment = dict(os.environ)
    environment.pop("CHECK_COUNT_CSV", None)
    logs = prepare_run(root, args, binaries, affinity, environment)
    count_rows = []
    for index, case in enumerate(args.case, 1):
        print(f"{index}/{len(args.case)} {case}", flush=True)
        counts = run_case(
            case, index, page, logs / case, binaries, affinity,
            environment, args.runs, args.timeout,
        )
        if args.count_binary:
            count_rows.append((case, len(counts), median(counts)))

    if args.count_binary:
        with (logs / "stub-check-counts.csv").open("w", newline="") as output:
            writer = csv.writer(output)
            writer.writerow(("case", "runs", "median_total"))
            writer.writerows(count_rows)
    else:
        write_comparison(logs, args.case, args.runs)


def write_comparison(logs, cases, runs):
    header = None
    rows = []
    for case in cases:
        header, *case_rows = write_report(logs / case, runs)
        rows.extend(case_rows)
    with (logs / "comparison.csv").open("w", newline="") as report:
        csv.writer(report).writerows([header, *rows])


def main():
    directory = Path(__file__).resolve().parent
    root = directory.parents[3]
    page = directory / "dom-microbenchmark.html"
    args, binaries, affinity = parse_args(root, page)
    if args.report_only is not None:
        report_dir = args.report_only.resolve()
        if (report_dir / "baseline-1.log").exists():
            write_report(report_dir)
        else:
            metadata = json.loads((report_dir / "meta.json").read_text())
            write_comparison(report_dir, metadata["cases"], metadata["runs"])
    else:
        run_benchmarks(root, args.page, args, binaries, affinity)


if __name__ == "__main__":
    main()
