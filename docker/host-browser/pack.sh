#!/bin/sh
set -eu
cd "$(dirname "$0")"

bundle=/tmp/host-browser
mkdir -p "$bundle/chromium/lib" "$bundle/chromium/fonts" "$bundle/notices" /out
install -m 755 /usr/local/bin/node "$bundle/node"
cp host-browser.mjs runtime.mjs embedded.mjs "$bundle/"
cp -aL /usr/lib/chromium/. "$bundle/chromium/"
# The Vulkan validation layer and linker TOC files are build/debug artifacts.
rm -f "$bundle/chromium/libVkLayer_khronos_validation.so" "$bundle"/chromium/*.TOC
# Keep Chromium's namespace sandbox; a user-owned bundle cannot install a setuid helper.
mv "$bundle/chromium/chromium-headless-shell" "$bundle/chromium/chrome-bin"
install -m 755 chromium.sh "$bundle/chromium/chromium"
cp fonts.conf "$bundle/chromium/"
cp /usr/share/fonts/truetype/liberation/*.ttf /usr/share/fonts/opentype/unifont/unifont.otf "$bundle/chromium/fonts/"

# Collect the ELF dependency closure plus NSS libraries loaded at runtime.
# Copy DT_NEEDED names as regular files, leaving the interpreter and glibc on the OS.
dpkg-query -L libc6 | grep -E '/[^/]+\.so(\.[0-9]+)*$' | awk -F/ '{print $NF}' > /tmp/glibc.names
for library in /usr/lib/*-linux-gnu/libsoftokn3.so /usr/lib/*-linux-gnu/libfreeblpriv3.so \
    /usr/lib/*-linux-gnu/libnssckbi.so; do
    cp -L "$library" "$bundle/chromium/lib/${library##*/}"
done
for elf in "$bundle/node" "$bundle/chromium/chrome-bin" "$bundle/chromium/chrome_crashpad_handler" \
    "$bundle"/chromium/*.so* "$bundle"/chromium/lib/*.so*; do
    [ -f "$elf" ] || continue
    LD_LIBRARY_PATH=/usr/lib/chromium ldd "$elf" || { echo "ldd failed: $elf" >&2; exit 1; }
done > /tmp/browser.ldd
if grep -q '=> not found' /tmp/browser.ldd; then
    grep '=> not found' /tmp/browser.ldd >&2
    exit 1
fi
awk '$2 == "=>" && $3 ~ /^\// {print $1, $3}' /tmp/browser.ldd | LC_ALL=C sort -u > /tmp/libraries.paths
while read -r name library; do
    case "$library" in /usr/lib/chromium/*) continue ;; esac
    if ! grep -Fxq "$name" /tmp/glibc.names; then
        cp -L "$library" "$bundle/chromium/lib/$name"
    fi
done < /tmp/libraries.paths
patchelf --set-rpath '$ORIGIN/chromium/lib' "$bundle/node"

cp /usr/local/LICENSE "$bundle/notices/Node.js.txt"
cp -aL /usr/share/common-licenses "$bundle/notices/common-licenses"
for notice in /usr/share/doc/*/copyright; do
    package=${notice%/copyright}
    package=${package##*/}
    cp -L "$notice" "$bundle/notices/${package%%:*}.txt"
done

cd "$bundle"
test -z "$(find . ! -type d ! -type f -print)"
test "$(find . -mindepth 1 -printf x | wc -c)" -le 2048
find . -mindepth 1 -printf '%P\n' > /tmp/browser.paths
if grep -Eq ':|(^|/)\.\.(/|$)' /tmp/browser.paths || [ -n "$(LC_ALL=C sort -f /tmp/browser.paths | uniq -di)" ]; then
    echo 'Invalid or colliding host browser paths' >&2
    exit 1
fi
LC_ALL=C tar --format=ustar --hard-dereference --sort=name --owner=0 --group=0 --numeric-owner -cf /out/host-browser.tar -- *
raw_bytes=$(wc -c < /out/host-browser.tar)
echo "Host browser archive: $raw_bytes raw bytes"
test "$raw_bytes" -lt "$((512 * 1024 * 1024))"
rm -rf "$bundle"
