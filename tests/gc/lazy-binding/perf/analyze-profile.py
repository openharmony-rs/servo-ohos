#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

import argparse
import csv
import gzip
import json
from collections import Counter
from pathlib import Path
from statistics import median


def load_symbols(libs, sidecar):
    strings = sidecar["string_table"]
    by_build = {(lib["debug_name"], lib["code_id"]): lib for lib in sidecar["data"]}
    resolved = []
    for lib in libs:
        symbols = by_build.get((lib["debugName"], lib["codeId"]))
        addresses = {}
        if symbols:
            table = symbols["symbol_table"]
            for address, index in symbols["known_addresses"]:
                entry = table[index]
                names = {strings[entry["symbol"]]}
                names.update(strings[frame["function"]] for frame in entry.get("frames", [])
                             if frame.get("function") is not None)
                addresses[address] = names
        resolved.append(addresses)
    return resolved


def stack_matches(thread, symbols, prefixes, subgroups):
    strings = thread["stringArray"]
    frames = thread["frameTable"]
    funcs = thread["funcTable"]
    resources = thread["resourceTable"]
    frame_matches = []
    for frame, func in enumerate(frames["func"]):
        name = strings[funcs["name"][func]]
        resource = funcs["resource"][func]
        lib = resources["lib"][resource] if resource is not None and resource >= 0 else None
        address = frames["address"][frame]
        names = symbols[lib].get(address) if lib is not None and lib >= 0 else None
        unresolved = names is None and name.startswith("0x")
        matches = frozenset(prefix for prefix in prefixes
                            if any(symbol.startswith(prefix) for symbol in (names or {name})))
        frame_matches.append((matches, unresolved, lib, address))

    stacks = thread["stackTable"]
    masks = []
    for frame, parent in zip(stacks["frame"], stacks["prefix"], strict=True):
        matches, unresolved, lib, address = frame_matches[frame]
        parent_matches, parent_unresolved, children = (
            masks[parent] if parent is not None else (frozenset(), False, frozenset())
        )
        children = children | {
            key for key, (include, under, without_ancestor, address_range) in subgroups.items()
            if matches.intersection(include)
            and (under is None or parent_matches.intersection(under))
            and parent_matches.isdisjoint(without_ancestor)
            and (address_range is None or
                 (lib == address_range[0] and address_range[1] <= address < address_range[2]))
        }
        masks.append((matches | parent_matches, unresolved or parent_unresolved, children))
    return masks


def resolve_subgroup_ranges(libs, subgroups):
    resolved = {}
    for key, (include, under, without_ancestor, ranges) in subgroups.items():
        if ranges is None:
            resolved[key] = include, under, without_ancestor, None
            continue
        # An inlined region is specific to a linked binary. Leave it unavailable for other builds.
        for lib, library in enumerate(libs):
            bounds = ranges.get(library["codeId"])
            if bounds is not None:
                start, end = (int(bound, 0) for bound in bounds)
                resolved[key] = include, under, without_ancestor, (lib, start, end)
                break
    return resolved


def summarize(profile_dir, case, build, groups, exclusions, subgroups):
    stem = profile_dir / f"{case}.{build}"
    with gzip.open(f"{stem}.json.gz", "rt", encoding="utf-8") as stream:
        profile = json.load(stream)
    sidecar = json.loads(Path(f"{stem}.json.syms.json").read_text(encoding="utf-8"))
    if profile["meta"]["sampleUnits"].get("threadCPUDelta") != "µs":
        raise ValueError(f"{stem}: expected threadCPUDelta in microseconds")
    symbols = load_symbols(profile["libs"], sidecar)
    subgroups = resolve_subgroup_ranges(profile["libs"], subgroups)
    prefixes = {prefix for group in groups.values() for prefix in group}
    prefixes.update(prefix for include, _, _, _ in subgroups.values() for prefix in include)
    threads = [thread for thread in profile["threads"] if thread["name"].startswith("Script#")]
    if not threads or len({thread["pid"] for thread in threads}) != len(threads):
        raise ValueError(f"{stem}: expected one script thread per process")

    counts = Counter()
    observed = set()
    process_cpu_us = {key: [] for key in [(name, "") for name in groups] + list(subgroups)}
    process_total_cpu_us = []
    total_samples = 0
    unresolved_samples = 0
    for thread in threads:
        masks = stack_matches(thread, symbols, prefixes, subgroups)
        cpu_us = Counter()
        samples = thread["samples"]
        process_total_cpu_us.append(sum(samples["threadCPUDelta"]))
        for stack, delta in zip(samples["stack"], samples["threadCPUDelta"], strict=True):
            total_samples += 1
            if stack is None:
                unresolved_samples += 1
                continue
            matches, unresolved, children = masks[stack]
            unresolved_samples += unresolved
            observed.update(matches)
            matched_groups = {
                name for name, group in groups.items()
                if matches.intersection(group) and matches.isdisjoint(exclusions.get(name, ()))
            }
            for key in [(name, "") for name in matched_groups] + [
                key for key in children if key[0] in matched_groups
            ]:
                counts[key] += 1
                cpu_us[key] += delta
        for key in process_cpu_us:
            process_cpu_us[key].append(cpu_us[key])

    return counts, process_cpu_us, observed, total_samples, unresolved_samples, process_total_cpu_us


def median_cpu_share(group_cpu_us, total_cpu_us):
    shares = [100 * group / total for group, total in zip(group_cpu_us, total_cpu_us, strict=True) if total]
    return f"{median(shares):.2f}" if shares else "n/a"


def main():
    parser = argparse.ArgumentParser(description="Compare inclusive CPU samples by function prefix.")
    parser.add_argument("profile_dir", type=Path)
    parser.add_argument("--config", type=Path, default=Path(__file__).with_name("profile-functions.json"))
    parser.add_argument("--case", action="append", help="profile case ID; repeat to select multiple cases")
    parser.add_argument("--output", type=Path, help="CSV path (default: inclusive-comparison.csv in profile_dir)")
    args = parser.parse_args()
    config = json.loads(args.config.read_text(encoding="utf-8"))
    aliases = config.get("case_aliases", {})
    cases = args.case or [
        case for case in config["cases"] | aliases
        if any((args.profile_dir / f"{case}.{build}.json.gz").is_file()
               for build in ("baseline", "candidate"))
    ]
    if not cases:
        parser.error("no configured profiles found")
    rows = []
    for case in cases:
        configured_case = aliases.get(case, case)
        if configured_case not in config["cases"]:
            parser.error(f"unknown case: {case}")
        rules = config["common"] | config["cases"][configured_case]
        groups = {
            name: rule["include"] if isinstance(rule, dict) else rule
            for name, rule in rules.items()
        }
        exclusions = {
            name: {prefix for excluded in rule["exclude_groups"] for prefix in groups[excluded]}
            for name, rule in rules.items() if isinstance(rule, dict)
        }
        subgroups = {}
        for name, children in config.get("subgroups", {}).items():
            if name not in groups:
                continue
            for child, rule in children.items():
                ancestor = rule.get("under", name)
                subgroups[name, child] = (
                    groups[rule["include_group"]] if "include_group" in rule else rule["include"],
                    groups[ancestor] if ancestor is not None else None,
                    groups[rule["without_ancestor"]] if "without_ancestor" in rule else (),
                    rule.get("address_ranges"),
                )
        baseline, candidate = (
            summarize(args.profile_dir, case, build, groups, exclusions, subgroups)
            for build in ("baseline", "candidate")
        )
        statistics = {}
        for name, prefixes in groups.items():
            statistics[name, ""] = prefixes
            statistics.update({key: rule[0] for key, rule in subgroups.items() if key[0] == name})
        for key, prefixes in statistics.items():
            name, child = key
            b_count, b_cpu, b_seen, b_total, b_unresolved, b_total_cpu = baseline
            c_count, c_cpu, c_seen, c_total, c_unresolved, c_total_cpu = candidate
            b_values, c_values = b_cpu.get(key), c_cpu.get(key)
            b_ms = median(b_values) / 1000 if b_values is not None else None
            c_ms = median(c_values) / 1000 if c_values is not None else None
            rows.append((
                case, name, child, len(b_total_cpu), len(c_total_cpu),
                b_count[key] if b_values is not None else "n/a",
                c_count[key] if c_values is not None else "n/a",
                f"{b_ms:.3f}" if b_ms is not None else "n/a",
                f"{c_ms:.3f}" if c_ms is not None else "n/a",
                f"{c_ms - b_ms:+.3f}" if b_ms is not None and c_ms is not None else "n/a",
                median_cpu_share(b_values, b_total_cpu) if b_values is not None else "n/a",
                median_cpu_share(c_values, c_total_cpu) if c_values is not None else "n/a",
                median_cpu_share(b_values, b_cpu[name, ""]) if child and b_values is not None else "",
                median_cpu_share(c_values, c_cpu[name, ""]) if child and c_values is not None else "",
                b_total, c_total, b_unresolved, c_unresolved,
                " | ".join(prefix for prefix in prefixes if prefix not in b_seen),
                " | ".join(prefix for prefix in prefixes if prefix not in c_seen),
            ))
    output = args.output or args.profile_dir / "inclusive-comparison.csv"
    with output.open("w", encoding="utf-8", newline="") as report:
        writer = csv.writer(report)
        writer.writerow((
            "case", "group", "subgroup", "baseline_runs", "candidate_runs",
            "baseline_inclusive_samples", "candidate_inclusive_samples",
            "baseline_median_cpu_ms", "candidate_median_cpu_ms", "delta_median_cpu_ms",
            "baseline_median_script_cpu_share_pct", "candidate_median_script_cpu_share_pct",
            "baseline_median_parent_cpu_share_pct", "candidate_median_parent_cpu_share_pct",
            "baseline_script_samples", "candidate_script_samples",
            "baseline_samples_with_unresolved_frames", "candidate_samples_with_unresolved_frames",
            "baseline_unmatched_prefixes", "candidate_unmatched_prefixes",
        ))
        writer.writerows(rows)
    print(output)


if __name__ == "__main__":
    main()
