#!/bin/sh
# With the browser repository checked out next to this repository:
#   sh docker/host-browser/vendor.sh --sync   # copy source files byte-for-byte
#   sh docker/host-browser/vendor.sh --check  # fail on drift
set -eu
cd "$(dirname "$0")"
source_dir=../../../ddg-plugin-browser
case "${1:-}" in
    --sync) command=cp ;;
    --check) command=cmp ;;
    *) echo "Usage: $0 --sync|--check" >&2; exit 2 ;;
esac
for file in host-browser.mjs runtime.mjs embedded.mjs; do
    "$command" "$source_dir/$file" "$file"
done
