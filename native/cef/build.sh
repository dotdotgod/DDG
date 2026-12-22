#!/bin/bash
set -euo pipefail
[[ $# == 2 || ( $# == 3 && $3 == --smoke-test-only ) ]] || {
    echo "Usage: $0 SDK_ROOT OUTPUT_DIR [--smoke-test-only]" >&2; exit 2;
}
src=$(cd "$(dirname "$0")" && pwd -P)
sdk=$(cd "$1" && pwd -P)
framework='Chromium Embedded Framework.framework'
binary='Chromium Embedded Framework'
[[ $(/usr/bin/lipo -archs "$sdk/Release/$framework/$binary") == arm64 ]] || {
    echo 'Expected official CEF 156 macOS arm64 SDK' >&2; exit 1;
}
mkdir -p "$2"
out=$(cd "$2" && pwd -P)
case "$out/" in "$sdk/"*) echo 'OUTPUT_DIR cannot be inside SDK_ROOT' >&2; exit 1 ;; esac
work=$(mktemp -d "$out/.cef-build.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
export TMPDIR=$work
flags=(-std=c++20 -arch arm64 -mmacosx-version-min=13.0 -O2 -Wall -Wextra -Werror
       -Wno-unused-parameter -isystem "$sdk" -DCEF_API_VERSION=15600)
if [[ $# == 3 ]]; then flags+=(-DDDG_CEF_SMOKE_BUILD); fi
/usr/bin/clang++ "${flags[@]}" -fobjc-arc -dynamiclib -framework Cocoa -framework CoreServices \
    -install_name @rpath/libddg_cef.dylib "$src/shim.mm" -o "$work/libddg_cef.dylib"
/usr/bin/clang++ "${flags[@]}" "$src/helper.cc" -o "$work/helper"

mkdir "$work/Frameworks"
/usr/bin/ditto --noqtn "$sdk/Release/$framework" "$work/Frameworks/$framework"
# CEF uses the host bundle executable name to select subprocess app bundles.
app=DDG
aid=com.dotdotgod.ddg.cef
if [[ -f $out/Info.plist ]]; then
    app=$(/usr/bin/plutil -extract CFBundleExecutable raw "$out/Info.plist")
    aid=$(/usr/bin/plutil -extract CFBundleIdentifier raw "$out/Info.plist").cef
fi
app_pattern='^[A-Za-z0-9._ -]+$'
[[ $app =~ $app_pattern && $aid =~ ^[A-Za-z0-9.-]+$ ]] || {
    echo 'Invalid host bundle executable or identifier' >&2; exit 1;
}
for variant in Base Alerts GPU Plugin Renderer; do
    name="$app Helper"
    id="$aid.helper"
    if [[ $variant != Base ]]; then
        name+=" ($variant)"
        id+=".$(printf '%s' "$variant" | tr '[:upper:]' '[:lower:]')"
    fi
    helper="$work/Frameworks/$name.app"
    mkdir -p "$helper/Contents/MacOS"
    cp "$work/helper" "$helper/Contents/MacOS/$name"
    /usr/bin/plutil -create xml1 "$helper/Contents/Info.plist"
    plist="$helper/Contents/Info.plist"
    /usr/bin/plutil -insert CFBundleExecutable -string "$name" "$plist"
    /usr/bin/plutil -insert CFBundleName -string "$name" "$plist"
    /usr/bin/plutil -insert CFBundleIdentifier -string "$id" "$plist"
    /usr/bin/plutil -insert CFBundlePackageType -string APPL "$plist"
    /usr/bin/plutil -insert CFBundleVersion -string 1 "$plist"
    /usr/bin/plutil -insert LSBackgroundOnly -bool YES "$plist"
    /usr/bin/codesign --force --sign - "$helper"
    /usr/bin/codesign --verify --strict "$helper"
done

mkdir -p "$out/Frameworks"
# Never merge new resources into an old engine or clobber unrelated frameworks.
for path in "$out/libddg_cef.dylib" "$out/Frameworks/$framework" "$out/Frameworks/$app Helper"*.app; do
    [[ ! -e $path && ! -L $path ]] || { echo "Already exists: $path" >&2; exit 1; }
done
mv "$work/Frameworks/"* "$out/Frameworks/"
mv "$work/libddg_cef.dylib" "$out/"
