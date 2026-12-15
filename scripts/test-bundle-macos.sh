#!/usr/bin/env bash
# Regression test for scripts/bundle-macos.sh: a bundle's KITT label must match its binary.
#
#   scripts/test-bundle-macos.sh
#
# Hermetic: runs the bundle script with --no-build against fake "binaries" in a temp directory
# (small shell scripts that do or do not contain a KITT marker string). Nothing is compiled and
# nothing touches target/ or dist/. macOS only, like the script under test.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bundle="$root/scripts/bundle-macos.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/kuboid-bundle-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT

failures=0
fail() {
    echo "FAIL: $*" >&2
    failures=$((failures + 1))
}

# make_binary <target-dir> <marker or empty>
make_binary() {
    mkdir -p "$1/release"
    printf '#!/bin/sh\n# %s\nexit 0\n' "$2" >"$1/release/kuboid"
    chmod +x "$1/release/kuboid"
}

# run <target-dir> <out-dir> [bundle options...]; captures output in $work/log
run() {
    local target_dir="$1" out="$2"
    shift 2
    env -u CODESIGN_IDENTITY NOTARY_KEYCHAIN_PROFILE="${notary:-}" CARGO_TARGET_DIR="$target_dir" \
        "$bundle" --no-build --out "$out" "$@" >"$work/log" 2>&1
}

expect_refused() {
    local name="$1" pattern="$2" out="$4"
    shift 2
    if run "$@"; then
        fail "$name: expected the script to refuse, but it succeeded"
    elif ! grep -q -- "$pattern" "$work/log"; then
        fail "$name: refused, but not for the expected reason: $(cat "$work/log")"
    elif [ -e "$out" ]; then
        fail "$name: refused, but left output behind in $out"
    else
        echo "ok: $name"
    fi
}

expect_bundled() {
    local name="$1" image_glob="$2" out="$4"
    shift 2
    if ! run "$@"; then
        fail "$name: $(cat "$work/log")"
    elif [ ! -x "$out/Kuboid.app/Contents/MacOS/kuboid" ]; then
        fail "$name: no app bundle in $out"
    elif ! compgen -G "$out/$image_glob" >/dev/null; then
        fail "$name: no image matching $image_glob in $out: $(ls "$out")"
    else
        echo "ok: $name"
    fi
}

make_binary "$work/plain" "nothing to see"
make_binary "$work/kitt-env" "KUBOID_KITT_ALLOW_LEVELS"
make_binary "$work/kitt-cli" "agent get-kubeconfig --cluster"

expect_refused "KITT binary (env marker) as a public bundle" "contains the KITT provider" \
    "$work/kitt-env" "$work/out1" --dmg
expect_refused "KITT binary (CLI marker) as a public bundle" "contains the KITT provider" \
    "$work/kitt-cli" "$work/out2" --dmg
expect_refused "public binary labelled --kitt" "does not contain the KITT provider" \
    "$work/plain" "$work/out3" --kitt --dmg

expect_bundled "public binary as a public bundle" "Kuboid-*.dmg" "$work/plain" "$work/out4" --dmg
if compgen -G "$work/out4/*-kitt.dmg" >/dev/null; then fail "public image carries the -kitt suffix"; fi
expect_bundled "KITT binary with --kitt" "Kuboid-*-kitt.dmg" "$work/kitt-env" "$work/out5" --kitt --dmg
if [ "$(find "$work/out5" -name '*.dmg' | wc -l | tr -d ' ')" != "1" ]; then
    fail "--kitt produced an image without the -kitt suffix: $(ls "$work/out5")"
fi

notary="some-profile" expect_refused "notarisation with an ad-hoc signature" "needs a Developer ID" \
    "$work/plain" "$work/out6" --dmg

[ "$failures" -eq 0 ] || {
    echo "$failures failure(s)" >&2
    exit 1
}
echo "all bundle-macos tests passed"
