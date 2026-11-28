#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: $0 (--app-zip FILE | --app DIR) --version VERSION --out-dir DIR [--platform darwin-arm64|darwin-x86_64] [--volname NAME] (--sign | --unsigned-dry-run)" >&2
    exit 2
}

fail() { echo "$*" >&2; exit 1; }

app_zip= app_path= version= out_dir= mode= platform=darwin-arm64 volname='DDG Agents'
while (($#)); do
    case "$1" in
        --app-zip) [[ -z $app_zip && -z $app_path && -n ${2:-} ]] || usage; app_zip=$2; shift ;;
        --app) [[ -z $app_zip && -z $app_path && -n ${2:-} ]] || usage; app_path=$2; shift ;;
        --version) [[ -n ${2:-} ]] || usage; version=$2; shift ;;
        --out-dir) [[ -n ${2:-} ]] || usage; out_dir=$2; shift ;;
        --platform) [[ -n ${2:-} ]] || usage; platform=$2; shift ;;
        --volname) [[ -n ${2:-} ]] || usage; volname=$2; shift ;;
        --sign|--unsigned-dry-run) [[ -z $mode ]] || usage; mode=$1 ;;
        *) usage ;;
    esac
    shift
done
[[ -n ${app_zip}${app_path} && -n $out_dir && -n $mode ]] || usage
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?(\+[a-zA-Z0-9.-]+)?$ && $version != *..* ]] || usage
case "$platform" in
    darwin-arm64) expected_arch=arm64 ;;
    darwin-x86_64) expected_arch=x86_64 ;;
    *) usage ;;
esac

if [[ $mode == --sign ]]; then
    : "${APPLE_SIGNING_IDENTITY:?}" "${APPLE_TEAM_ID:?}" "${APPLE_NOTARY_KEY_FILE:?}" "${APPLE_NOTARY_KEY_ID:?}" "${APPLE_NOTARY_ISSUER_ID:?}"
    [[ $APPLE_TEAM_ID =~ ^[A-Z0-9]{10}$ ]] || fail 'Invalid Apple Team ID'
    requirement="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\""
fi

mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd)
dmg_name="ddg-agents-$version-$platform.dmg"
[[ ! -d $out_dir/$dmg_name ]] || fail "DMG destination is a directory: $out_dir/$dmg_name"
staging=$(mktemp -d "$out_dir/.macos-dmg.XXXXXX")
trap 'rm -rf "$staging"' EXIT
app="$staging/dmg-root/DDG Agents.app"
mkdir "$staging/dmg-root"
if [[ -n $app_zip ]]; then
    [[ -f $app_zip ]] || fail "App ZIP not found: $app_zip"
    [[ $app_zip == /* ]] || app_zip="$PWD/$app_zip"
    ditto -x -k "$app_zip" "$staging/extract"
    app_path="$staging/extract/DDG Agents.app"
fi
[[ -d $app_path && ! -L $app_path ]] || fail "App directory not found or is a symlink: $app_path"
[[ $app_path == /* ]] || app_path="$PWD/$app_path"
ditto "$app_path" "$app"
ln -s /Applications "$staging/dmg-root/Applications"

plist="$app/Contents/Info.plist"
bin_dir="$app/Contents/MacOS"
[[ ! -L $app/Contents && ! -L $bin_dir && -f $plist && ! -L $plist ]] || fail 'Invalid app bundle structure'
plutil -lint "$plist" >&2
[[ $(plutil -extract CFBundleExecutable raw "$plist") == ddg-agents-native ]] || fail 'Invalid CFBundleExecutable'
[[ $(plutil -extract DDGReleaseVersion raw "$plist") == "$version" ]] || fail "DDGReleaseVersion does not match $version"
binaries=(ddg ddg-agents-host ddg-terminal-server ddg-agents-native)
for bin in "${binaries[@]}"; do
    candidate="$bin_dir/$bin"
    [[ -f $candidate && -x $candidate && ! -L $candidate ]] || fail "$bin: expected a regular executable"
    [[ $(lipo -archs "$candidate") == "$expected_arch" && $(file -b "$candidate") == "Mach-O 64-bit executable $expected_arch"* ]] || fail "$bin: expected thin $expected_arch Mach-O"
    deps=$(otool -L "$candidate")
    if grep -Eq '^[[:space:]].*/(opt/homebrew|usr/local)/' <<< "$deps"; then
        fail "$bin: runner-local dylib dependency"
    fi
done
host_hash=$(shasum -a 256 < "$bin_dir/ddg-agents-host")
terminal_hash=$(shasum -a 256 < "$bin_dir/ddg-terminal-server")
[[ $(plutil -extract DDGBootstrapSHA256 raw "$plist") == "${host_hash%% *}:${terminal_hash%% *}" ]] || fail 'DDGBootstrapSHA256 does not match bundled executables'

if [[ $mode == --sign ]]; then
    # Notarizing a signed DMG does not replace the app's own Developer ID signature.
    codesign --verify --deep --strict --verbose=2 -R "=$requirement" "$app"
    for bin in "${binaries[@]}"; do
        codesign --verify --strict --verbose=2 -R "=$requirement" "$bin_dir/$bin"
    done
fi

dmg="$staging/$dmg_name"
hdiutil create -volname "$volname" -srcfolder "$staging/dmg-root" -ov \
    -fs HFS+ -format UDZO -imagekey zlib-level=9 "$dmg" >&2
hdiutil verify "$dmg" >&2
if [[ $mode == --sign ]]; then
    codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$dmg"
    codesign --verify --strict --verbose=2 -R "=$requirement" "$dmg"
    xcrun notarytool submit "$dmg" --key "$APPLE_NOTARY_KEY_FILE" \
        --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID" --wait >&2
    xcrun stapler staple "$dmg" >&2
    xcrun stapler validate "$dmg" >&2
    /usr/sbin/spctl --assess --type open --context context:primary-signature --verbose=4 "$dmg"
fi

mv -f "$dmg" "$out_dir/$dmg_name"
printf '%s\n' "$out_dir/$dmg_name"
