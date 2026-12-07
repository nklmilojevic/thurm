#!/usr/bin/env python3
"""List the tests that only passed on a retry, from a nextest JUnit report.

Writes them to the GitHub run summary and as warning annotations. Always exits 0: the test step
decides whether the run fails.
"""

import os
import sys
import xml.etree.ElementTree as ET


def flaky_tests(report):
    tests = set()
    for suite in ET.parse(report).getroot().iter("testsuite"):
        for case in suite.iter("testcase"):
            if case.find("flakyFailure") is not None or case.find("flakyError") is not None:
                tests.add(f"{suite.get('name')} {case.get('name')}")
    return sorted(tests)


def main():
    report = sys.argv[1]
    if not os.path.exists(report):
        print(f"no report at {report}")
        return
    tests = flaky_tests(report)
    if not tests:
        print("no flaky tests")
        return
    for test in tests:
        print(f"::warning title=Flaky test::{test} passed only on a retry")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as out:
            out.write("### Flaky tests (passed only on a retry)\n\n")
            out.writelines(f"- `{test}`\n" for test in tests)


if __name__ == "__main__":
    main()
