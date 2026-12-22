#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
usage() {
    echo "Usage: $0 --bin-dir DIR --version VERSION --out-dir DIR [--bundle-id ID] [--platform darwin-arm64|darwin-x86_64] (--sign | --unsigned-dry-run)" >&2
    echo 'Set DDG_REQUIRE_BROWSER=1 to require ddg-plugin-browser in the trusted bin directory.' >&2
    exit 2
}

bin_dir= version= out_dir= mode= platform=darwin-arm64 bundle_id=com.dotdotgod.ddg
while (($#)); do
    case "$1" in
        --platform) [[ $# -ge 2 ]] || usage; platform=$2; shift ;;
        --bin-dir) bin_dir=${2:?}; shift ;;
        --version) version=${2:?}; shift ;;
        --out-dir) out_dir=${2:?}; shift ;;
        --bundle-id) bundle_id=${2:?}; shift ;;
        --sign|--unsigned-dry-run) [[ -z $mode ]] || usage; mode=$1 ;;
        *) usage ;;
    esac
    shift
done
[[ -n $bin_dir && -n $out_dir && -n $mode ]] || usage
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?(\+[a-zA-Z0-9.-]+)?$ && $version != *..* ]] || usage
[[ $bundle_id =~ ^[a-zA-Z0-9.-]+$ ]] || usage

case "$platform" in
    darwin-arm64) expected_arch=arm64 ;;
    darwin-x86_64) expected_arch=x86_64 ;;
    *) usage ;;
esac

mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
staging=$(mktemp -d "$out_dir/.macos.XXXXXX")
trap 'rm -rf "$staging"' EXIT
app="$staging/DDG.app"
plist="$root/assets/macos/Info.plist.template"
binaries=(ddg ddg-host ddg-terminal-server ddg-native)
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$staging/AppIcon.iconset"
for bin in "${binaries[@]}"; do
    install -m 755 "$bin_dir/$bin" "$app/Contents/MacOS/$bin"
    candidate="$app/Contents/MacOS/$bin"
    [[ $(lipo -archs "$candidate") == "$expected_arch" && $(file -b "$candidate") == "Mach-O 64-bit executable $expected_arch"* ]] || {
        echo "$bin: expected thin $expected_arch Mach-O" >&2; exit 1
    }
    build=$(vtool -show-build "$candidate")
    if ! awk '
        $1 == "cmd" { active = $2 == "LC_BUILD_VERSION"; if (active) builds++ }
        active && $1 == "platform" && NF == 2 && $2 == "MACOS" { platforms++ }
        active && $1 == "minos" { versions++; exact += NF == 2 && $2 == "11.0" }
        END { exit !(builds == 1 && platforms == 1 && versions == 1 && exact == 1) }
    ' <<< "$build"; then
        echo "$bin: expected macOS LC_BUILD_VERSION minos 11.0" >&2
        printf '%s\n' "$build" >&2
        exit 1
    fi
    printf '%s: macOS minos 11.0\n' "$bin" >&2
    deps=$(otool -L "$candidate")
    # Skip otool's first line (the inspected file's own path).
    if grep -Eq '^[[:space:]].*/(opt/homebrew|usr/local)/' <<< "$deps"; then
        echo "$bin: runner-local dylib dependency" >&2; exit 1
    fi
done
browser_src="$bin_dir/ddg-plugin-browser"
browser_dest="$app/Contents/Resources/ddg-plugin-browser"
stage_browser() (
    # Match the shipped entries and imports in ddg-plugin-browser/test/bundle-browser.mjs.
    local files=(node service-browser.mjs local-browser.mjs host-browser.mjs policy.mjs proxy.mjs runtime.mjs service-sdk.mjs embedded.mjs)
    local name entry
    [[ -d $browser_src && ! -L $browser_src ]] || {
        echo "$browser_src: expected a real directory, not a symlink" >&2; exit 1
    }
    shopt -s dotglob nullglob
    for entry in "$browser_src"/*; do
        for name in "${files[@]}"; do
            [[ ${entry##*/} == "$name" ]] && continue 2
        done
        echo "$entry: unexpected Browser bundle entry" >&2; exit 1
    done
    for name in "${files[@]}"; do
        entry="$browser_src/$name"
        [[ -f $entry && ! -L $entry ]] || {
            echo "$entry: expected a regular file, not a symlink" >&2; exit 1
        }
    done
    local node="$browser_src/node"
    [[ -x $node && $(lipo -archs "$node") == "$expected_arch" && $(file -b "$node") == "Mach-O 64-bit executable $expected_arch"* ]] || {
        echo "$node: expected an executable thin $expected_arch Mach-O" >&2; exit 1
    }
    mkdir "$browser_dest"
    install -m 755 "$node" "$browser_dest/node"
    for name in "${files[@]:1}"; do
        install -m 644 "$browser_src/$name" "$browser_dest/$name"
    done
)
if [[ -e $browser_src || -L $browser_src ]]; then
    stage_browser
elif [[ ${DDG_REQUIRE_BROWSER:-0} == 1 ]]; then
    echo "$browser_src: Browser bundle required by DDG_REQUIRE_BROWSER=1" >&2; exit 1
else
    echo "Warning: $browser_src is absent; packaging Core only (without Browser)" >&2
fi

install -m 644 "$root/THIRD_PARTY_NOTICES.txt" "$app/Contents/Resources/THIRD_PARTY_NOTICES.txt"
# Apple bundle versions are numeric, even for prerelease archives.
bundle_version=${version%%[-+]*}
sed -e "s/@BUNDLE_ID@/$bundle_id/g" -e "s/@VERSION@/$bundle_version/g" "$plist" > "$app/Contents/Info.plist"
# The numeric bundle versions discard prerelease suffixes; seal the exact release in the signature.
plutil -insert DDGReleaseVersion -string "$version" "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
[[ $(plutil -extract LSMinimumSystemVersion raw "$app/Contents/Info.plist") == 11.0 ]] || {
    echo 'Expected LSMinimumSystemVersion 11.0' >&2; exit 1
}
printf 'LSMinimumSystemVersion: 11.0\n' >&2

sips -s format png "$root/assets/macos/AppIcon.svg" --out "$staging/AppIcon.png" >/dev/null
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$staging/AppIcon.png" --out "$staging/AppIcon.iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" "$staging/AppIcon.png" --out "$staging/AppIcon.iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$staging/AppIcon.iconset" -o "$app/Contents/Resources/AppIcon.icns"

if [[ $mode == --sign ]]; then
    : "${APPLE_SIGNING_IDENTITY:?}" "${APPLE_TEAM_ID:?}" "${APPLE_NOTARY_KEY_FILE:?}" "${APPLE_NOTARY_KEY_ID:?}" "${APPLE_NOTARY_ISSUER_ID:?}"
    [[ $APPLE_TEAM_ID =~ ^[A-Z0-9]{10}$ ]] || { echo 'Invalid Apple Team ID' >&2; exit 1; }
    signing=(--force --options runtime --timestamp --entitlements "$root/assets/macos/entitlements.plist" --sign "$APPLE_SIGNING_IDENTITY")
    for bin in "${binaries[@]}"; do
        codesign "${signing[@]}" "$app/Contents/MacOS/$bin"
    done
    if [[ -d $browser_dest ]]; then
        # Keep the trusted Node distribution's entitlements (e.g. V8 JIT) when re-signing.
        codesign --force --options runtime --timestamp --preserve-metadata=entitlements \
            --sign "$APPLE_SIGNING_IDENTITY" "$browser_dest/node"
    fi
fi

# Seal final nested executable bytes, not just their signing identities, for offline bootstrap.
host_hash=$(shasum -a 256 < "$app/Contents/MacOS/ddg-host")
terminal_hash=$(shasum -a 256 < "$app/Contents/MacOS/ddg-terminal-server")
plutil -insert DDGBootstrapSHA256 -string "${host_hash%% *}:${terminal_hash%% *}" "$app/Contents/Info.plist"

if [[ $mode == --sign ]]; then
    codesign "${signing[@]}" "$app"
    codesign --verify --deep --strict --verbose=2 \
        -R "=anchor apple generic and identifier \"$bundle_id\" and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\"" "$app"
    ditto -c -k --keepParent --norsrc "$app" "$staging/notarize.zip"
    xcrun notarytool submit "$staging/notarize.zip" --key "$APPLE_NOTARY_KEY_FILE" \
        --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID" --wait
    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
    /usr/sbin/spctl --assess --type execute --verbose=4 "$app"
fi

archive="ddg-agents-$version-$platform.app.zip"
ditto -c -k --keepParent --norsrc "$app" "$staging/$archive"
mv -f "$staging/$archive" "$out_dir/$archive"
printf '%s\n' "$out_dir/$archive"
