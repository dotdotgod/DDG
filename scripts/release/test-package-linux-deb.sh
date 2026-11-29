#!/usr/bin/env bash
set -Eeuo pipefail
export LC_ALL=C PATH=/usr/sbin:/usr/bin:/sbin:/bin
fail() { echo "test-package-linux-deb: $*" >&2; exit 1; }
trap 'echo "test-package-linux-deb: line $LINENO failed: $BASH_COMMAND" >&2' ERR

if (($# != 6)); then
    echo "Usage: $0 ARCH OLD_VERSION OLD_BIN_DIR NEW_VERSION NEW_BIN_DIR OUT_DIR" >&2
    echo "Run as root in a disposable native-arch Debian/Ubuntu Docker container with --network=none (requires binutils)." >&2
    exit 2
fi
[[ -f /.dockerenv && $EUID == 0 ]] || fail 'requires a disposable Docker container as root'
[[ $(wc -l < /proc/net/route) -eq 1 ]] &&
    awk '$NF != "lo" {exit 1}' /proc/net/ipv6_route || fail 'run this test with --network=none'
arch=$1 old=$2 old_bins=$3 new=$4 new_bins=$5 out=$6
[[ $(dpkg --print-architecture) == "$arch" ]] || fail "container is not $arch"
[[ $old != *-beta.* && $new != *-beta.* ]] || fail 'use two genuine stable builds for the upgrade test'
dpkg --compare-versions "$old" lt "$new"
if dpkg-query -W ddg-agents >/dev/null 2>&1; then
    fail 'ddg-agents already known to dpkg'
fi

pack=$(dirname -- "${BASH_SOURCE[0]}")/package-linux-deb.sh
bins=(ddg ddg-agents-host ddg-terminal-server)
unit=ddg-agents-host.service
unit_path=/usr/lib/systemd/user/$unit
doc=/usr/share/doc/ddg-agents
notice=THIRD_PARTY_NOTICES.txt
payload=(/usr/bin/ddg /usr/bin/ddg-agents-host /usr/bin/ddg-terminal-server "$unit_path" "$doc/$notice" "$doc/copyright")
absent() {
    local path
    for path in "$@"; do
        [[ ! -e $path && ! -L $path ]] || fail "unexpected path: $path"
    done
}
absent "${payload[@]}" "$doc"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
chmod 0755 "$work" # APT's _apt user must be able to read the local packages.

inspect() {
    local deb=$1 version=$2 source=$3 name depends='libc6 (>= 2.36)'
    dpkg-deb --info "$deb"
    dpkg-deb --contents "$deb" > "$work/contents"
    [[ $(dpkg-deb -f "$deb" Package) == ddg-agents ]]
    [[ $(dpkg-deb -f "$deb" Architecture) == "$arch" ]]
    [[ $(dpkg-deb -f "$deb" Version) == "$version" ]]
    for name in "${bins[@]}"; do
        sha256sum "$source/$name"
        readelf -Wd "$source/$name" > "$work/dynamic"
        if grep -Fq '[libgcc_s.so.1]' "$work/dynamic"; then
            depends='libc6 (>= 2.36), libgcc-s1'
        fi
    done
    [[ $(dpkg-deb -f "$deb" Depends) == "$depends" ]]
    dpkg-deb --ctrl-tarfile "$deb" | tar -tf - | sort > "$work/control"
    diff -u <(printf '%s\n' ./ ./control) "$work/control" # No maintainer scripts or triggers.
    awk '{print $1, $2, $6}' "$work/contents" | sort > "$work/paths"
    {
        for name in / /usr/ /usr/bin/ /usr/lib/ /usr/lib/systemd/ /usr/lib/systemd/user/ /usr/share/ /usr/share/doc/ "$doc/"; do
            printf 'drwxr-xr-x root/root .%s\n' "$name"
        done
        for name in "${bins[@]}"; do
            printf '%s\n' "-rwxr-xr-x root/root ./usr/bin/$name"
        done
        for name in "$unit_path" "$doc/$notice" "$doc/copyright"; do
            printf '%s\n' "-rw-r--r-- root/root .$name"
        done
    } | sort | diff -u - "$work/paths"
}

for name in "${bins[@]}"; do
    if cmp -s "$old_bins/$name" "$new_bins/$name"; then
        fail "$name: upgrade fixtures must be different binary builds"
    fi
done
old_deb=$(bash "$pack" --bin-dir "$old_bins" --version "$old" --arch "$arch" --out-dir "$out")
new_deb=$(bash "$pack" --bin-dir "$new_bins" --version "$new" --arch "$arch" --out-dir "$out")
inspect "$old_deb" "$old" "$old_bins"
inspect "$new_deb" "$new" "$new_bins"

expect_reject() {
    local version=$1 target_arch=$2 message=$3
    if bash "$pack" --bin-dir "$old_bins" --version "$version" --arch "$target_arch" \
        --out-dir "$work/rejected" > "$work/reject.log" 2>&1; then
        fail "accepted mismatched $version/$target_arch fixture"
    fi
    grep -F -- "$message" "$work/reject.log"
    absent "$work/rejected/ddg-agents_${version}_${target_arch}.deb"
}
case "$arch" in
    arm64) other_arch=amd64 ;;
    amd64) other_arch=arm64 ;;
    *) fail "unsupported arch: $arch" ;;
esac
expect_reject "$old" "$other_arch" 'expected Machine:'
expect_reject "$new" "$arch" "expected 'ddg $new', got 'ddg $old'"

# --no-download also disables APT's local-file acquisition on Bookworm.
apt() { DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends "$@"; }
installed() {
    local version=$1 source=$2 name
    [[ $(dpkg-query -W -f='${Version} ${db:Status-Status}' ddg-agents) == "$version installed" ]]
    for name in "${bins[@]}"; do
        cmp "$source/$name" "/usr/bin/$name"
        [[ $("/usr/bin/$name" --version) == "$name $version" ]]
        echo "$name $version"
    done
    cmp "$source/$notice" "$doc/$notice"
    grep -Fx 'License: Apache-2.0' "$doc/copyright"
    for name in 'Type=simple' 'ExecStart=/usr/bin/ddg-agents-host serve' 'KillMode=process' \
        'Restart=on-failure' 'RestartSec=2' 'WantedBy=default.target'; do
        grep -Fx -- "$name" "$unit_path"
    done
    if grep -q '^[[:space:]]*After=' "$unit_path"; then fail 'unexpected After= dependency'; fi
}

user_root=$work/user
root_root=$work/root
for home in "$user_root" "$root_root"; do
    mkdir -p "$home"/{config,state,run,data,cache,dist}
    chmod 0700 "$home" "$home/run"
    for dir in config state data; do printf 'preexisting %s\n' "$dir" > "$home/$dir/keep"; done
done
chown -R "$(id -u nobody):$(id -g nobody)" "$user_root"
user_wants=$user_root/config/systemd/user/default.target.wants
snapshot() {
    find "$user_root" "$root_root" -printf '%y %m %U:%G %p %l\n' | sort
    find "$user_root" "$root_root" -type f -exec sha256sum {} + | sort
}
check_opt_in() {
    absent "/etc/systemd/user/default.target.wants/$unit" "/usr/lib/systemd/user/default.target.wants/$unit"
}
refusal() {
    local home=$1 command output action
    shift
    for action in apply rollback; do
        command=(env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/config"
            XDG_STATE_HOME="$home/state" XDG_RUNTIME_DIR="$home/run" XDG_CACHE_HOME="$home/cache"
            XDG_DATA_HOME="$home/data" DDG_CONFIG_DIR="$home/config" DDG_STATE_DIR="$home/state"
            DDG_RUN_DIR="$home/run" DDG_DIST_DIR="$home/dist"
            timeout 15 /usr/bin/ddg --json update "$action" --yes)
        if output=$("$@" "${command[@]}" </dev/null 2>&1); then
            fail "managed update $action succeeded ($home)"
        fi
        grep -Eq '"code"[[:space:]]*:[[:space:]]*"managed_by_package_manager"' <<< "$output"
        grep -Fq 'apt install' <<< "$output"
        echo "$home: $action refused offline with managed_by_package_manager"
    done
}
check_refusals() {
    snapshot > "$work/before-refusal"
    refusal "$root_root"
    refusal "$user_root" runuser -u nobody --
    snapshot | diff -u "$work/before-refusal" -
}

snapshot > "$work/initial"
cp -- "$old_deb" "$new_deb" "$work/"
apt install "$work/${old_deb##*/}"
installed "$old" "$old_bins"
check_opt_in
absent "$user_wants/$unit"
snapshot | diff -u "$work/initial" -
check_refusals

# Model an explicit user's enablement link, without running a user manager.
runuser -u nobody -- mkdir -p "$user_wants"
runuser -u nobody -- ln -s "$unit_path" "$user_wants/$unit"
snapshot > "$work/opted-in"
apt install "$work/${new_deb##*/}"
installed "$new" "$new_bins"
check_opt_in
snapshot | diff -u "$work/opted-in" -
check_refusals

apt remove ddg-agents
absent "${payload[@]}" "$doc"
check_opt_in
snapshot | diff -u "$work/opted-in" -
# A package without conffiles is already gone after remove; test direct purge separately.
apt install "$work/${new_deb##*/}"
installed "$new" "$new_bins"
snapshot | diff -u "$work/opted-in" -
apt purge ddg-agents
absent "${payload[@]}" "$doc"
check_opt_in
snapshot | diff -u "$work/opted-in" -
if dpkg-query -W ddg-agents >/dev/null 2>&1; then
    fail 'ddg-agents still known to dpkg after purge'
fi
echo "PASS: $arch $old -> $new; offline managed refusal, remove/purge, fixture state and opt-in preserved (no live systemd manager)"
