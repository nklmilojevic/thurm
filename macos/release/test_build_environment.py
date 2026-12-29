"""Exercise build.sh through the first Swift product without installing anything."""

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
        header = self.root / "crates/thurm-ffi/include/thurm.h"
        header.parent.mkdir(parents=True)
        header.touch()
        out = self.root / "target/aarch64-apple-darwin/release"
        out.mkdir(parents=True)
        for name in ("libthurm_ffi.a", "thurmd", "thurm", "thurm-nvim"):
            (out / name).touch()

    def build(self, *args):
        result = subprocess.run(
            ["/bin/bash", "-c", HARNESS, "build", *args], cwd=self.root,
            env={"HOME": str(self.root), "TMPDIR": str(self.root), "THURM_VERSION": "1",
                 "SWIFTPM_BUILD_DIR": ".build", "PATH": "/fake/bin:/usr/bin:/bin", "SDKROOT": "/fake/sdk",
                 "CC": "fake-cc", "CXX": "fake-cxx", LINKER: "fake-linker"},
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 73, result.stdout + result.stderr)
        scratch = (self.root / "Thurm.path").read_text()
        self.assertEqual(scratch, (self.root / "query.path").read_text())
        return Path(scratch.strip())

    def test_install_toolchain(self):
        self.build("--install")
        for stage in ("cargo", "go", "swift"):
            lines = (self.root / f"{stage}.env").read_text().splitlines()
            env = dict(line.split("=", 1) for line in lines)
            with self.subTest(stage=stage):
                if stage == "swift":
                    self.assertNotIn("SWIFTPM_BUILD_DIR", env)
                self.assertEqual(env["SDKROOT"], str(self.root / "Xcode.sdk"))
                self.assertEqual(env["CC"], "/usr/bin/clang")
                self.assertEqual(env["CXX"], "/usr/bin/clang++")
                self.assertEqual(env[LINKER], "/usr/bin/clang")
                self.assertEqual(env["PATH"].split(":")[0], "/usr/bin")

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


if __name__ == "__main__":
    unittest.main()
