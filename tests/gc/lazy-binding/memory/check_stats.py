#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Check the JS_DestroyContext samples for one lazy-binding memory page."""

import csv
import sys

STUB_COUNTERS = ("dom_stub_count", "dom_stub_size")
COUNTERS = (*STUB_COUNTERS, "obj_count", "pool_count", "pool_size")
# The current fixtures reclaim all stubs at shutdown GC. Allow some variation
# across builds while still requiring substantial reclamation on every page.
MIN_STUB_GC_DROP_PERCENT = 90
# Closing the window can release a few transient DOM stubs and JSObjects.
# The fixture's live DOM and wrappers are still counted before JS_FreeRuntime.
MAX_SHUTDOWN_DROP = {"dom_stub_count": 4, "obj_count": 16}
OBJECT_COUNTERS = tuple(MAX_SHUTDOWN_DROP)
RECLAMATION_PAGE = "07-shutdown-reclamation"
NODE_COUNT = 256  # Keep in sync with 07-shutdown-reclamation.html.


def read_samples(path):
    with open(path, newline="", encoding="utf-8") as stats_file:
        reader = csv.DictReader(stats_file, strict=True)
        if reader.fieldnames is None or not {"phase", *COUNTERS}.issubset(reader.fieldnames):
            raise ValueError("missing shutdown counter columns")
        has_runtime_id = "runtime_id" in reader.fieldnames
        samples = []
        runtime_ids = set()
        for row in reader:
            if None in row or any(value is None for value in row.values()):
                raise ValueError(f"wrong number of columns on CSV line {reader.line_num}")
            sample = {counter: int(row[counter]) for counter in COUNTERS}
            if any(value < 0 for value in sample.values()):
                raise ValueError(f"negative counter on CSV line {reader.line_num}")
            if has_runtime_id:
                runtime_ids.add(row["runtime_id"])
            samples.append((row["phase"], sample))
        if has_runtime_id and (len(runtime_ids) != 1 or "" in runtime_ids):
            raise ValueError("expected one nonempty runtime ID for all samples")
    return samples


def check_shutdown(page, samples):
    page_samples = ["page"] * (3 if page == RECLAMATION_PAGE else 1)
    expected_phases = page_samples + [
        "before_drain",
        "after_drain",
        "after_shutdown_gc",
        "after_force_free",
    ]
    phases = [phase for phase, _ in samples]
    if phases != expected_phases:
        raise ValueError(f"expected CSV phases {expected_phases}, got {phases}")

    samples = [sample for _, sample in samples]
    closing, before, after_drain, after_gc, after_force_free = samples[-5:]
    print("shutdown memory stats (page -> before drain -> after drain -> after GC -> after force free)")
    for counter in COUNTERS:
        counts = (sample[counter] for sample in (closing, before, after_drain, after_gc, after_force_free))
        print(f"  {counter}: " + " -> ".join(map(str, counts)))

    # Each page has already asserted its expected live heap in-page. Use its
    # own closing counts to check the live teardown sample without fixing the
    # absolute number of QuickJS and Servo objects across builds.
    for counter, max_drop in MAX_SHUTDOWN_DROP.items():
        maximum = closing[counter]
        minimum = max(0, maximum - max_drop)
        actual = before[counter]
        if not minimum <= actual <= maximum:
            raise ValueError(f"{counter} before drain: expected [{minimum}, {maximum}], got {actual}")

    for counter in ("pool_count", "pool_size"):
        if after_drain[counter] != 0:
            raise ValueError(f"{counter} after drain: expected 0, got {after_drain[counter]}")

    for counter in STUB_COUNTERS:
        initial = after_drain[counter]
        remaining = after_gc[counter]
        if initial == 0:
            raise ValueError(f"{counter} after drain: expected a positive baseline for shutdown GC")
        limit = initial * (100 - MIN_STUB_GC_DROP_PERCENT) // 100
        if remaining > limit:
            raise ValueError(
                f"{counter} after shutdown GC: expected at least {MIN_STUB_GC_DROP_PERCENT}% "
                f"reduction from {initial} (at most {limit} remaining), got {remaining}"
            )

    for counter in (*STUB_COUNTERS, "obj_count"):
        if after_force_free[counter] != 0:
            raise ValueError(
                f"{counter} after force free: expected 0, got {after_force_free[counter]}"
            )

    if page == RECLAMATION_PAGE:
        check_reclamation(samples[0], samples[1], before)


def check_reclamation(baseline, loaded, before):
    # Allow incidental bookkeeping such as parser fragments and console logging.
    allowances = {"dom_stub_count": 2, "obj_count": 8}
    for counter in OBJECT_COUNTERS:
        print(
            f"  {counter} (baseline -> loaded -> before drain): "
            f"{baseline[counter]} -> {loaded[counter]} -> {before[counter]}"
        )
    for counter in OBJECT_COUNTERS:
        if loaded[counter] - baseline[counter] < NODE_COUNT:
            raise ValueError(f"{counter} did not grow by at least {NODE_COUNT}")
        limit = baseline[counter] + allowances[counter]
        if before[counter] > limit:
            raise ValueError(f"{counter} before shutdown drain exceeds baseline limit {limit}")


def main():
    if len(sys.argv) != 3:
        print("usage: check_stats.py <page-name> <csv>", file=sys.stderr)
        return 2

    try:
        page, path = sys.argv[1:]
        check_shutdown(page, read_samples(path))
    except (OSError, csv.Error, ValueError) as error:
        print(f"[FAIL] shutdown memory stats: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
