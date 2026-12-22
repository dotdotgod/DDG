#!/bin/sh
set -eu
here=$(CDPATH='' cd -P -- "${0%/*}" && pwd -P)
case "$here" in
    *:*|*';'*|*'$'*) echo 'Chromium bundle path is unsafe for the Linux dynamic loader' >&2; exit 1 ;;
esac
export LD_LIBRARY_PATH="$here/lib:$here"
export FONTCONFIG_FILE="$here/fonts.conf"
exec "$here/chrome-bin" "$@"
