#!/usr/bin/env bash
# Builds Kuboid and assembles dist/Kuboid.app (optionally a .dmg) for macOS.
#
#   scripts/bundle-macos.sh [options] [-- <extra cargo build args>]
#
#   --kitt               build with the Atlassian-only KITT provider (never for public artifacts)
#   --target <triple>    aarch64-apple-darwin or x86_64-apple-darwin (default: the host)
#   --dmg                also create dist/Kuboid-<version>-<arch>.dmg
#   --debug              bundle a dev-profile build instead of a release build
#   --no-build           skip cargo and bundle the binary that is already in the target directory
#                        (refused when that binary's KITT state disagrees with --kitt)
#   --shaders <mode>     auto (default) | runtime | precompiled; see "Shaders" below
#   --out <dir>          output directory (default: <repo>/dist)
#   -h, --help           show this help
#
# Environment:
#   CODESIGN_IDENTITY    signing identity (default "-": ad-hoc, enough to launch locally). Any
#                        other value is treated as a Developer ID: the app is signed with the
#                        hardened runtime and a secure timestamp, and the .dmg is signed too.
#                        That alone does NOT satisfy Gatekeeper for a downloaded app: the image
#                        must also be notarised (next variable).
#   NOTARY_KEYCHAIN_PROFILE
#                        `xcrun notarytool store-credentials` profile name. When set (needs --dmg
#                        and a Developer ID in CODESIGN_IDENTITY) the .dmg is submitted to Apple's
#                        notary service and the ticket is stapled to it.
#   CARGO_TARGET_DIR     honoured when locating the built binary
#
# The Developer ID and notarisation paths have never been exercised (no identity was available);
# only ad-hoc signing is verified.
#
# KITT: the `-kitt` suffix on the .dmg and the "kitt" tag in the log are derived from --kitt, so the
# script checks the binary it is about to package (freshly built or --no-build) for strings that
# only the kuboid-kitt crate contributes, and refuses to continue when the two disagree. A public
# bundle can therefore never contain the KITT provider, whatever was last built into target/.
#
# Shaders: GPUI either compiles its Metal shaders at build time (needs the `metal` compiler, which
# ships with full Xcode but not with the Command Line Tools) or embeds the source and compiles it
# each time a window is created. The `kuboid` crate's default `runtime-shaders` feature selects the
# latter so that a plain `cargo build` works everywhere. `precompiled` leaves that feature out;
# `auto` does so only when `metal` is available and the crate has that feature. The crate's
# defaults are `runtime-shaders` and `kitt`, so the build always passes --no-default-features and
# names the features this bundle wants.
set -euo pipefail

readonly BUNDLE_ID="com.jacksonrakena.kuboid"
readonly APP_NAME="Kuboid"
readonly BIN_NAME="kuboid"
readonly MIN_MACOS="12.0"

die() {
    echo "bundle-macos: $*" >&2
    exit 1
}

usage() {
    # Prints the header comment of this file, minus the shebang.
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
}

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
kitt=false
dmg=false
build=true
profile="release"
shaders="auto"
target=""
out="$root/dist"
cargo_args=()

while [ $# -gt 0 ]; do
    case "$1" in
        --kitt) kitt=true ;;
        --dmg) dmg=true ;;
        --debug) profile="debug" ;;
        --no-build) build=false ;;
        --target)
            [ $# -ge 2 ] || die "--target needs a value"
            target="$2"
            shift
            ;;
        --shaders)
            [ $# -ge 2 ] || die "--shaders needs a value"
            shaders="$2"
            shift
            ;;
        --out)
            [ $# -ge 2 ] || die "--out needs a value"
            out="$2"
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        --)
            shift
            cargo_args=("$@")
            break
            ;;
        *) die "unknown option: $1 (try --help)" ;;
    esac
    shift
done

[ "$(uname -s)" = "Darwin" ] || die "this script only runs on macOS"

case "${target:-$(uname -m)}" in
    aarch64-apple-darwin | arm64 | aarch64) arch="aarch64" ;;
    x86_64-apple-darwin | x86_64) arch="x86_64" ;;
    *) die "unsupported target: ${target:-$(uname -m)}" ;;
esac

# The version is the single `version = "…"` under [workspace.package].
version="$(awk '
    /^\[/ { in_section = ($0 == "[workspace.package]") }
    in_section && /^version[[:space:]]*=/ { gsub(/[^0-9A-Za-z.+-]/, "", $3); print $3; exit }
' "$root/Cargo.toml")"
[ -n "$version" ] || die "could not read the version from $root/Cargo.toml"

# Strings that end up in the binary only when the kuboid-kitt crate is linked in: the name of its
# policy environment variable (kuboid_kitt::policy::ALLOW_LEVELS_ENV) and the `atlas kitt agent`
# subcommand it runs. Either one marks the binary as a KITT build. If kuboid-kitt ever renames
# both, `--kitt` builds fail the check below, which is the cue to update this list.
readonly KITT_MARKERS=("KUBOID_KITT_ALLOW_LEVELS" "get-kubeconfig")

binary_has_kitt() {
    local marker
    for marker in "${KITT_MARKERS[@]}"; do
        if LC_ALL=C grep -aqF -e "$marker" "$1"; then return 0; fi
    done
    return 1
}

has_metal() {
    xcrun -sdk macosx metal --version >/dev/null 2>&1
}

has_runtime_shaders_feature() {
    grep -Eq '^runtime-shaders[[:space:]]*=' "$root/crates/kuboid/Cargo.toml"
}

case "$shaders" in
    auto)
        if has_runtime_shaders_feature && has_metal; then shaders="precompiled"; else shaders="runtime"; fi
        ;;
    runtime) ;;
    precompiled)
        has_runtime_shaders_feature || die "crates/kuboid has no runtime-shaders feature to turn off"
        has_metal || die "the metal compiler is missing (install Xcode, or: xcodebuild -downloadComponent MetalToolchain)"
        ;;
    *) die "--shaders must be auto, runtime or precompiled" ;;
esac

target_dir="${CARGO_TARGET_DIR:-$root/target}"
binary="$target_dir/${target:+$target/}$profile/$BIN_NAME"

if $build; then
    cmd=(cargo build --manifest-path "$root/Cargo.toml" -p kuboid)
    [ "$profile" = "release" ] && cmd+=(--release)
    [ -n "$target" ] && cmd+=(--target "$target")
    # Default features are runtime-shaders + kitt; name exactly the ones this bundle wants.
    features=()
    [ "$shaders" = "precompiled" ] || features+=(runtime-shaders)
    $kitt && features+=(kitt)
    cmd+=(--no-default-features)
    [ ${#features[@]} -gt 0 ] && cmd+=(--features "$(IFS=,; echo "${features[*]}")")
    # "${a[@]+…}" keeps an empty array from tripping `set -u` on the bash 3.2 that macOS ships.
    cmd+=(${cargo_args[@]+"${cargo_args[@]}"})
    echo "bundle-macos: ${cmd[*]} (shaders: $shaders)"
    # Keep the binary's deployment target in step with LSMinimumSystemVersion.
    MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-$MIN_MACOS}" "${cmd[@]}"
fi
[ -x "$binary" ] || die "no binary at $binary (build first, or drop --no-build)"

# Checked for fresh builds too: extra cargo args (`-- --features kitt`) could otherwise slip the
# provider into a bundle that is labelled public.
if binary_has_kitt "$binary"; then
    $kitt || die "$binary contains the KITT provider but --kitt was not given; refusing to package it as a public bundle (pass --kitt, or rebuild without the kitt feature)"
else
    ! $kitt || die "--kitt was given but $binary does not contain the KITT provider (rebuild with --features kitt, or drop --no-build)"
fi

identity="${CODESIGN_IDENTITY:--}"
notary_profile="${NOTARY_KEYCHAIN_PROFILE:-}"
if [ -n "$notary_profile" ]; then
    [ "$identity" != "-" ] || die "NOTARY_KEYCHAIN_PROFILE needs a Developer ID in CODESIGN_IDENTITY (ad-hoc signatures cannot be notarised)"
    $dmg || die "NOTARY_KEYCHAIN_PROFILE needs --dmg (the image is what gets notarised)"
fi

icon="$root/assets/icon.icns"
[ -f "$icon" ] || die "missing $icon"

app="$out/$APP_NAME.app"
mkdir -p "$out"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/$BIN_NAME"
cp "$icon" "$app/Contents/Resources/icon.icns"
printf 'APPL????' >"$app/Contents/PkgInfo"

cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleExecutable</key>
    <string>$BIN_NAME</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>© 2025 Jackson Rakena. MIT License.</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist" >/dev/null || die "generated Info.plist is invalid"

sign_args=(--force --sign "$identity")
# Notarisation rejects anything without the hardened runtime and a secure timestamp. Neither
# applies to an ad-hoc signature.
[ "$identity" = "-" ] || sign_args+=(--options runtime --timestamp)
codesign "${sign_args[@]}" "$app"
codesign --verify --strict "$app"
echo "bundle-macos: $app ($version, $arch$($kitt && echo ', kitt' || true))"

if $dmg; then
    # KITT builds are internal: make them impossible to mistake for the public image.
    image="$out/$APP_NAME-$version-$arch$($kitt && echo '-kitt' || true).dmg"
    staging="$(mktemp -d "${TMPDIR:-/tmp}/kuboid-dmg.XXXXXX")"
    trap 'rm -rf "$staging"' EXIT
    cp -R "$app" "$staging/"
    ln -s /Applications "$staging/Applications"
    rm -f "$image"
    hdiutil create -quiet -volname "$APP_NAME" -srcfolder "$staging" -fs HFS+ -format UDZO -ov "$image"
    if [ "$identity" != "-" ]; then
        codesign --force --sign "$identity" --timestamp "$image"
        codesign --verify --strict "$image"
    fi
    if [ -n "$notary_profile" ]; then
        xcrun notarytool submit "$image" --keychain-profile "$notary_profile" --wait
        xcrun stapler staple "$image"
        xcrun stapler validate "$image"
    elif [ "$identity" != "-" ]; then
        echo "bundle-macos: warning: $image is signed but not notarised; Gatekeeper will still block it when downloaded (set NOTARY_KEYCHAIN_PROFILE)" >&2
    fi
    echo "bundle-macos: $image"
fi
