"""Tests for release/sign-identity.sh: python3 -m unittest discover -s macos/release"""

import os
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
MACOS_DIR = os.path.dirname(HERE)
HELPER = os.path.join(HERE, "sign-identity.sh")

SHA_DEV_ID_1 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
SHA_DEV_ID_2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
SHA_APPLE_DEV_1 = "1111111111111111111111111111111111111111"
SHA_APPLE_DEV_2 = "2222222222222222222222222222222222222222"
SHA_DIST = "3333333333333333333333333333333333333333"
SHA_SELF = "4444444444444444444444444444444444444444"

DEV_ID_1 = "Developer ID Application: Example Org (TEAM000001)"
DEV_ID_2 = "Developer ID Application: Other Org (TEAM000002)"
APPLE_DEV_1 = "Apple Development: Example Dev (TEAM000001)"
APPLE_DEV_2 = "Apple Development: Second Dev (TEAM000002)"
APPLE_DIST = "Apple Distribution: Example Org (TEAM000001)"
SELF_SIGNED = "Local Self-Signed Cert"

SECURITY_STUB = """#!/usr/bin/env bash
echo "$*" >> "$FIXTURES/security_calls"
if [[ -f "$FIXTURES/security_rc" ]]; then
    rc="$(cat "$FIXTURES/security_rc")"
else
    rc=0
fi
if [[ -f "$FIXTURES/security_out" ]]; then
    cat "$FIXTURES/security_out"
fi
exit "$rc"
"""

HARNESS = """set -euo pipefail
source "$1"
resolve_sign_identity "$2" "$3"
printf '%s\\0%s\\0%s\\0%s' "$SIGN_IDENTITY" "$SIGN_IDENTITY_LABEL" "$SIGN_IDENTITY_SOURCE" "$SIGN_IDENTITY_NOTE"
"""


def identity_output(entries):
    lines = []
    for idx, entry in enumerate(entries, start=1):
        if len(entry) == 2:
            sha, name = entry
            lines.append(f'  {idx}) {sha} "{name}"')
        else:
            sha, name, suffix = entry
            lines.append(f'  {idx}) {sha} "{name}" {suffix}')
    lines.append(f"     {len(entries)} valid identities found")
    return "\n".join(lines) + "\n"


class SignIdentityTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.bin_dir = os.path.join(self.dir, "bin")
        os.mkdir(self.bin_dir)
        sec_path = os.path.join(self.bin_dir, "security")
        with open(sec_path, "w", encoding="utf-8") as f:
            f.write(SECURITY_STUB)
        os.chmod(sec_path, 0o755)
        self.sign_file = os.path.join(self.dir, ".sign-identity")

    def tearDown(self):
        self.tmp.cleanup()

    def run_resolve(
        self,
        *,
        identities="",
        security_rc=0,
        env_identity=None,
        sign_file_text=None,
        distribution=0,
        extra_env=None,
        bash_bin="bash",
    ):
        with open(os.path.join(self.dir, "security_out"), "w", encoding="utf-8") as f:
            f.write(identities)
        with open(os.path.join(self.dir, "security_rc"), "w", encoding="utf-8") as f:
            f.write(str(security_rc))
        calls_path = os.path.join(self.dir, "security_calls")
        if os.path.exists(calls_path):
            os.remove(calls_path)

        if sign_file_text is not None:
            with open(self.sign_file, "wb") as f:
                f.write(sign_file_text if isinstance(sign_file_text, bytes) else sign_file_text.encode("utf-8"))
        elif os.path.exists(self.sign_file):
            os.remove(self.sign_file)

        env = dict(os.environ)
        for key in ("THURM_SIGN_IDENTITY", "CI", "GITHUB_ACTIONS"):
            env.pop(key, None)
        if env_identity is not None:
            env["THURM_SIGN_IDENTITY"] = env_identity
        if extra_env:
            env.update(extra_env)
        env["FIXTURES"] = self.dir
        env["PATH"] = self.bin_dir + os.pathsep + env.get("PATH", "")

        proc = subprocess.run(
            [bash_bin, "-c", HARNESS, "_", HELPER, self.sign_file, str(distribution)],
            env=env,
            capture_output=True,
        )
        calls = []
        if os.path.exists(calls_path):
            with open(calls_path, encoding="utf-8") as f:
                calls = [line.strip() for line in f if line.strip()]

        parsed = None
        if proc.returncode == 0:
            parts = proc.stdout.decode("utf-8").split("\0")
            self.assertEqual(len(parts), 4, f"unexpected output: {parts!r}")
            parsed = {
                "identity": parts[0],
                "label": parts[1],
                "source": parts[2],
                "note": parts[3],
            }
        return proc.returncode, parsed, proc.stderr.decode("utf-8"), calls

    def test_auto_detects_single_apple_development(self):
        rc, res, err, calls = self.run_resolve(
            identities=identity_output([(SHA_APPLE_DEV_1.lower(), APPLE_DEV_1)])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], SHA_APPLE_DEV_1)
        self.assertEqual(res["label"], APPLE_DEV_1)
        self.assertEqual(res["source"], "auto")
        self.assertEqual(calls, ["find-identity -v -p codesigning"])

    def test_auto_prefers_developer_id_over_apple_development(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([
                (SHA_APPLE_DEV_1, APPLE_DEV_1),
                (SHA_DEV_ID_1, DEV_ID_1),
                (SHA_DIST, APPLE_DIST),
                (SHA_SELF, SELF_SIGNED),
            ])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], SHA_DEV_ID_1)
        self.assertEqual(res["label"], DEV_ID_1)
        self.assertEqual(res["source"], "auto")

    def test_auto_deduplicates_identical_sha1_entries(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([
                (SHA_APPLE_DEV_1, APPLE_DEV_1),
                (SHA_APPLE_DEV_1.lower(), APPLE_DEV_1),
            ])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], SHA_APPLE_DEV_1)
        self.assertEqual(res["source"], "auto")

    def test_auto_ignores_unrelated_and_cssmerr_certs(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([
                (SHA_DIST, APPLE_DIST),
                (SHA_SELF, SELF_SIGNED),
                (SHA_DEV_ID_1, DEV_ID_1, "(CSSMERR_TP_CERT_REVOKED)"),
                (SHA_APPLE_DEV_1, APPLE_DEV_1, "(CSSMERR_TP_NOT_TRUSTED)"),
            ])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], "")
        self.assertEqual(res["source"], "adhoc")
        self.assertIn("no Developer ID Application or Apple Development", res["note"])

    def test_auto_ambiguous_developer_id_falls_back_to_adhoc(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([
                (SHA_DEV_ID_1, DEV_ID_1),
                (SHA_DEV_ID_2, DEV_ID_2),
                (SHA_APPLE_DEV_1, APPLE_DEV_1),
            ])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], "")
        self.assertEqual(res["source"], "adhoc")
        self.assertIn("found 2 Developer ID Application identities", res["note"])

    def test_auto_ambiguous_apple_development_falls_back_to_adhoc(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([
                (SHA_APPLE_DEV_1, APPLE_DEV_1),
                (SHA_APPLE_DEV_2, APPLE_DEV_2),
            ])
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], "")
        self.assertEqual(res["source"], "adhoc")
        self.assertIn("found 2 Apple Development identities", res["note"])

    def test_ci_skips_auto_detection(self):
        for env_pair in ({"CI": "true"}, {"CI": "1"}, {"GITHUB_ACTIONS": "true"}):
            rc, res, err, calls = self.run_resolve(
                identities=identity_output([(SHA_APPLE_DEV_1, APPLE_DEV_1)]),
                extra_env=env_pair,
            )
            self.assertEqual(rc, 0, err)
            self.assertEqual(res["identity"], "")
            self.assertEqual(res["source"], "adhoc")
            self.assertEqual(calls, [], f"expected security not called for {env_pair}")

        for env_pair in ({"CI": "false"}, {"CI": "0"}, {"CI": "FALSE"}):
            rc, res, err, _ = self.run_resolve(
                identities=identity_output([(SHA_APPLE_DEV_1, APPLE_DEV_1)]),
                extra_env=env_pair,
            )
            self.assertEqual(rc, 0, err)
            self.assertEqual(res["identity"], SHA_APPLE_DEV_1)
            self.assertEqual(res["source"], "auto")

    def test_env_overrides_file_and_auto_detect(self):
        rc, res, err, calls = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            sign_file_text=f"{APPLE_DEV_1}\n",
            env_identity=f"  {SELF_SIGNED}  ",
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], SELF_SIGNED)
        self.assertEqual(res["label"], SELF_SIGNED)
        self.assertEqual(res["source"], "env")
        self.assertEqual(calls, [])

    def test_env_dash_forces_adhoc_over_file_and_auto_detect(self):
        rc, res, err, calls = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            sign_file_text=f"{APPLE_DEV_1}\n",
            env_identity=" - ",
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], "")
        self.assertEqual(res["source"], "adhoc")
        self.assertIn("THURM_SIGN_IDENTITY=-", res["note"])
        self.assertEqual(calls, [])

    def test_sign_file_skips_comments_trims_crlf_and_handles_no_trailing_newline(self):
        rc, res, err, calls = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            sign_file_text=b"\r\n  # Comment line\r\n  " + APPLE_DEV_1.encode("utf-8") + b"  ",
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], APPLE_DEV_1)
        self.assertEqual(res["source"], "file")
        self.assertEqual(calls, [])

    def test_sign_file_dash_forces_adhoc(self):
        rc, res, err, calls = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            sign_file_text="# opt out\n-\n",
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], "")
        self.assertEqual(res["source"], "adhoc")
        self.assertEqual(calls, [])

    def test_sign_file_comments_only_falls_through_to_auto(self):
        rc, res, err, _ = self.run_resolve(
            identities=identity_output([(SHA_APPLE_DEV_1, APPLE_DEV_1)]),
            sign_file_text="# just a comment\n   \n",
        )
        self.assertEqual(rc, 0, err)
        self.assertEqual(res["identity"], SHA_APPLE_DEV_1)
        self.assertEqual(res["source"], "auto")

    def test_rejects_leading_dash_option_values(self):
        for kwargs in (
            {"env_identity": "--force"},
            {"sign_file_text": "-e foo\n"},
        ):
            rc, _, err, _ = self.run_resolve(
                identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
                **kwargs,
            )
            self.assertNotEqual(rc, 0)
            self.assertIn("Invalid", err)

    def test_distribution_never_auto_detects(self):
        rc, _, err, calls = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            distribution=1,
        )
        self.assertNotEqual(rc, 0)
        self.assertIn("Developer ID Application", err)
        self.assertEqual(calls, [])

    def test_distribution_rejects_dash(self):
        rc, _, err, _ = self.run_resolve(
            identities=identity_output([(SHA_DEV_ID_1, DEV_ID_1)]),
            env_identity="-",
            distribution=1,
        )
        self.assertNotEqual(rc, 0)
        self.assertIn("Developer ID Application", err)

    def test_distribution_accepts_exact_cn_sha1_and_file(self):
        identities = identity_output([
            (SHA_DEV_ID_1, DEV_ID_1),
            (SHA_DEV_ID_1, DEV_ID_1),  # duplicate keychain entry
            (SHA_APPLE_DEV_1, APPLE_DEV_1),
        ])
        for kwargs in (
            {"env_identity": DEV_ID_1},
            {"env_identity": SHA_DEV_ID_1.lower()},
            {"sign_file_text": f"# release cert\n{DEV_ID_1}\n"},
        ):
            rc, res, err, _ = self.run_resolve(
                identities=identities,
                distribution=1,
                **kwargs,
            )
            self.assertEqual(rc, 0, err)
            self.assertEqual(res["identity"], SHA_DEV_ID_1)
            self.assertEqual(res["label"], DEV_ID_1)

    def test_distribution_rejects_apple_dev_revoked_ambiguous_and_metachars(self):
        identities = identity_output([
            (SHA_DEV_ID_1, DEV_ID_1),
            (SHA_DEV_ID_2, DEV_ID_2, "(CSSMERR_TP_CERT_REVOKED)"),
            (SHA_APPLE_DEV_1, APPLE_DEV_1),
        ])
        for bad in (
            APPLE_DEV_1,
            SHA_APPLE_DEV_1,
            DEV_ID_2,
            SHA_DEV_ID_2,
            "TEAM000001",  # matches both DEV_ID_1 and APPLE_DEV_1
            "*",
            ".*",
            "1)",
            "-e",
        ):
            rc, _, _, _ = self.run_resolve(
                identities=identities,
                env_identity=bad,
                distribution=1,
            )
            self.assertNotEqual(rc, 0, f"expected distribution to reject {bad!r}")

    def test_distribution_fails_closed_when_security_errors(self):
        rc, _, err, _ = self.run_resolve(
            identities="",
            security_rc=1,
            env_identity=DEV_ID_1,
            distribution=1,
        )
        self.assertNotEqual(rc, 0)
        self.assertIn("Developer ID Application", err)

    def test_build_sh_and_package_dmg_wire_shared_helper(self):
        for script_name in ("build.sh", "package-dmg.sh"):
            with open(os.path.join(MACOS_DIR, script_name), encoding="utf-8") as f:
                text = f.read()
            self.assertIn('source "$HERE/release/sign-identity.sh"', text)
            self.assertIn("resolve_sign_identity", text)

        # Verify build.sh --distribution fails closed before doing any build work
        # (use THURM_SIGN_IDENTITY=- so any local macos/.sign-identity cannot interfere).
        env = dict(os.environ)
        env["THURM_SIGN_IDENTITY"] = "-"
        env["FIXTURES"] = self.dir
        env["PATH"] = self.bin_dir + os.pathsep + env.get("PATH", "")
        with open(os.path.join(self.dir, "security_out"), "w", encoding="utf-8") as f:
            f.write(identity_output([(SHA_DEV_ID_1, DEV_ID_1)]))
        proc = subprocess.run(
            ["bash", os.path.join(MACOS_DIR, "build.sh"), "--distribution"],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Developer ID Application", proc.stderr)


if __name__ == "__main__":
    unittest.main()
