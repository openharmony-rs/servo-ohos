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
from typing import NamedTuple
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


# Instruction counts from the real build's disassembly, keyed by CSV source location.
# Keep the original locations for saved runs and add aliases for verified source moves.
STUB_CHECK_INSTRUCTIONS = {
    "components/script_bindings/conversions.rs": {(261, 18): 4},
    "components/script_bindings/reflector.rs": {
        (265, 22): 4,  # materialize_if_needed
        (272, 22): 4,  # previous release
    },
    "mozjs/src/engine/class.rs": {
        (202, 8): 4,  # known_object_realm
    },
    "mozjs/src/engine/mod.rs": {
        (314, 8): 4,   # retain_object
        (345, 12): 4,  # release_object
        (138, 18): 6,  # pool push
        (150, 18): 6,  # pool pop
    },
}


class StubCheckCounts(NamedTuple):
    total: int
    true_count: int | None
    false_count: int | None


def read_check_count(path, *, allow_legacy=False):
    def check_counts(row):
        count = int(row["count"])
        if count < 0:
            raise ValueError("negative call count")
        if not has_outcomes:
            return StubCheckCounts(count, None, None)
        true_count, false_count = int(row["true_count"]), int(row["false_count"])
        if min(true_count, false_count) < 0 or count != true_count + false_count:
            raise ValueError("count does not match true and false counts")
        return StubCheckCounts(count, true_count, false_count)

    try:
        with path.open(encoding="utf-8", newline="") as output:
            reader = csv.DictReader(output)
            outcome_fields = {"true_count", "false_count"}
            columns = set(reader.fieldnames or ())
            has_outcomes = outcome_fields <= columns
            if not has_outcomes and (not allow_legacy or outcome_fields & columns):
                raise ValueError("expected true_count and false_count columns")
            *sites, total = reader
        counts = {}
        for row in sites:
            site = row["file"], int(row["line"]), int(row["column"])
            if site in counts:
                raise ValueError(f"duplicate call site {site}")
            counts[site] = check_counts(row)
        totals = check_counts(total)
        expected = StubCheckCounts(
            sum(row.total for row in counts.values()),
            sum(row.true_count for row in counts.values()) if has_outcomes else None,
            sum(row.false_count for row in counts.values()) if has_outcomes else None,
        )
        if total["file"] != "total" or totals != expected:
            raise ValueError("totals do not match call-site counts")
    except (OSError, KeyError, TypeError, ValueError) as error:
        raise SystemExit(f"{path}: invalid stub check count CSV: {error}") from error
    return totals, counts


def instructions_per_check(file, line, column):
    for suffix, weights in STUB_CHECK_INSTRUCTIONS.items():
        if file == suffix or file.endswith("/" + suffix):
            return weights.get((line, column))
    return None


def write_count_reports(logs, cases):
    count_rows = []
    site_rows = []
    no_calls = StubCheckCounts(0, 0, 0)
    for case, runs in cases.items():
        totals, sites = zip(*runs)
        has_outcomes = all(row.true_count is not None for row in totals)
        case_sites = sorted({site for run in sites for site in run})
        weights = {site: instructions_per_check(*site) for site in case_sites}
        estimates = [
            sum(row.total * weights[site] for site, row in run.items() if weights[site] is not None)
            for run in sites
        ]
        unmapped_calls = [
            sum(row.total for site, row in run.items() if weights[site] is None)
            for run in sites
        ]
        count_rows.append((
            case, len(runs), median(row.total for row in totals),
            median(row.true_count for row in totals) if has_outcomes else None,
            median(row.false_count for row in totals) if has_outcomes else None,
            median(estimates), max(unmapped_calls),
        ))
        for site in case_sites:
            rows = [run.get(site, no_calls) for run in sites]
            median_count = median(row.total for row in rows)
            weight = weights[site]
            site_rows.append((
                case, *site,
                median(row.true_count for row in rows) if has_outcomes else None,
                median(row.false_count for row in rows) if has_outcomes else None,
                median_count, weight, median_count * weight if weight is not None else None,
            ))

    with (logs / "stub-check-counts.csv").open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output)
        writer.writerow((
            "case", "runs", "median_total", "median_true", "median_false",
            "median_estimated_stub_check_instructions", "max_unmapped_calls",
        ))
        writer.writerows(count_rows)
    with (logs / "stub-check-counts-by-caller.csv").open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output)
        writer.writerow((
            "case", "file", "line", "column", "median_true", "median_false", "median_total",
            "instructions_per_check", "median_estimated_stub_check_instructions",
        ))
        writer.writerows(site_rows)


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
        change = f"{(candidate / baseline - 1) * 100:+.2f}" if baseline else "n/a"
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


def run_sample(case, url, binary, log, affinity, environment, timeout):
    command = [*affinity, str(binary), "-z", "--exit", url]
    with log.open("w") as output:
        try:
            subprocess.run(
                command, env=environment, stdout=output, stderr=subprocess.STDOUT,
                timeout=timeout, check=True,
            )
        except (OSError, subprocess.SubprocessError) as error:
            raise SystemExit(f"{log}: {error}") from error
    read_samples(log, [case])


def run_timing_case(case, index, url, case_logs, binaries, affinity, environment, runs, timeout):
    for run in range(1, runs + 1):
        order = binaries if (index + run) % 2 == 0 else reversed(binaries)
        for label in order:
            log = case_logs / f"{label}-{run}.log"
            run_sample(case, url, binaries[label], log, affinity, environment, timeout)


def run_count_case(case, url, case_logs, binary, affinity, environment, runs, timeout):
    counts = []
    for run in range(1, runs + 1):
        log = case_logs / f"count-{run}.log"
        count_csv = log.with_suffix(".csv")
        count_environment = dict(environment, CHECK_COUNT_CSV=str(count_csv))
        run_sample(case, url, binary, log, affinity, count_environment, timeout)
        counts.append(read_check_count(count_csv))
    return counts


def run_benchmarks(root, page, args, binaries, affinity):
    environment = dict(os.environ)
    environment.pop("CHECK_COUNT_CSV", None)
    logs = prepare_run(root, args, binaries, affinity, environment)
    count_binary = binaries.get("count")
    counts_by_case = {}
    for index, case in enumerate(args.case, 1):
        print(f"{index}/{len(args.case)} {case}", flush=True)
        url = page.as_uri() + "?" + urlencode({"case": case, "exact": "1"})
        case_logs = logs / case
        case_logs.mkdir()
        if count_binary is not None:
            counts_by_case[case] = run_count_case(
                case, url, case_logs, count_binary, affinity, environment, args.runs, args.timeout,
            )
        else:
            run_timing_case(
                case, index, url, case_logs, binaries, affinity,
                environment, args.runs, args.timeout,
            )

    if count_binary is not None:
        write_count_reports(logs, counts_by_case)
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
            if "count" in metadata.get("binaries", {}):
                write_count_reports(report_dir, {
                    case: [
                        read_check_count(report_dir / case / f"count-{run}.csv", allow_legacy=True)
                        for run in range(1, metadata["runs"] + 1)
                    ]
                    for case in metadata["cases"]
                })
            else:
                write_comparison(report_dir, metadata["cases"], metadata["runs"])
    else:
        run_benchmarks(root, args.page, args, binaries, affinity)


if __name__ == "__main__":
    main()
