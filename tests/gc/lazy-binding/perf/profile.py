#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import argparse
import os
import subprocess
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory, mkdtemp
from urllib.parse import urlencode

from materialize_stats_probe import require_stats_disabled


CASES = {
    "element-id-first-access": "el.id (with first access)",
    "element-id": "el.id",
    "document-body-first-access": "document.body (with first access)",
    "document-body": "document.body",
    "parent-node-first-access": "el.parentNode (with first access)",
    "parent-node": "el.parentNode",
    "parent-node-only": "el.parentNode only",
    "parent-node-type-only": "parent.nodeType only",
    "set-attribute": "el.setAttribute",
    "get-element-by-id-first-access": "document.getElementById (with first access)",
    "get-element-by-id": "document.getElementById",
    "parse": "parse 20k spans (innerHTML)",
    "parse-walk": "parse 20k + walk children",
    "query-selector-all": "querySelectorAll 20k read all",
    "query-selector-all-build-read-all": "querySelectorAll 20k build + read all",
    "query-selector-all-build-read-20": "querySelectorAll 20k build + read 20%",
    "create-append": "createElement+append 20k",
    "clone-walk": "cloneNode(true) 20k + walk",
}


def main():
    directory = Path(__file__).resolve().parent
    root = directory.parents[3]
    parser = argparse.ArgumentParser(description="Record one Samply profile per case and build.")
    parser.add_argument(
        "--baseline-binary",
        type=Path,
        required=True,
        help="baseline QuickJS build with materialize_stats disabled",
    )
    parser.add_argument(
        "--binary",
        type=Path,
        default=root / "target/release/servoshell",
        help="candidate QuickJS build with materialize_stats disabled",
    )
    parser.add_argument("--output-dir", type=Path, help="override the timestamped local test results directory")
    parser.add_argument("--case", choices=CASES, action="append", help="repeat to select multiple cases")
    parser.add_argument("--iterations", type=int, default=5, help="fresh processes per profile")
    args = parser.parse_args()
    if args.iterations < 1:
        parser.error("--iterations must be positive")

    binaries = {"baseline": args.baseline_binary.resolve(), "candidate": args.binary.resolve()}
    for binary in binaries.values():
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"binary is not executable: {binary}")

    if args.output_dir is None:
        log_root = root / "local-debug/logs/local-tests"
        log_root.mkdir(parents=True, exist_ok=True)
        started = datetime.now().astimezone()
        output_dir = Path(mkdtemp(prefix=f"{started:%Y%m%d-%H%M%S}-lazy-binding-profile-", dir=log_root))
    else:
        output_dir = args.output_dir.resolve()
        output_dir.mkdir(parents=True, exist_ok=True)
    print(f"Results: {output_dir}", flush=True)
    page = (directory / "dom-microbenchmark.html").as_uri()
    prefs = root / "resources/wpt-prefs.json"
    benchmark_prefs = directory.parent / "runtime/prefs.json"
    with TemporaryDirectory(prefix="servo-profile-") as config:
        env = dict(os.environ, XDG_CONFIG_HOME=config)
        require_stats_disabled(binaries, prefs, output_dir, env=env)
        for key in dict.fromkeys(args.case or CASES):
            case = CASES[key]
            url = page + "?" + urlencode({"case": case})
            for label, binary in binaries.items():
                profile = output_dir / f"{key}.{label}.json.gz"
                log = output_dir / f"{key}.{label}.record.log"
                if profile.exists():
                    parser.error(f"profile already exists: {profile}")
                print(f"Recording {label} | {case}", flush=True)
                command = [
                    "samply", "record", "--save-only", "--unstable-presymbolicate",
                    "--iteration-count", str(args.iterations),
                    "--profile-name", f"{label} | {case}",
                    "-o", profile, "--", binary, "-z", "--exit", "--prefs-file", prefs,
                    "--prefs-file", benchmark_prefs, url,
                ]
                with log.open("w", encoding="utf-8") as stream:
                    try:
                        subprocess.run(command, env=env, stdout=stream, stderr=subprocess.STDOUT, check=True)
                    except (OSError, subprocess.CalledProcessError) as error:
                        raise SystemExit(f"{error}\nSee {log}") from error
                text = log.read_text(encoding="utf-8", errors="replace")
                measured_runs = sum(
                    line.rpartition(" ")[0] == f"[BENCH] {case}" for line in text.splitlines()
                )
                if not profile.is_file() or measured_runs != args.iterations:
                    raise SystemExit(f"Missing profile or incomplete benchmark output. See {log}")


if __name__ == "__main__":
    main()
