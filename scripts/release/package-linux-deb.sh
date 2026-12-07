#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
umask 022

usage() {
    echo "Usage: $0 --bin-dir RELEASE_BINARIES --version X.Y.Z[-beta.N] --arch amd64|arm64 --out-dir DIR" >&2
    echo "Run on Linux with binutils and dpkg-deb, where the trusted target ELFs can run." >&2
    exit 2
}
fail() { echo "package-linux-deb: $*" >&2; exit 1; }

bin_dir= version= arch= out_dir=
while (($#)); do
    [[ -n ${2:-} ]] || usage
    case "$1" in
        --bin-dir) bin_dir=$2 ;;
        --version) version=$2 ;;
        --arch) arch=$2 ;;
        --out-dir) out_dir=$2 ;;
        *) usage ;;
    esac
    shift 2
done
[[ -n $bin_dir && -n $out_dir ]] || usage

number='(0|[1-9][0-9]*)'
[[ $version =~ ^$number\.$number\.$number(-beta\.$number)?$ ]] || usage
deb_version=${version/-beta./"~beta."}
case "$arch" in
    amd64) machine='Advanced Micro Devices X86-64'; loader=/lib64/ld-linux-x86-64.so.2 ;;
    arm64) machine=AArch64; loader=/lib/ld-linux-aarch64.so.1 ;;
    *) usage ;;
esac
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
assets=$repo/assets/linux
bins=(ddg ddg-host ddg-terminal-server)
notice=THIRD_PARTY_NOTICES.txt
for name in "${bins[@]}" "$notice"; do
    [[ -f $bin_dir/$name && ! -L $bin_dir/$name && -s $bin_dir/$name ]] ||
        fail "expected a nonempty regular file: $bin_dir/$name"
done

mkdir -p -- "$out_dir"
work=$(mktemp -d -- "$out_dir/.package-linux-deb.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
root=$work/package
doc=$root/usr/share/doc/ddg-agents
user_unit=$root/usr/lib/systemd/user
install -d -m 0755 "$root/DEBIAN" "$root/usr/bin" "$doc" "$user_unit"

has_libgcc=false
staged=()
for name in "${bins[@]}"; do
    bin=$root/usr/bin/$name
    install -m 0755 -- "$bin_dir/$name" "$bin"
    staged+=("$bin")

    header=$(readelf -Wh -- "$bin")
    for field in 'Class: ELF64' "Data: 2's complement, little endian" "Machine: $machine"; do
        key=${field%%:*}
        value=${field#*: }
        grep -Eq "^[[:space:]]*$key:[[:space:]]+$value$" <<< "$header" ||
            fail "$name: expected $field for $arch"
    done
    grep -Eq '^[[:space:]]*Type:[[:space:]]+(EXEC|DYN)[[:space:]]' <<< "$header" ||
        fail "$name: not an ELF executable"
    segments=$(readelf -Wl -- "$bin")
    grep -Fq "[Requesting program interpreter: $loader]" <<< "$segments" ||
        fail "$name: expected ELF interpreter $loader"

    dynamic=$(readelf -Wd -- "$bin")
    has_libc=false
    while IFS= read -r line; do
        case "$line" in
            *'(NEEDED)'*)
                soname=${line#*\[}
                soname=${soname%\]}
                case "$soname" in
                    libc.so.6) has_libc=true ;;
                    # Debian libc6 provides libm.so.6 and the architecture's dynamic loader; check-glibc.sh checks GLIBC symbol versions.
                    libm.so.6|"${loader##*/}") ;;
                    libgcc_s.so.1) has_libgcc=true ;;
                    *) fail "$name: unexpected DT_NEEDED: $soname" ;;
                esac ;;
            *'(RPATH)'*|*'(RUNPATH)'*) fail "$name: unexpected library search path" ;;
        esac
    done <<< "$dynamic"
    "$has_libc" || fail "$name: missing DT_NEEDED libc.so.6"
done

bash "$repo/scripts/release/check-glibc.sh" "${staged[@]}"
for name in "${bins[@]}"; do
    actual=$("$root/usr/bin/$name" --version)
    [[ $actual == "$name $version" ]] || fail "$name: expected '$name $version', got '$actual'"
done

depends='libc6 (>= 2.36)'
if "$has_libgcc"; then
    depends+=', libgcc-s1'
fi
install -m 0644 -- "$bin_dir/$notice" "$assets/copyright" "$doc/"
install -m 0644 -- "$assets/ddg-agents-host.service" "$user_unit/"
cat > "$root/DEBIAN/control" <<EOF
Package: ddg-agents
Version: $deb_version
Architecture: $arch
Maintainer: DDG Agents contributors <dotdotgod@users.noreply.github.com>
Homepage: https://github.com/dotdotgod/DDG
Section: utils
Priority: optional
Depends: $depends
Description: DDG headless CLI and persistent terminal host
 Includes an opt-in systemd user service. Drain active sessions before manually
 restarting: a cold restart invalidates bridge tokens, can end legacy PTYs, and
 does not replace a surviving terminal server.
EOF

filename=ddg-agents_${version}_${arch}.deb
dpkg-deb --root-owner-group --build "$root" "$work/$filename" >&2
dpkg-deb --info "$work/$filename" >&2
dpkg-deb --contents "$work/$filename" >&2
mv -fT -- "$work/$filename" "$out_dir/$filename"
printf '%s\n' "$out_dir/$filename"
