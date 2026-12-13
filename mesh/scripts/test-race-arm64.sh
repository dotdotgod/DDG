#!/bin/sh
set -eu
umask 077
mesh=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
work=$(mktemp -d "$(CDPATH= cd /tmp && pwd -P)/mesh-race.XXXXXX")
trap 'chmod -R u+w "$work" && rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
export GOTOOLCHAIN=go1.25.5 GOMAXPROCS=2 GOWORK=off GOENV=off
unset GOFLAGS GOOS GOARCH
export TMPDIR="$work" GOCACHE="$work/cache" GOMODCACHE="$work/mod" GOPATH="$work/gopath"

check() {
    printf '%s  %s\n' "$1" "$2" | shasum -a 256 -c
}

mkdir "$work/mesh"
cp -R "$mesh"/*.go "$mesh/go.mod" "$mesh/go.sum" "$mesh/testdata" "$work/mesh/"
cd "$work/mesh"
[ "$(go env GOVERSION GOARCH)" = "$(printf 'go1.25.5\narm64')" ] || { echo 'Go 1.25.5 on arm64 required' >&2; exit 1; }
go version
gvisor=v0.0.0-20250205023644-9414b50a5633
[ "$(go list -mod=readonly -m gvisor.dev/gvisor)" = "gvisor.dev/gvisor $gvisor" ]
[ "$(go list -mod=readonly -m tailscale.com)" = 'tailscale.com v1.94.1' ]
# Go 1.25.5 rejects overlays under GOMODCACHE. Vendor only this disposable copy.
go mod vendor
cmp "$mesh/go.mod" go.mod
cmp "$mesh/go.sum" go.sum
grep -Fx "# gvisor.dev/gvisor $gvisor" vendor/modules.txt
grep -Fx '# tailscale.com v1.94.1' vendor/modules.txt
asm=pkg/sync/race_arm64.s
original="$(go list -mod=vendor -f '{{.Dir}}' gvisor.dev/gvisor/pkg/sync)/race_arm64.s"
stock="$GOMODCACHE/gvisor.dev/gvisor@$gvisor/$asm"
original_hash=57f050dbe524b2c9bb4f4de2d2d34299dccee5af6655c94afc8e1d821671c396
check "$original_hash" "$stock"
check "$original_hash" "$original"
patch -o "$work/race_arm64.s" "$original" "$mesh/testdata/gvisor-arm64-race.patch"
check c19cd0264647aef8f44e7269cf7c40ef91924e6391f40c73ce2e7397e281c32e "$work/race_arm64.s"
printf '{"Replace":{"%s":"%s"}}\n' "$original" "$work/race_arm64.s" > "$work/overlay.json"

echo 'GOMAXPROCS=2 go test -mod=vendor -overlay=<private>/overlay.json -race -count=3 -o <private>/mesh.test ./...'
test_status=0
go test -mod=vendor -overlay="$work/overlay.json" -race -count=3 -o "$work/mesh.test" ./... || test_status=$?
# Verify the binary that actually ran used the patched MOVD (ARM64 opcode f9400fe2).
go tool objdump -s '^gvisor.dev/gvisor/pkg/sync.RaceUncheckedAtomicCompareAndSwapUintptr\.abi0$' "$work/mesh.test" > "$work/objdump"
grep -E 'f9400fe2[[:space:]]+MOVD 24\(RSP\), R2' "$work/objdump"
check "$original_hash" "$original"
check "$original_hash" "$stock"
exit "$test_status"
