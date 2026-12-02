#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import argparse
import csv
import json
import re
import subprocess
from datetime import datetime
from math import comb
from pathlib import Path
from statistics import median
from tempfile import mkdtemp
from urllib.parse import urlencode

from materialize_stats_probe import require_stats_disabled


def paired_statistics(baseline, candidate):
    if 0 in baseline:
        return ("n/a", "n/a", "n/a", "n/a")

    changes = sorted(100 * (after - before) / before for before, after in zip(baseline, candidate))
    count = len(changes)
    lower = upper = "n/a"
    tail = 0
    # Invert the two-sided sign test to get an order-statistic interval
    # with at least 95% coverage when enough pairs are available.
    for index in range(count // 2):
        tail += comb(count, index)
        if 40 * tail > 1 << count:
            break
        lower = f"{changes[index]:+.2f}"
        upper = f"{changes[-index - 1]:+.2f}"

    # The exact two-sided sign test excludes pairs with identical times.
    faster = sum(after < before for before, after in zip(baseline, candidate))
    slower = sum(after > before for before, after in zip(baseline, candidate))
    tail = sum(comb(faster + slower, index) for index in range(min(faster, slower) + 1))
    p_value = min(1.0, 2 * tail / (1 << (faster + slower)))
    return (f"{median(changes):+.2f}", lower, upper, f"{p_value:.6g}")


def repository_version(path, *excluded):
    def git(*args):
        return subprocess.check_output(["git", "-C", path, *args], text=True).strip()

    dirty = git(
        "status", "--porcelain", "--untracked-files=all", "--", ".",
        ":(exclude)local-debug", ":(exclude,glob)**/*.log", *excluded,
    )
    if dirty:
        raise SystemExit(
            f"{path}: commit code and configuration changes before benchmarking:\n{dirty}"
        )
    return {
        "branch": git("branch", "--show-current") or None,
        "commit": git("rev-parse", "HEAD"),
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


def write_report(logs):
    metadata = logs / "meta.json"
    run_count = json.loads(metadata.read_text()).get("runs") if metadata.is_file() else None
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
            "ci95_lower (%)",
            "ci95_upper (%)",
            "sign_test_p",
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


def main():
    directory = Path(__file__).resolve().parent
    root = directory.parents[3]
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
    parser.add_argument("--runs", type=int, default=5, help="process runs per build")
    parser.add_argument("--case", help="exact benchmark name (default: run the full page)")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per process")
    args = parser.parse_args()
    if args.report_only is not None:
        write_report(args.report_only.resolve())
        return
    if args.runs < 1 or args.timeout < 1:
        parser.error("--runs and --timeout must be positive")

    binaries = {"baseline": args.baseline_binary.resolve(), "candidate": args.binary.resolve()}
    for binary in binaries.values():
        if not binary.is_file():
            parser.error(f"binary not found: {binary}")

    servo_version = repository_version(
        root,
        ":(top,exclude)servo-quickjs",
        ":(top,exclude,literal).gitignore",
        ":(top,exclude,literal)Cargo.lock",
    )
    quickjs = root / "servo-quickjs"
    quickjs_version = repository_version(quickjs) if (quickjs / ".git").exists() else None
    started = datetime.now().astimezone()
    log_root = root / "local-debug/logs/local-tests"
    log_root.mkdir(parents=True, exist_ok=True)
    logs = Path(mkdtemp(prefix=f"{started:%Y%m%d-%H%M%S}-lazy-binding-perf-", dir=log_root))
    print(f"Results: {logs}", flush=True)
    page = (directory / "dom-microbenchmark.html").as_uri()
    if args.case is not None:
        page += "?" + urlencode({"case": args.case})
    commands = {label: [str(binary), "-z", "--exit", page] for label, binary in binaries.items()}
    prefs = root / "resources/wpt-prefs.json"
    require_stats_disabled(binaries, prefs, logs, timeout=args.timeout)
    metadata = {
        "servo": servo_version,
        "servo-quickjs": quickjs_version,
        "run_time_local": started.isoformat(timespec="seconds"),
        "run_time_source": "benchmark runner clock",
        "version_notes": "Git revisions describe the current checkouts. Both binaries passed the feature probe.",
        "binaries": {label: str(binary) for label, binary in binaries.items()},
        "commands": commands,
        "runs": args.runs,
        "case": args.case,
    }
    (logs / "meta.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
    expected = [args.case] if args.case is not None else None
    if args.case in ("el.id", "document.body", "el.parentNode", "document.getElementById"):
        expected.insert(0, args.case + " (with first access)")
    for run in range(1, args.runs + 1):
        order = list(binaries) if run % 2 else list(reversed(binaries))
        for label in order:
            print(f"{label} {run}/{args.runs}", flush=True)
            log = logs / f"{label}-{run}.log"
            with log.open("w") as output:
                try:
                    subprocess.run(
                        commands[label],
                        stdout=output,
                        stderr=subprocess.STDOUT,
                        timeout=args.timeout,
                        check=True,
                    )
                except (OSError, subprocess.SubprocessError) as error:
                    raise SystemExit(f"{log}: {error}")
            cases = list(read_samples(log, expected))
            if expected is None:
                if len(cases) != 18:
                    raise SystemExit(f"{log}: expected 18 benchmark cases")
                expected = cases

    write_report(logs)


if __name__ == "__main__":
    main()
