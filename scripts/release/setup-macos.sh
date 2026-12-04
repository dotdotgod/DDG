#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: $0 [--target-arch arm64|x86_64] [--out-dir DIR] [--use-cache]" >&2
    exit 2
}

[[ $(uname -s) == Darwin ]] || { echo 'Expected a macOS host' >&2; exit 1; }
host_arch=$(uname -m)
case "$host_arch" in
    arm64) zig_arch=aarch64; zig_sha=75f1bc7a1e9852f17ec9a0c1895f767c4ec56d46bc8a834920eece1d0359dd8d ;;
    x86_64) zig_arch=x86_64; zig_sha=9af07b20319fbd0c92ee46ad23e81d6a782b1aaea2cfb8dcbff35f1d2c7ddbb7 ;;
    *) echo "Unsupported macOS host architecture: $host_arch" >&2; exit 1 ;;
esac
target_arch=$host_arch out_dir= use_cache=false
while (($#)); do
    case "$1" in
        --target-arch) [[ -n ${2:-} ]] || usage; target_arch=$2; shift ;;
        --out-dir) [[ -n ${2:-} ]] || usage; out_dir=$2; shift ;;
        --use-cache) use_cache=true ;;
        *) usage ;;
    esac
    shift
done
case "$target_arch" in
    arm64) target=aarch64-macos.11.0 ;;
    x86_64) target=x86_64-macos.11.0 ;;
    *) usage ;;
esac
if [[ -z $out_dir ]]; then
    out_dir=$(mktemp -d "${RUNNER_TEMP:?Pass --out-dir for local setup}/ghostty-vt.XXXXXX")
fi
mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
patch_file=$(cd "$(dirname "$0")" && pwd)/patches/ghostty-vt-1.0.1-macos-min-version.patch
work=$(mktemp -d "$out_dir/.build.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

verify_archive() {
    local archive=$1 arch_info
    arch_info=$(lipo -info "$archive") || return 1
    if [[ $arch_info != "Non-fat file: $archive is architecture: $target_arch" ]]; then
        printf 'Expected a thin %s archive; got: %s\n' "$target_arch" "$arch_info" >&2
        return 1
    fi
    # Inspect in archive order: extracting by name can silently overwrite duplicate members.
    ar -t "$archive" > "$work/members" || return 1
    otool -arch "$target_arch" -l "$archive" > "$work/load-commands" 2> "$work/otool-errors" || return 1
    if [[ -s $work/otool-errors ]]; then
        awk '{ print }' "$work/otool-errors" >&2
        return 1
    fi
    awk -v archive="$archive" '
    function fail(message) { print (member ? member : "archive") ": " message; failed = 1; exit 1 }
    function finish() {
        if (count && (builds != 1 || platforms != 1 || versions != 1))
            fail("expected one LC_BUILD_VERSION with MACOS platform and minos")
    }
    NR == FNR {
        if ($0 !~ /^__\.SYMDEF(_64)?( SORTED)?$/) names[++expected] = $0
        next
    }
    /^[^[:space:]].*\):$/ {
        finish(); member = $0; count++; builds = platforms = versions = active = 0
        if (member != archive "(" names[count] "):") fail("unexpected archive member")
    }
    /^Load command / { active = 0 }
    $1 == "cmd" { active = $2 == "LC_BUILD_VERSION"; if (active) builds++ }
    active && $1 == "platform" {
        platforms++
        if (NF != 2 || ($2 != "1" && $2 != "MACOS")) fail("expected MACOS platform, got " $2)
    }
    active && $1 == "minos" {
        versions++
        if (NF != 2 || $2 !~ /^[0-9]+\.[0-9]+(\.[0-9]+)?$/) fail("invalid minos: " $2)
        split($2, v, ".")
        if (v[1] > 11 || (v[1] == 11 && (v[2] > 0 || v[3] > 0))) fail("minos " $2 " exceeds 11.0")
    }
    END {
        if (failed) exit 1
        finish()
        if (!count || count != expected) fail("expected " (expected + 0) " members, inspected " (count + 0))
        print "Verified " count " archive members: macOS minos <= 11.0"
    }
    ' "$work/members" "$work/load-commands" >&2
}

check_metal() {
    [[ $1 == hit || -n ${GITHUB_ENV:-} ]] || return 0
    if ! xcrun -sdk macosx metal --version; then
        if [[ $1 == hit ]]; then
            echo 'MetalToolchain is required on a cache hit; install it before setup' >&2
            return 1
        fi
        xcodebuild -downloadComponent MetalToolchain
        xcrun -sdk macosx metal --version
    fi
}

export_env() {
    if [[ -n ${GITHUB_ENV:-} ]]; then
        printf 'GHOSTTY_VT_LIB_DIR=%s\nMACOSX_DEPLOYMENT_TARGET=11.0\n' "$out_dir/lib" >> "$GITHUB_ENV"
    else
        printf 'export GHOSTTY_VT_LIB_DIR=%q MACOSX_DEPLOYMENT_TARGET=11.0\n' "$out_dir/lib"
    fi
}

archive_sha() {
    shasum -a 256 < "$1" | awk '{print $1}'
}

cached="$out_dir/lib/libghostty-vt.a"
checksum="$cached.sha256"
if $use_cache; then
    if [[ -f $cached && -f $checksum ]] &&
        actual_sha=$(archive_sha "$cached") &&
        [[ $actual_sha == "$(<"$checksum")" ]] &&
        verify_archive "$cached"; then
        check_metal hit
        echo 'Ghostty VT cache hit'
        export_env
        exit 0
    fi
    if [[ -e $cached || -e $checksum ]]; then
        echo 'Invalid Ghostty VT cache; rebuilding' >&2
        rm -f -- "$cached" "$checksum"
    fi
fi

fetch() {
    curl -fsSL --retry 3 "$1" -o "$2"
    printf '%s  %s\n' "$3" "$2" | shasum -a 256 -c -
}
zig_version=0.17.1
vt_version=1.0.1
vt_url="https://release.files.ghostty.org/libghostty-vt/$vt_version/libghostty-vt-$vt_version"
fetch "https://ziglang.org/download/$zig_version/zig-$zig_arch-macos-$zig_version.tar.xz" "$work/zig.tar.xz" "$zig_sha"
fetch "$vt_url.tar.gz" "$work/vt.tar.gz" 333dfce97641ef9b536bb9e08907ad86abaaada50e8f7417b70d9284adef37aa
fetch "$vt_url-deps.tar.gz" "$work/deps.tar.gz" 91a4e10960a52bf5bf4b15aa2a2cddaff8a89d6cd903d3055bda4fd17de3356d
mkdir "$work/zig" "$work/src" "$work/deps"
tar -xJf "$work/zig.tar.xz" --strip-components=1 -C "$work/zig"
tar -xzf "$work/vt.tar.gz" --strip-components=1 -C "$work/src"
tar -xzf "$work/deps.tar.gz" -C "$work/deps"
patch -d "$work/src" -p1 --batch --forward --fuzz=0 < "$patch_file"

deps="$work/deps"
if [[ -d $deps/p ]]; then
    deps="$deps/p"
elif [[ -d $deps/libghostty-vt-$vt_version-deps/p ]]; then
    deps="$deps/libghostty-vt-$vt_version-deps/p"
elif [[ -d $deps/libghostty-vt-$vt_version-deps ]]; then
    deps="$deps/libghostty-vt-$vt_version-deps"
fi
printf 'Building Ghostty VT %s for %s with Zig ' "$vt_version" "$target"
"$work/zig/zig" version
(
    cd "$work/src"
    ZIG_GLOBAL_CACHE_DIR="$work/zig-global-cache" "$work/zig/zig" build \
        -Dtarget="$target" -Demit-lib-vt -Demit-exe=false -Demit-xcframework=false -Doptimize=ReleaseFast -Dcpu=baseline \
        --system "$deps" --prefix "$work/prefix"
)

archive="$work/prefix/lib/libghostty-vt.a"
verify_archive "$archive"
check_metal build
mkdir -p "$out_dir/lib"
install -m 644 "$archive" "$cached"
if $use_cache; then
    archive_sha "$cached" > "$work/checksum"
    mv -f -- "$work/checksum" "$checksum"
fi
export_env
