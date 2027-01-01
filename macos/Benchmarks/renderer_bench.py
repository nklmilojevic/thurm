"""Paired Release comparisons. Each side supplies a fresh XCTest launch per order."""
import argparse
import hashlib
import itertools
import json
import math
import re
import tempfile
from pathlib import Path
from statistics import median

CASES = {"0": "plain", "1": "dollar", "2": "symbol"}
SIDES = ("baseline", "candidate")
WARMUP = 20
# Symmetric sign-test intervals for independent launch pairs, with at least 95% coverage.
# Each entry is the one-based rank counted from both ends of the sorted changes.
RANK = {12: 3, 24: 7}


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def schedule(pairs=12):
    if pairs not in RANK:
        raise ValueError("Expected 12 or 24 pairs")
    # Each permutation runs twice per block, with opposite launch order.
    block = []
    for reverse in (False, True):
        for i, order in enumerate(itertools.permutations(CASES)):
            sides = SIDES[::-1] if bool(i % 2) != reverse else SIDES
            block.append(("".join(order), sides))
    yield from block
    if pairs == 24:
        for order, sides in reversed(block):
            yield order, sides[::-1]


def parse(output, order, count, *, include_setup=False):
    records = iter(line.split() for line in output.splitlines() if line.startswith("THURM_"))
    cases = {}
    for case in order:
        header = next(records, [])
        if (len(header) != (6 if include_setup else 5) or header[:2] != ["THURM_CASE", case] or
                not all(re.fullmatch(r"[1-9]\d*x[1-9]\d*", v) for v in header[2:4])):
            raise ValueError(f"Missing or invalid case {case}: {header}")
        check = header[4]
        if check != f"keys-{count}":
            frames = re.fullmatch(r"([0-9a-f]{64})-([0-9a-f]{64})", check)
            if not frames or frames[1] == frames[2]:
                raise ValueError(f"Invalid work check for case {case}: {check}")
        samples = []
        for i in range(count):
            row = next(records, [])
            if len(row) != 5 or row[:3] != ["THURM_MS", case, str(i)]:
                raise ValueError(f"Expected case {case}, sample {i}, got {row}")
            times = [float(value) for value in row[3:]]
            if not all(math.isfinite(t) and t > 0 for t in times):
                raise ValueError(f"Invalid duration in {row}")
            samples.append(times)
        record = {"check": header[2:5], "ms": samples}
        if include_setup:
            setup = float(header[5])
            if not math.isfinite(setup) or setup <= 0:
                raise ValueError(f"Invalid setup duration in {header}")
            record["setup_ms"] = setup
        cases[CASES[case]] = record
    if next(records, None) is not None:
        raise ValueError("Unexpected extra samples")
    return cases


def metrics(series):
    warm = sorted(series[WARMUP:])
    stats = {"first": series[0]}
    for p in (50, 95, 99, 100):
        stats[f"p{p}"] = warm[math.ceil(len(warm) * p / 100) - 1]
    return stats


def paired(baseline, candidate):
    rank = RANK.get(len(baseline))
    if not rank or len(candidate) != len(baseline):
        raise ValueError("Expected 12 or 24 complete launch pairs")
    changes = sorted(b - a for a, b in zip(baseline, candidate))
    return {"baseline": median(baseline), "candidate": median(candidate),
            "delta": median(changes), "interval": [changes[rank - 1], changes[-rank]]}


def paired_metrics(groups):
    return {key: paired(*[[trial[key] for trial in groups[side]] for side in SIDES])
            for key in groups["baseline"][0]}


def opening_times(launches):
    groups = {side: [] for side in SIDES}
    for launch in launches:
        first = launch["cases"][CASES[launch["order"][0]]]
        setup = first["setup_ms"]
        draw, end = first["ms"][0]
        groups[launch["side"]].append({
            "setup": setup, "draw": draw, "total": setup + draw, "complete": setup + end,
        })
    return paired_metrics(groups)


def compare(runners, count, *, include_setup=False, pairs=12):
    launches, checks = [], {}
    for index, (order, sides) in enumerate(schedule(pairs), 1):
        for side in sides:
            data = parse(runners[side](order), order, count, include_setup=include_setup)
            for name, case in data.items():
                if checks.setdefault(name, case["check"]) != case["check"]:
                    raise ValueError(f"Work differs for {name} in pair {index}, {side}")
            launches.append({"pair": index, "side": side, "order": order, "cases": data})

    summary, regressions = {}, []
    for name in CASES.values():
        summary[name] = {}
        for column, label in enumerate(("primary", "secondary")):
            groups = {side: [] for side in SIDES}
            for launch in launches:
                series = [row[column] for row in launch["cases"][name]["ms"]]
                groups[launch["side"]].append(metrics(series))
            summary[name][label] = paired_metrics(groups)
        if summary[name]["primary"]["p95"]["interval"][0] > 0:
            regressions.append(name)
    result = {"launches": launches, "warmup": WARMUP, "summary": summary, "regressions": regressions}
    if include_setup:
        result["opening"] = opening_times(launches)
    return result


def parser(description):
    args = argparse.ArgumentParser(description=description)
    args.add_argument("baseline", type=Path)
    args.add_argument("candidate", type=Path)
    args.add_argument("output", type=Path, help="New directory for build logs and results.json")
    args.add_argument("--pairs", type=int, choices=RANK, default=12,
                      help="Matched launch pairs (default 12). Choose 24 to check smaller changes.")
    args.add_argument("--require-archive-change", action="store_true",
                      help="Reject identical Rust libraries before timing a Rust-only change")
    args.add_argument("--fail-on-regression", action="store_true",
                      help="Exit 1 for a positive lower bound on a primary p95 change")
    return args


def print_row(name, endpoint, item):
    low, high = item["interval"]
    print(f"{name:7} {endpoint:18} {item['baseline']:8.4f} {item['candidate']:8.4f} "
          f"{item['delta']:+10.4f} [{low:+.4f}, {high:+.4f}]")


def run(args, prepare, count, endpoints, *, include_setup=False):
    args.output.mkdir(mode=0o700)
    runners, hosts = {}, {}
    with tempfile.TemporaryDirectory(prefix="thurm-bench-") as tmp:
        for side in SIDES:
            checkout = getattr(args, side).resolve(strict=True)
            log = args.output / f"{side}.log"
            print(f"Building {side} in Release. See {log}", flush=True)
            runners[side], hosts[side] = prepare(checkout, Path(tmp).resolve() / side, log)
        if hosts["baseline"]["fixture"] != hosts["candidate"]["fixture"]:
            raise ValueError("Fixture changed during the build")
        if args.require_archive_change and hosts["baseline"]["archive"] == hosts["candidate"]["archive"]:
            raise ValueError("Both builds used the same Rust archive. Check the library paths and rebuild.")
        result = compare(runners, count, include_setup=include_setup, pairs=args.pairs)
    result.update(hosts=hosts, endpoints=endpoints)
    (args.output / "results.json").write_text(json.dumps(result, allow_nan=False) + "\n")
    coverage = "96.14%" if args.pairs == 12 else "97.73%"
    print(f"Warm p95 in ms             baseline candidate   paired change [{coverage} interval]")
    for name, cases in result["summary"].items():
        for label, endpoint in zip(("primary", "secondary"), endpoints):
            print_row(name, endpoint, cases[label]["p95"])
    if include_setup:
        print("First frame per launch in ms")
        for key, label in (("setup", "setup"), ("draw", "draw return"),
                           ("total", "setup + draw"), ("complete", "setup + complete")):
            print_row("opening", label, result["opening"][key])
    if result["regressions"]:
        print("Possible p95 slowdown in", ", ".join(result["regressions"]))
        if args.fail_on_regression:
            raise SystemExit(1)
