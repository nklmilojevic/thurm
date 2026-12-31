import contextlib
import io
import json
import tempfile
import unittest
from collections import Counter
from pathlib import Path

import renderer_bench as bench


def fixture(order, duration=1.0):
    records = ["Unrelated XCTest output"]
    for case in order:
        records.append(f"THURM_CASE {case} 50x39 1170x1920 keys-40")
        for i in range(40):
            records.append(f"THURM_MS {case} {i} {duration} {duration + 1}")
    return "\n".join(records)


class ComparisonTests(unittest.TestCase):
    def test_matching_pairs_reverse_order_for_each_workload_order(self):
        launches = list(bench.schedule())
        self.assertEqual(len(launches), 12)
        self.assertEqual(len(set(launches)), 12)
        self.assertEqual(Counter(order for order, _ in launches),
                         {order: 2 for order in ("012", "021", "102", "120", "201", "210")})
        for _, sides in launches:
            self.assertCountEqual(sides, ("baseline", "candidate"))

    def test_second_block_reverses_the_workloads_and_the_build_order(self):
        block = list(bench.schedule())
        self.assertEqual(list(bench.schedule(24)), block + [
            (order, sides[::-1]) for order, sides in reversed(block)
        ])
        with self.assertRaises(ValueError):
            list(bench.schedule(13))

    def test_long_comparison_flags_a_change_that_is_uncertain_in_either_block(self):
        shifts = [-1.0] * 3 + [0.25] * 9
        for block in (shifts, shifts[::-1]):
            self.assertLess(bench.paired([0] * 12, block)["interval"][0], 0)
        values = iter(shifts + shifts[::-1])
        result = bench.compare({"baseline": lambda order: fixture(order, 2.0),
                                "candidate": lambda order: fixture(order, 2 + next(values))}, 40, pairs=24)
        self.assertEqual(len(result["launches"]), 48)
        self.assertEqual(result["summary"]["plain"]["primary"]["p95"]["interval"], [0.25, 0.25])
        self.assertCountEqual(result["regressions"], ["plain", "dollar", "symbol"])
        self.assertEqual(bench.paired([0] * 24, list(range(24)))["interval"], [6, 17])
        for a, b in [(24, 12), (12, 24), (18, 18)]:
            with self.assertRaises(ValueError):
                bench.paired([0] * a, [1] * b)

    def test_incomplete_reordered_and_nonfinite_results_are_rejected(self):
        valid = fixture("012")
        for invalid in ("", valid[:-20], valid + "\n" + valid, fixture("102"),
                        valid.replace("0 39 ", "0 38 "), valid.replace(" 1.0 ", " nan "),
                        valid.replace(" 1.0 ", " 0 "), valid.replace(" 2.0", " inf"),
                        valid.replace("50x39", "50x0"), valid.replace(" keys-40", ""),
                        valid.replace("keys-40", "keys-39"), valid.replace("keys-40", "a-b"),
                        valid.replace("keys-40", "-".join(["0" * 64] * 2))):
            with self.subTest(tail=invalid[-60:]), self.assertRaises(ValueError):
                bench.parse(invalid, "012", 40)

    def compare(self, candidate):
        return bench.compare({"baseline": fixture, "candidate": candidate}, 40)

    def test_rejects_mismatched_pixel_checks_or_geometry(self):
        def images(order, last):
            return fixture(order).replace("keys-40", "a" * 64 + "-" + last * 64)

        with self.assertRaisesRegex(ValueError, "Work differs"):
            bench.compare({"baseline": lambda order: images(order, "b"),
                           "candidate": lambda order: images(order, "c")}, 40)
        with self.assertRaisesRegex(ValueError, "Work differs"):
            self.compare(lambda order: fixture(order).replace("1170x1920", "80x100"))

    def test_ignores_warmup_but_keeps_first_and_slow_draws(self):
        def candidate(order):
            return fixture(order).replace(" 0 1.0 ", " 0 50.0 ").replace(" 31 1.0 ", " 31 99.0 ")

        result = self.compare(candidate)
        times = result["summary"]["plain"]["primary"]
        self.assertEqual(times["first"]["delta"], 49.0)
        self.assertEqual(times["p95"]["delta"], 0)
        self.assertEqual(times["p99"]["candidate"], 99.0)
        self.assertEqual(len(result["launches"]), 24)
        self.assertFalse(result["regressions"])

    def test_opening_includes_setup_and_uses_only_the_first_case_of_each_launch(self):
        def opening(order, setup, draw):
            text = fixture(order).replace("keys-40", "keys-40 90")
            return text.replace("keys-40 90", f"keys-40 {setup}", 1).replace(
                f"THURM_MS {order[0]} 0 1.0 2.0", f"THURM_MS {order[0]} 0 {draw} {draw + 1}"
            )

        report = bench.compare({"baseline": lambda order: opening(order, 1, 3),
                                "candidate": lambda order: opening(order, 2, 2)}, 40, include_setup=True)
        times = report["opening"]
        self.assertEqual(times["setup"]["delta"], 1)
        self.assertEqual(times["draw"]["delta"], -1)
        self.assertEqual(times["total"]["baseline"], 4)
        self.assertEqual(times["total"]["interval"], [0, 0])
        self.assertEqual(times["complete"]["candidate"], 5)
        self.assertFalse(report["regressions"])

    def test_requires_valid_setup_duration_when_enabled(self):
        for suffix in ("", " nan", " -1", " 0", " inf", " 1 2"):
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                bench.parse(fixture("012").replace("keys-40", "keys-40" + suffix), "012", 40,
                            include_setup=True)

    def test_paired_p95_and_its_interval(self):
        # Two outliers in each direction leave the middle eight pairs unchanged.
        shifts = iter([50, 100, -0.8, -0.7] + [0.25] * 8)
        result = self.compare(lambda order: fixture(order, 1 + next(shifts)))
        stats = result["summary"]["symbol"]["primary"]["p95"]
        self.assertEqual(stats["delta"], 0.25)
        self.assertEqual(stats["interval"], [0.25, 0.25])
        self.assertCountEqual(result["regressions"], ["plain", "dollar", "symbol"])

    def test_no_alert_for_speedup_or_mixed_outcome(self):
        self.assertFalse(self.compare(lambda order: fixture(order, 0.5))["regressions"])
        values = iter([0.75, 1.5] * 6)
        result = self.compare(lambda order: fixture(order, next(values)))
        self.assertEqual(result["summary"]["dollar"]["primary"]["p95"]["interval"], [-0.25, 0.5])
        self.assertFalse(result["regressions"])

    def test_archive_check_rejects_identical_contents_before_timing_only_when_requested(self):
        launches = []

        def prepare(repo, dest, log):
            def launch(order):
                launches.append(order)
                return fixture(order)
            return launch, {"fixture": "same", "archive": bench.sha256(repo / "core.a")}

        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            root = Path(tmp)
            for name in ("old", "new"):
                (root / name).mkdir()
                (root / name / "core.a").write_bytes(b"old")

            def run(output, *flags):
                args = bench.parser("Test").parse_args(
                    [str(root / name) for name in ("old", "new", output)] + list(flags)
                )
                bench.run(args, prepare, 40, ["start", "end"])

            with self.assertRaisesRegex(ValueError, "same Rust archive"):
                run("duplicate", "--require-archive-change")
            self.assertFalse(launches)
            run("shared")
            self.assertEqual(len(launches), 24)
            (root / "new" / "core.a").write_bytes(b"new")
            run("distinct", "--require-archive-change")
            self.assertEqual(len(launches), 48)

    def test_optional_failure_still_saves_all_evidence(self):
        def prepare(repo, dest, log):
            duration = 1.25 if dest.name == "candidate" else 1.0
            return lambda order: fixture(order, duration), {"fixture": "fixture"}

        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            for fail in (False, True):
                output = Path(tmp) / str(fail)
                args = bench.parser("Test").parse_args(
                    [tmp, tmp, str(output)] + (["--fail-on-regression"] if fail else [])
                )
                if fail:
                    with self.assertRaises(SystemExit) as raised:
                        bench.run(args, prepare, 40, ["start", "end"])
                    self.assertEqual(raised.exception.code, 1)
                else:
                    bench.run(args, prepare, 40, ["start", "end"])
                report = json.loads((output / "results.json").read_text())
                self.assertEqual(len(report["launches"]), 24)
                self.assertEqual(report["regressions"], ["plain", "dollar", "symbol"])


if __name__ == "__main__":
    unittest.main()
