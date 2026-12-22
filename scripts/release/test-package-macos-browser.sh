#!/usr/bin/env bash
set -Eeuo pipefail
export LC_ALL=C PATH=/usr/bin:/bin:/usr/sbin:/sbin
trap 'echo "test-package-macos-browser: line $LINENO failed: $BASH_COMMAND" >&2' ERR

pack=$(cd "$(dirname "$0")" && pwd)/package-macos.sh
case ${1:-$(uname -m)} in
    arm64) arch=arm64; other_arch=x86_64 ;;
    x86_64) arch=x86_64; other_arch=arm64 ;;
    *) echo "Usage: $0 [arm64|x86_64] (requires macOS developer tools)" >&2; exit 2 ;;
esac
work=$(mktemp -d "${TMPDIR:-/tmp}/ddg-macos-browser.XXXXXX")
trap 'rm -rf "$work"' EXIT
export TMPDIR="$work"
bin_dir="$work/bin dir"
browser="$bin_dir/ddg-plugin-browser"
mkdir -p "$bin_dir"

# Real Mach-O headers and minos, without Cargo, signing, or running the fixture.
printf 'int main(void) { return 0; }\n' > "$work/minimal.c"
for target in "$arch" "$other_arch"; do
    clang -arch "$target" -mmacosx-version-min=11.0 -Wl,-no_adhoc_codesign "$work/minimal.c" -o "$work/$target"
done
for bin in ddg ddg-host ddg-terminal-server ddg-native; do
    cp "$work/$arch" "$bin_dir/$bin"
done

package() {
    DDG_REQUIRE_BROWSER="$1" bash "$pack" --bin-dir "$bin_dir" --version 0.0.0-test \
        --platform "darwin-$arch" --out-dir "$work/$2" --unsigned-dry-run
}
archive=ddg-agents-0.0.0-test-darwin-$arch.app.zip
reject() {
    local label=$1 diagnostic=$2 strict=${3:-0}
    if package "$strict" "$label" > "$work/reject.log" 2>&1; then
        echo "Unexpectedly accepted $label" >&2; exit 1
    fi
    grep -F -- "$diagnostic" "$work/reject.log"
    [[ -z $(find "$work/$label" -name '*.zip' -print) ]]
}

package 0 core > "$work/core.log" 2>&1
grep -F 'packaging Core only (without Browser)' "$work/core.log"
unzip -Z -1 "$work/core/$archive" > "$work/core.list"
grep -Fx 'DDG.app/Contents/MacOS/ddg-native' "$work/core.list"
if grep -F 'ddg-plugin-browser' "$work/core.list"; then
    echo 'Core-only zip unexpectedly contains Browser' >&2; exit 1
fi
reject absent-strict 'Browser bundle required by DDG_REQUIRE_BROWSER=1' 1
ln -s "$work/nonexistent" "$browser"
reject dangling-root 'expected a real directory, not a symlink'
rm "$browser"

mkdir "$browser"
modules=(service-browser.mjs local-browser.mjs host-browser.mjs policy.mjs proxy.mjs runtime.mjs service-sdk.mjs embedded.mjs)
cp "$work/$arch" "$browser/node"
for name in "${modules[@]}"; do
    printf '// %s\n' "$name" > "$browser/$name"
done
package 1 valid
zip="$work/valid/$archive"
prefix=DDG.app/Contents/Resources/ddg-plugin-browser
unzip -Z -1 "$zip" > "$work/valid.list"
{
    printf '%s/\n' "$prefix"
    for name in node "${modules[@]}"; do printf '%s/%s\n' "$prefix" "$name"; done
} | sort > "$work/expected.list"
awk -v prefix="$prefix/" 'index($0, prefix) == 1' "$work/valid.list" | sort | diff -u "$work/expected.list" -
unzip -q "$zip" -d "$work/extracted"
for name in node "${modules[@]}"; do
    entry="$work/extracted/$prefix/$name"
    [[ -f $entry && ! -L $entry ]]
    cmp "$browser/$name" "$entry"
done
[[ -x $work/extracted/$prefix/node ]]

mv "$browser" "$work/real-browser"
ln -s "$work/real-browser" "$browser"
reject symlink-root 'expected a real directory, not a symlink'
rm "$browser"
mv "$work/real-browser" "$browser"
touch "$browser/.extra"
reject extra-entry 'unexpected Browser bundle entry'
rm "$browser/.extra"
for module in embedded.mjs host-browser.mjs; do
    mv "$browser/$module" "$work/$module"
    reject "missing-$module" "$module: expected a regular file, not a symlink"
    ln -s "$work/$module" "$browser/$module"
    reject "symlink-$module" "$module: expected a regular file, not a symlink"
    rm "$browser/$module"
    mv "$work/$module" "$browser/$module"
done
rm "$browser/node"
ln -s "$work/$arch" "$browser/node"
reject symlink-node 'node: expected a regular file, not a symlink'
rm "$browser/node"
cp "$work/$other_arch" "$browser/node"
reject wrong-arch "node: expected an executable thin $arch Mach-O"
lipo -create "$work/$arch" "$work/$other_arch" -output "$browser/node"
reject universal-node "node: expected an executable thin $arch Mach-O"
cp "$work/$arch" "$browser/node"
chmod -x "$browser/node"
reject non-executable-node "node: expected an executable thin $arch Mach-O"

printf 'macOS Browser packaging (%s): exact payload, Core-only fallback and rejection checks passed\n' "$arch"
