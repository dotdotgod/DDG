#!/bin/bash
set -euo pipefail
[[ $# == 2 ]] || { echo "Usage: $0 SDK_ROOT PRIVATE_WORK_PARENT" >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd -P)
work=$(mktemp -d "$2/cef-smoke.XXXXXX")
work=$(cd "$work" && pwd -P)
server=
cleanup() { if [[ -n $server ]]; then kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true; fi; }
trap cleanup EXIT
export TMPDIR="$work/tmp" CFFIXED_USER_HOME="$work/home" HOME="$work/home"
if [[ ${DDG_CEF_SMOKE_PLAIN:-0} == 1 ]]; then
    contents="$work/ddg-cef"
    exe="$work/ddg-native"
else
    contents="$work/DDGCefSmoke.app/Contents"
    mkdir -p "$contents/MacOS"
    plist="$contents/Info.plist"
    /usr/bin/plutil -create xml1 "$plist"
    /usr/bin/plutil -insert CFBundleExecutable -string DDGCefSmoke "$plist"
    /usr/bin/plutil -insert CFBundleIdentifier -string com.dotdotgod.ddg.cef.smoke "$plist"
    /usr/bin/plutil -insert CFBundlePackageType -string APPL "$plist"
    /usr/bin/plutil -insert CFBundleVersion -string 1 "$plist"
    exe="$contents/MacOS/DDGCefSmoke"
fi
mkdir -p "$TMPDIR" "$HOME" "$work/browser" "$work/downloads"
chmod 700 "$work/browser" "$work/downloads"
printf 'do not overwrite' > "$work/downloads/smoke.txt"
ln -s "$work/downloads" "$work/redirect-downloads"
/usr/bin/clang++ -arch arm64 -mmacosx-version-min=13.0 -std=c++20 -Wall -Wextra -Werror \
    -fobjc-arc -framework Cocoa "$src/smoke.mm" -o "$exe"
"$src/build.sh" "$1" "$contents" --smoke-test-only
python3 -B "$src/smoke_server.py" "$work" > "$work/http.log" 2>&1 &
server=$!
for ((i=0; i<100; ++i)); do
    [[ ! -f $work/port ]] || break
    kill -0 "$server"
    sleep 0.05
done
export DDG_CEF_SMOKE_MARKER="$work/result"
url="http://127.0.0.1:$(<"$work/port")/"
echo "CEF smoke workspace: $work"
if ! DDG_CEF_TIMING=1 "$exe" "$contents/libddg_cef.dylib" "$url" "$work" 2>"$work/initial.log" ||
   ! DDG_CEF_TIMING=0 "$exe" "$contents/libddg_cef.dylib" "$url" "$work" reopen 2>"$work/reopen.log"; then
    for log in "$work/initial.log" "$work/reopen.log"; do
        [[ ! -f $log ]] || tail -40 "$log" >&2
    done
    printf '%s\n' "$(<"$work/http.log")" >&2
    exit 1
fi
[[ -z $(find "$TMPDIR" -maxdepth 1 -type d -name 'ddg-cef.*' -print) ]]
if grep -Eq '"(GET|POST) /popup' "$work/http.log"; then echo 'Unexpected popup request' >&2; exit 1; fi
[[ $(<"$work/downloads/smoke.txt") == 'do not overwrite' ]]
[[ $(<"$work/downloads/smoke (1).txt") == 'CEF smoke download' ]]
[[ $(<"$work/downloads/smoke (2).txt") == 'CEF smoke download' ]]
[[ $(<"$work/downloads/smoke (3).txt") == 'CEF smoke download' ]]
[[ ! -e "$work/downloads/smoke (4).txt" ]]
[[ $(/usr/bin/xattr -p com.apple.quarantine "$work/downloads/smoke (1).txt") ]]
python3 -B - "$work" <<'PY'
import json
import pathlib
import sys
root = pathlib.Path(sys.argv[1])
trace = [line.split()[2:] for line in (root / 'initial.log').read_text().splitlines()
         if line.startswith('ddg-cef timing:')]
events = [event for event, stamp in trace if stamp.removeprefix('monotonic_ms=').isdigit()
          and stamp.startswith('monotonic_ms=')]
assert len(events) == len(trace)
assert events[:4] == ['cold_init_begin', 'cold_init_end', 'create_sync_begin', 'create_sync_end'], events
assert events.count('cold_init_begin') == 1 and events.count('cold_init_end') == 1
assert events.index('main_commit') < events.index('main_load_end')
assert set(events) == {'cold_init_begin', 'cold_init_end', 'create_sync_begin', 'create_sync_end',
                       'main_commit', 'main_load_end'}
assert 'ddg-cef timing:' not in (root / 'reopen.log').read_text()
print('CEF smoke: engine-only prewarm once; opt-in trace contains only stages and monotonic times')
files = list((root / 'browser/history').glob('*.json'))
assert [f.stem for f in files] == ['a' * 64], files
assert json.loads(files[0].read_text()) == [str(root / f'downloads/smoke ({i}).txt') for i in (2, 1)]
print('CEF smoke: auto-save collision safe, tagged with quarantine, completed history only for persistent profile')
PY
printf '%s\n' "$(<"$work/result")"
