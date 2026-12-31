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


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def schedule():
    # Each permutation runs twice, with opposite launch order.
    for reverse in (False, True):
        for i, order in enumerate(itertools.permutations(CASES)):
            yield "".join(order), SIDES[::-1] if bool(i % 2) != reverse else SIDES


def parse(output, order, count):
    records = iter(line.split() for line in output.splitlines() if line.startswith("THURM_"))
    cases = {}
    for case in order:
        header = next(records, [])
        if (len(header) != 5 or header[:2] != ["THURM_CASE", case] or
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
        cases[CASES[case]] = {"check": header[2:], "ms": samples}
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
    # For 12 independent pairs, the 3rd and 10th order statistics give a
    # two-sided 96.14% sign-test interval for the population median change.
    changes = sorted(b - a for a, b in zip(baseline, candidate))
    if len(baseline) != 12 or len(candidate) != 12:
        raise ValueError("Expected 12 complete launch pairs")
    return {"baseline": median(baseline), "candidate": median(candidate),
            "delta": median(changes), "interval": [changes[2], changes[-3]]}


def compare(runners, count):
    launches, checks = [], {}
    for index, (order, sides) in enumerate(schedule(), 1):
        for side in sides:
            data = parse(runners[side](order), order, count)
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
            summary[name][label] = {
                key: paired(*[[trial[key] for trial in groups[side]] for side in SIDES])
                for key in groups["baseline"][0]
            }
        if summary[name]["primary"]["p95"]["interval"][0] > 0:
            regressions.append(name)
    return {"launches": launches, "warmup": WARMUP, "summary": summary, "regressions": regressions}


def parser(description):
    args = argparse.ArgumentParser(description=description)
    args.add_argument("baseline", type=Path)
    args.add_argument("candidate", type=Path)
    args.add_argument("output", type=Path, help="New directory for build logs and results.json")
    args.add_argument("--fail-on-regression", action="store_true",
                      help="Exit 1 for a positive lower bound on a primary p95 change")
    return args


def run(args, prepare, count, endpoints):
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
        result = compare(runners, count)
    result.update(hosts=hosts, endpoints=endpoints)
    (args.output / "results.json").write_text(json.dumps(result, allow_nan=False) + "\n")
    print("Warm p95 in ms             baseline candidate   paired change [96% interval]")
    for name, cases in result["summary"].items():
        for label, endpoint in zip(("primary", "secondary"), endpoints):
            item = cases[label]["p95"]
            low, high = item["interval"]
            print(f"{name:7} {endpoint:18} {item['baseline']:8.4f} {item['candidate']:8.4f} "
                  f"{item['delta']:+10.4f} [{low:+.4f}, {high:+.4f}]")
    if result["regressions"]:
        print("Possible p95 slowdown in", ", ".join(result["regressions"]))
        if args.fail_on_regression:
            raise SystemExit(1)
