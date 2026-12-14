#!/usr/bin/env bash
# Extract App Intents metadata (Metadata.appintents/extract.actionsdata) for Thurm
# from the .swiftconstvalues emitted by `swift build --build-system swiftbuild -c release`.
#
#   macos/release/extract-appintents.sh <macos_dir> <bin_dir> <output_resources_dir>
set -euo pipefail

die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

[[ $# -eq 3 ]] || die "usage: $0 <macos_dir> <bin_dir> <output_resources_dir>"
MACOS_DIR="$1"
BIN_DIR="$2"
OUT_DIR="$3"
SWIFT_SCRATCH="${SWIFT_SCRATCH:-$MACOS_DIR/.build}"

[[ -d "$MACOS_DIR/Sources/Thurm" ]] || die "missing $MACOS_DIR/Sources/Thurm"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

find "$MACOS_DIR/Sources/Thurm" -name '*.swift' -type f | sort > "$WORK/sources.list"
[[ -s "$WORK/sources.list" ]] || die "no Swift sources found under $MACOS_DIR/Sources/Thurm"

# SwiftBuild intermediate directory names vary across Swift/Xcode releases:
#   - Swift 6.4+ / Xcode 27+: Release/Thurm-p.build (TARGET_TEMP_DIR_SUFFIX=-p)
#   - Swift 6.3  / Xcode 26:  Release/Thurm-product.build or Release/Thurm.build
# Check each candidate for non-empty .swiftconstvalues so an empty linker-only
# directory does not shadow the directory that holds compiled Swift intermediates.
INTERMEDIATES_RELEASE="$(dirname "$(dirname "$BIN_DIR")")/Intermediates.noindex/Thurm.build/Release"
: > "$WORK/constvals.list"
for target_dir in Thurm-p.build Thurm-product.build Thurm.build; do
    if [[ -d "$INTERMEDIATES_RELEASE/$target_dir" ]]; then
        find "$INTERMEDIATES_RELEASE/$target_dir" -name '*.swiftconstvalues' -type f \
            | sort > "$WORK/constvals.list"
        [[ -s "$WORK/constvals.list" ]] && break
    fi
done

if [[ ! -s "$WORK/constvals.list" && -d "$SWIFT_SCRATCH" ]]; then
    for target_dir in Thurm-p.build Thurm-product.build Thurm.build; do
        find "$SWIFT_SCRATCH" -path "*/Release/$target_dir/*.swiftconstvalues" -type f \
            | sort > "$WORK/constvals.list"
        [[ -s "$WORK/constvals.list" ]] && break
    done
fi

if [[ ! -s "$WORK/constvals.list" && -d "$INTERMEDIATES_RELEASE" ]]; then
    find "$INTERMEDIATES_RELEASE" -path "$INTERMEDIATES_RELEASE/Thurm-*.build/*" \
        ! -path '*/thurm-intelligence*' ! -path '*Intelligence*' ! -path '*Tests*' ! -path '*testable*' \
        -name '*.swiftconstvalues' -type f | sort > "$WORK/constvals.list"
fi

if [[ ! -s "$WORK/constvals.list" ]]; then
    if [[ -d "$SWIFT_SCRATCH" ]]; then
        found="$(find "$SWIFT_SCRATCH" -name '*.swiftconstvalues' -type f 2>/dev/null | sort | head -n 20 || true)"
        if [[ -n "$found" ]]; then
            printf 'Available .swiftconstvalues under %s:\n%s\n' "$SWIFT_SCRATCH" "$found" >&2
        fi
    fi
    die "no .swiftconstvalues found for App Intents metadata"
fi

SDK_PATH="$(xcrun --sdk macosx --show-sdk-path)"
TOOLCHAIN_DIR="$(cd "$(dirname "$(xcrun --find swiftc)")/../.." && pwd)"
XCODE_VER="$(xcodebuild -version 2>/dev/null | awk '/Build version/ { print $3 }' || true)"
[[ -n "$XCODE_VER" ]] || die "could not determine the Xcode build version from xcodebuild -version"

mkdir -p "$OUT_DIR"
xcrun appintentsmetadataprocessor \
    --output "$OUT_DIR" \
    --toolchain-dir "$TOOLCHAIN_DIR" \
    --module-name Thurm \
    --sdk-root "$SDK_PATH" \
    --xcode-version "$XCODE_VER" \
    --platform-family macOS \
    --deployment-target 14.0 \
    --target-triple arm64-apple-macosx14.0 \
    --source-file-list "$WORK/sources.list" \
    --swift-const-vals-list "$WORK/constvals.list" \
    --force

[[ -f "$OUT_DIR/Metadata.appintents/extract.actionsdata" ]] \
    || die "missing Metadata.appintents/extract.actionsdata in $OUT_DIR"
