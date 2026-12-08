# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import subprocess
from pathlib import Path


def require_stats_disabled(binaries, prefs, log_dir, *, timeout=120, env=None):
    page = Path(__file__).with_name("materialize-stats-probe.html").resolve().as_uri()
    for label, binary in binaries.items():
        log = log_dir / f"{label}.materialize-stats-probe.log"
        try:
            with log.open("w", encoding="utf-8") as output:
                subprocess.run(
                    [binary, "-z", "--exit", "--prefs-file", prefs, page],
                    env=env,
                    stdout=output,
                    stderr=subprocess.STDOUT,
                    timeout=timeout,
                    check=True,
                )
        except (OSError, subprocess.SubprocessError) as error:
            raise SystemExit(f"{label} materialize_stats probe failed: {error}. See {log}") from error

        lines = log.read_text(encoding="utf-8", errors="replace").splitlines()
        if label == "baseline" and "[INFO] window.runtime is unavailable" in lines:
            print(f"{label}: legacy build without window.runtime", flush=True)
            continue
        if "[PASS] materialize_stats is disabled" not in lines:
            reason = next(
                (line.removeprefix("[FAIL] ") for line in lines if line.startswith("[FAIL] ")),
                "probe did not confirm that materialize_stats is disabled",
            )
            raise SystemExit(f"{label}: {reason}. See {log}")
        print(f"{label}: materialize_stats is disabled", flush=True)
