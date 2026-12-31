"""Compare typing in two trusted Thurm checkouts with prebuilt release archives."""
import os
import shutil
import subprocess
from pathlib import Path

import renderer_bench as bench

COUNT = 420
FIXTURE = Path(__file__).with_name("TypingRows.swift")


def prepare(repo, dest, log):
    lib = repo / "target/aarch64-apple-darwin/release"
    archive = (lib / "libthurm_ffi.a").resolve(strict=True)

    # Build only the common fixture. The two checkouts can have different tests,
    # and some regular tests require DEBUG-only application code.
    mac = dest / "macos"
    for path in ("macos/Sources", "macos/Resources", "macos/Tests/ThurmTests/Resources",
                 "crates/thurm-ffi/include", "crates/thurm-render/include"):
        if (repo / path).exists():
            shutil.copytree(repo / path, dest / path)
    shutil.copyfile(repo / "macos/Package.swift", mac / "Package.swift")
    shutil.copyfile(FIXTURE, mac / "Tests/ThurmTests" / FIXTURE.name)
    env = dict(os.environ, THURM_LIB_DIR=str(lib))
    for key in ("LD", "CC", "CXX", "AR", "THURM_ROW_ORDER"):
        env.pop(key, None)
    with log.open("wb") as output:
        subprocess.run([
            "swift", "test", "--build-system", "swiftbuild", "-c", "release",
            "--filter", "TypingRows/testTyping", "-Xswiftc", "-enable-testing",
            "--scratch-path", str(dest / "build"),
        ], cwd=mac, env=env, stdout=output, stderr=subprocess.STDOUT, check=True, timeout=900)

    [suite] = (dest / "build").glob("**/Products/Release/ThurmTests.xctest")
    binary = suite / "Contents/MacOS/ThurmTests"
    xctest = subprocess.check_output(["xcrun", "--find", "xctest"], text=True).strip()
    env.update(MTL_DEBUG_LAYER="0", DYLD_FRAMEWORK_PATH=str(suite.parent),
               DYLD_LIBRARY_PATH=str(suite.parent), THURM_ROW_COUNT=str(COUNT))

    def launch(order):
        print(f"{dest.name} {order}", flush=True)
        run = subprocess.run(
            [xctest, "-XCTest", "ThurmTests.TypingRows/testTyping", str(suite)],
            cwd=mac, env=dict(env, THURM_ROW_ORDER=order), check=False, text=True, capture_output=True,
            timeout=120,
        )
        output = run.stdout + "\n" + run.stderr
        if (run.returncode or "Executed 1 test, with 0 failures" not in output or
                "Metal API Validation Enabled" in output):
            raise RuntimeError(output[-3000:])
        return run.stdout

    return launch, {"binary": bench.sha256(binary), "archive": bench.sha256(archive),
                    "fixture": bench.sha256(FIXTURE)}


if __name__ == "__main__":
    bench.run(bench.parser(__doc__).parse_args(), prepare, COUNT, ["draw return", "command complete"],
              include_setup=True)
