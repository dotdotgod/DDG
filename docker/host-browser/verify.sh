#!/bin/sh
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
tar -xzf "$1" -C "$root"
cd "$root"
./node -e 'if (+process.versions.node.split(".")[0] < 22) process.exit(1); console.log(process.version)'
for file in host-browser.mjs runtime.mjs embedded.mjs; do
    ./node --check "$file"
done
./chromium/chromium --version
test -x chromium/chrome-bin

export LD_LIBRARY_PATH="$root/chromium/lib:$root/chromium"
for file in chromium/chrome-bin chromium/chrome_crashpad_handler chromium/*.so* chromium/lib/*.so*; do
    [ -f "$file" ] || continue
    dependencies=$(ldd "$file")
    case "$dependencies" in
        *'not found'*) printf '%s\n%s\n' "$file" "$dependencies" >&2; exit 1 ;;
    esac
done
