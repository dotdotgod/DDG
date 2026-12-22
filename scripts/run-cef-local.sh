#!/bin/bash
# Run a private development copy; never install over the operator's app.
set -euo pipefail
[[ $# == 1 && $(uname -sm) == 'Darwin arm64' ]] || {
    echo "Usage: $0 CEF_156_SDK_ROOT (macOS arm64)" >&2; exit 2
}
sdk=$(cd "$1" && pwd -P)
cd "$(dirname "$0")/.."
root=$(pwd -P)
DDG_REQUIRE_BROWSER=1 cargo build --locked --target-dir "$root/target" \
    -p ddg-agents-native --bin ddg-native -p ddg-agents-host --bin ddg-host \
    -p ddg-terminal-server --bin ddg-terminal-server -p ddg-agents-cli --bin ddg
work=$(mktemp -d /private/tmp/ddg-fast.XXXXXXXX)
echo "Development data retained in $work" >&2
contents="$work/DDG Fast.app/Contents"
bin="$contents/MacOS"
mkdir -p "$bin" "$contents/Resources" "$work"/{config,state,run,dist,plugins,home,tmp}
cp target/debug/{ddg-native,ddg-host,ddg-terminal-server,ddg} "$bin/"
cp -R target/debug/ddg-plugin-browser "$contents/Resources/"
plist="$contents/Info.plist"
plutil -create xml1 "$plist"
plutil -insert CFBundleExecutable -string ddg-native "$plist"
plutil -insert CFBundleIdentifier -string com.dotdotgod.fast.dev "$plist"
plutil -insert CFBundlePackageType -string APPL "$plist"
plutil -insert CFBundleVersion -string 1 "$plist"
native/cef/build.sh "$sdk" "$contents"
[[ -x "$contents/Resources/ddg-plugin-browser/node" && -f "$contents/libddg_cef.dylib" ]]
"$bin/ddg-native" --check-vt
cd "$work"
exec env -i HOME="$work/home" CFFIXED_USER_HOME="$work/home" TMPDIR="$work/tmp/" \
    USER="$USER" LOGNAME="$USER" SHELL=/bin/zsh PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    DDG_CONFIG_DIR="$work/config" DDG_STATE_DIR="$work/state" DDG_RUN_DIR="$work/run" \
    DDG_DIST_DIR="$work/dist" DDG_BIN_DIR="$bin" DDG_PLUGINS_DIR="$work/plugins" \
    DDG_TERMINAL_SERVER_BIN="$bin/ddg-terminal-server" DDG_CEF_LOCAL=1 "$bin/ddg-native"
