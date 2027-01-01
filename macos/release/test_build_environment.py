"""Exercise build.sh through the first Swift product without installing anything."""

import hashlib
from pathlib import Path
import subprocess
import tempfile
import unittest

BUILD = Path(__file__).resolve().parents[1] / "build.sh"
LINKER = "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"

HARNESS = r"""
uname() { if [[ $1 == -s ]]; then echo Darwin; else echo arm64; fi; }
git() { echo 1; }
rustup() { echo aarch64-apple-darwin; }
cargo() { env > "$HOME/cargo.env"; }
go() { env > "$HOME/go.env"; }
xcrun() {
    case "$*" in
        *--show-sdk-path*) echo "$HOME/Xcode.sdk" ;;
        *--show-sdk-version*) echo 26.0 ;;
        *) return 1 ;;
    esac
}
swift() {
    local scratch="$PWD/.build" action
    while (($#)); do
        case "$1" in
            --scratch-path) shift; scratch=$1 ;;
            --show-bin-path) action=query ;;
            --product) action=$2 ;;
        esac
        shift
    done
    mkdir -p "$scratch/release"
    echo "$scratch" > "$HOME/$action.path"
    if [[ $action == query ]]; then
        echo "$scratch/release"
        return
    fi
    env > "$HOME/swift.env"
    return 73
}
source macos/build.sh "$@"
"""


class BuildEnvironmentTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.macos = self.root / "macos"
        (self.macos / "release").mkdir(parents=True)
        (self.macos / "build.sh").write_bytes(BUILD.read_bytes())
        (self.macos / "release/sign-identity.sh").write_text("resolve_sign_identity() { :; }\n")
        (self.root / "Xcode.sdk").mkdir()
        (self.root / "tailnet").mkdir()
        (self.root / "tailnet/go.mod").write_text("go 1.25.0\n")
        render = self.root / "crates/thurm-render"
        self.inputs = (
            self.root / "crates/thurm-ffi/include/thurm.h",
            render / "include/renderer.h",
            render / "src/pipelines/terminal.metal",
            render / "src/pipelines/cursor.metal",
        )
        for path in self.inputs:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(path.name)
        self.extra_header = render / "include/images.h"
        self.extra_header.touch()
        self.manifest = render / "Cargo.toml"
        self.manifest.write_text("[package]\n")
        self.source = render / "src/quads/grid.rs"
        self.source.parent.mkdir()
        self.source.write_text("struct Grid;\n")
        out = self.root / "target/aarch64-apple-darwin/release"
        out.mkdir(parents=True)
        self.stamp = out / "libthurm_ffi.a.header-sha256"
        for name in ("libthurm_ffi.a", "thurmd", "thurm", "thurm-nvim"):
            (out / name).touch()

    def run_build(self, *args, skip_rust=False, **env):
        return subprocess.run(
            ["/bin/bash", "-c", HARNESS, "build", *args], cwd=self.root,
            env={"HOME": str(self.root), "TMPDIR": str(self.root), "THURM_VERSION": "1",
                 "SWIFTPM_BUILD_DIR": ".build", "PATH": "/fake/bin:/usr/bin:/bin", "SDKROOT": "/fake/sdk",
                 "CC": "fake-cc", "CXX": "fake-cxx", LINKER: "fake-linker",
                 "SKIP_RUST": "1" if skip_rust else "", **env},
            capture_output=True, text=True,
        )

    def build(self, *args, **kwargs):
        result = self.run_build(*args, **kwargs)
        self.assertEqual(result.returncode, 73, result.stdout + result.stderr)
        scratch = (self.root / "Thurm.path").read_text()
        self.assertEqual(scratch, (self.root / "query.path").read_text())
        return Path(scratch.strip())

    def stage_env(self, stage):
        lines = (self.root / f"{stage}.env").read_text().splitlines()
        return dict(line.split("=", 1) for line in lines)

    def test_install_toolchain(self):
        self.build("--install")
        for stage in ("cargo", "go", "swift"):
            env = self.stage_env(stage)
            with self.subTest(stage=stage):
                if stage == "swift":
                    self.assertNotIn("SWIFTPM_BUILD_DIR", env)
                self.assertEqual(env["SDKROOT"], str(self.root / "Xcode.sdk"))
                self.assertEqual(env["CC"], "/usr/bin/clang")
                self.assertEqual(env["CXX"], "/usr/bin/clang++")
                self.assertEqual(env[LINKER], "/usr/bin/clang")
                self.assertEqual(env["PATH"].split(":")[0], "/usr/bin")

    def test_only_cargo_appends_macos_minimum_to_native_flags(self):
        minimum = "-mmacosx-version-min=14.0"
        for flags in ({}, {"CFLAGS": "-O2 -DC", "CXXFLAGS": "-O3 -DCXX"}):
            self.build(MACOSX_DEPLOYMENT_TARGET="27.3", **flags)
            for stage in ("cargo", "go", "swift"):
                env = self.stage_env(stage)
                self.assertNotIn("MACOSX_DEPLOYMENT_TARGET", env)
                for name in ("CFLAGS", "CXXFLAGS"):
                    with self.subTest(flags=flags, stage=stage, name=name):
                        expected = flags.get(name)
                        if stage == "cargo":
                            expected = f"{expected} {minimum}" if expected else minimum
                        self.assertEqual(env.get(name), expected)

    def test_install_uses_fresh_scratch_and_cleans_up_on_failure(self):
        existing = self.macos / ".build/keep"
        existing.parent.mkdir()
        existing.touch()
        first = self.build("--install")
        self.assertFalse(first.exists())
        second = self.build("--install")
        self.assertFalse(second.exists())
        self.assertNotEqual(first, second)
        self.assertTrue(existing.is_file())

    def test_default_reuses_build_directory(self):
        scratch = self.build()
        self.assertEqual(scratch, self.macos / ".build")
        self.assertTrue(scratch.is_dir())

    def test_skip_rust_reuses_matching_archive(self):
        scratch = self.build()
        (self.root / "cargo.env").unlink()
        self.assertEqual(self.build(skip_rust=True), scratch)
        self.assertFalse((self.root / "cargo.env").exists())

    def test_skip_rust_rejects_missing_stamp(self):
        result = self.run_build(skip_rust=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"missing {self.stamp}", result.stderr)
        self.assertIn("rebuild without SKIP_RUST", result.stderr)

    def test_skip_rust_rejects_changed_renderer_implementation(self):
        self.build()
        for path in (self.manifest, self.source, self.manifest.with_name("build.rs")):
            with self.subTest(path=path.name):
                original = path.read_bytes() if path.exists() else None
                path.write_bytes((original or b"") + b"\n")
                result = self.run_build(skip_rust=True)
                if original is None:
                    path.unlink()
                else:
                    path.write_bytes(original)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("stale", result.stderr)

    def test_skip_rust_rejects_stamp_without_macos_minimum(self):
        legacy = hashlib.sha256()
        for path in (self.inputs[0], self.extra_header, *self.inputs[1:]):
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            legacy.update(f"{digest}  {path.relative_to(self.root)}\n".encode())
        self.stamp.write_text(legacy.hexdigest() + "\n")
        result = self.run_build(skip_rust=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale", result.stderr)
        self.assertIn("rebuild without SKIP_RUST", result.stderr)

    def test_skip_rust_rejects_changed_headers_and_shaders(self):
        self.build()
        for path in (*self.inputs, self.extra_header):
            with self.subTest(path=path.name):
                original = path.read_bytes()
                path.write_bytes(original + b"\n")
                result = self.run_build(skip_rust=True)
                path.write_bytes(original)
                self.assertEqual(result.returncode, 1)
                self.assertIn("stale", result.stderr)
                self.assertIn("rebuild without SKIP_RUST", result.stderr)

    def test_missing_required_inputs_block_build_and_reuse(self):
        for path in self.inputs:
            self.build()
            original = path.read_bytes()
            path.unlink()
            for skip_rust in (True, False):
                with self.subTest(path=path.name, skip_rust=skip_rust):
                    result = self.run_build(skip_rust=skip_rust)
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(path.name, result.stderr)
            path.write_bytes(original)

    def test_skip_rust_rejects_removed_empty_renderer_header(self):
        self.build()
        self.extra_header.unlink()
        result = self.run_build(skip_rust=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("stale", result.stderr)


if __name__ == "__main__":
    unittest.main()
