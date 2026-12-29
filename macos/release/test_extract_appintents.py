"""Tests for release/extract-appintents.sh: python3 -m unittest discover -s macos/release"""

import os
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "extract-appintents.sh")

XCRUN_STUB = """#!/usr/bin/env bash
case "$1" in
    --sdk)
        echo "/FakeSDK.sdk"
        ;;
    --find)
        echo "$FIXTURES/toolchain/usr/bin/swiftc"
        ;;
    appintentsmetadataprocessor)
        shift
        out=""
        constvals=""
        sources=""
        while [[ $# -gt 0 ]]; do
            case "$1" in
                --output) out="$2"; shift 2 ;;
                --swift-const-vals-list) constvals="$2"; shift 2 ;;
                --source-file-list) sources="$2"; shift 2 ;;
                *) shift ;;
            esac
        done
        cp "$constvals" "$FIXTURES/seen_constvals.list"
        cp "$sources" "$FIXTURES/seen_sources.list"
        if [[ "${FAIL_METADATA:-0}" == "0" ]]; then
            mkdir -p "$out/Metadata.appintents"
            printf '{}' > "$out/Metadata.appintents/extract.actionsdata"
        fi
        ;;
    *)
        echo "unexpected xcrun args: $*" >&2
        exit 1
        ;;
esac
"""

XCODEBUILD_STUB = """#!/usr/bin/env bash
echo "Xcode 26.6"
echo "Build version 26F123"
"""


class ExtractAppIntentsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.bin_dir = os.path.join(self.dir, "bin")
        os.mkdir(self.bin_dir)
        os.makedirs(os.path.join(self.dir, "toolchain", "usr", "bin"))

        for name, body in (("xcrun", XCRUN_STUB), ("xcodebuild", XCODEBUILD_STUB)):
            path = os.path.join(self.bin_dir, name)
            with open(path, "w", encoding="utf-8") as f:
                f.write(body)
            os.chmod(path, 0o755)

        self.macos_dir = os.path.join(self.dir, "macos")
        os.makedirs(os.path.join(self.macos_dir, "Sources", "Thurm"))
        with open(os.path.join(self.macos_dir, "Sources", "Thurm", "AppIntents.swift"), "w", encoding="utf-8") as f:
            f.write("// intent\n")
        self.out_dir = os.path.join(self.dir, "out-resources")

    def tearDown(self):
        self.tmp.cleanup()

    def touch(self, rel_path):
        full = os.path.join(self.macos_dir, rel_path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", encoding="utf-8") as f:
            f.write("[]\n")
        return full

    def run_extract(self, bin_dir_rel, *, extra_env=None):
        bin_dir = os.path.join(self.macos_dir, bin_dir_rel)
        os.makedirs(bin_dir, exist_ok=True)
        env = dict(os.environ)
        env["FIXTURES"] = self.dir
        env["PATH"] = self.bin_dir + os.pathsep + env.get("PATH", "")
        if extra_env:
            env.update(extra_env)
        proc = subprocess.run(
            ["bash", SCRIPT, self.macos_dir, bin_dir, self.out_dir],
            env=env,
            capture_output=True,
            text=True,
        )
        constvals = []
        seen_path = os.path.join(self.dir, "seen_constvals.list")
        if os.path.exists(seen_path):
            with open(seen_path, encoding="utf-8") as f:
                constvals = [line.strip() for line in f if line.strip()]
        return proc, constvals

    def test_install_fallback_ignores_stale_package_metadata(self):
        self.touch(".build/Release/Thurm-p.build/stale.swiftconstvalues")
        expected = self.touch("install scratch/Release/Thurm.build/current.swiftconstvalues")
        proc, constvals = self.run_extract(
            "install scratch/out/Products/Release",
            extra_env={"SWIFT_SCRATCH": os.path.join(self.macos_dir, "install scratch")},
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(constvals, [expected])

    def test_swift_6_4_thurm_p_build_layout(self):
        expected = self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/Thurm-p.build/Objects-normal/arm64/Thurm-primary.swiftconstvalues")
        # Decoys that must be ignored
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/thurm-intelligence-p.build/Objects-normal/arm64/thurm-intelligence-primary.swiftconstvalues")
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Debug/Thurm-p.build/Objects-normal/arm64/AppIntents.swiftconstvalues")

        proc, constvals = self.run_extract(".build/out/Products/Release")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(constvals, [expected])
        self.assertTrue(os.path.isfile(os.path.join(self.out_dir, "Metadata.appintents", "extract.actionsdata")))

    def test_swift_6_3_empty_product_dir_falls_through_to_thurm_build(self):
        # Xcode 26.6 / Swift 6.3.3: Thurm-product.build exists for linking, while
        # compiled Swift intermediates live in Thurm.build.
        os.makedirs(os.path.join(self.macos_dir, ".build/out/Intermediates.noindex/Thurm.build/Release/Thurm-product.build"))
        expected = self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/Thurm.build/Objects-normal/arm64/Thurm-primary.swiftconstvalues")
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/ThurmIntelligence.build/Objects-normal/arm64/ThurmIntelligence.swiftconstvalues")

        proc, constvals = self.run_extract(".build/out/Products/Release")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(constvals, [expected])

    def test_swift_6_3_thurm_product_build_layout(self):
        expected = self.touch(".build/arm64-apple-macosx/out/Intermediates.noindex/Thurm.build/Release/Thurm-product.build/Objects-normal/arm64/AppIntents.swiftconstvalues")
        proc, constvals = self.run_extract(".build/arm64-apple-macosx/out/Products/Release")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(constvals, [expected])

    def test_ignores_intelligence_tests_and_debug_only_constvalues(self):
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/thurm-intelligence-p.build/Objects-normal/arm64/thurm-intelligence-primary.swiftconstvalues")
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/Thurm_ThurmTests-b.build/Objects-normal/arm64/test.swiftconstvalues")
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Debug/Thurm.build/Objects-normal/arm64/AppIntents.swiftconstvalues")

        proc, _ = self.run_extract(".build/out/Products/Release")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("no .swiftconstvalues found", proc.stderr)
        # Diagnostics list available .swiftconstvalues to aid CI debugging.
        self.assertIn("Available .swiftconstvalues", proc.stderr)

    def test_fails_when_extract_actionsdata_missing(self):
        self.touch(".build/out/Intermediates.noindex/Thurm.build/Release/Thurm-p.build/Objects-normal/arm64/Thurm-primary.swiftconstvalues")
        proc, _ = self.run_extract(".build/out/Products/Release", extra_env={"FAIL_METADATA": "1"})
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("missing Metadata.appintents/extract.actionsdata", proc.stderr)


if __name__ == "__main__":
    unittest.main()
