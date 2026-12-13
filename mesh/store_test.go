package main

import (
	"bytes"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"testing"

	"tailscale.com/ipn"
)

const fixtureStateKeyHex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

func fixtureStateKey() *[32]byte {
	b, _ := hex.DecodeString(fixtureStateKeyHex)
	key := [32]byte(b)
	return &key
}

func stateDir(t *testing.T) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "node")
	if err := privateDir(dir); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestEncryptedStoreRoundTrip(t *testing.T) {
	dir := stateDir(t)
	path := filepath.Join(dir, stateFile)
	key := fixtureStateKey()
	aad := "ddg-mesh-state-v1|host|org|machine|node"
	st, err := openEncryptedFileStore(dir, key, aad)
	if err != nil {
		t.Fatal(err)
	}
	if b, err := st.ReadState("missing"); b != nil || err != ipn.ErrStateNotExist {
		t.Fatalf("missing: %v, %v", b, err)
	}
	readFile := func() []byte {
		t.Helper()
		b, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	initial := readFile()
	const id = "private-state-fixture"
	v := []byte{0, 1, 2, 255}
	if err := st.WriteState(id, v); err != nil {
		t.Fatal(err)
	}
	v[0] = 42
	b, err := st.ReadState(id)
	if err != nil || !bytes.Equal(b, []byte{0, 1, 2, 255}) {
		t.Fatalf("read: %v, %v", b, err)
	}
	b[0] = 42
	written := readFile()
	if !bytes.HasPrefix(written, []byte("DDGM\x01")) || bytes.Contains(written, []byte(id)) || bytes.Equal(initial[5:17], written[5:17]) {
		t.Fatal("wrong envelope or nonce reuse")
	}
	if err := checkPrivate(path, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(filepath.Join(dir, "tailscaled.state")); !os.IsNotExist(err) {
		t.Fatalf("unexpected plaintext state: %v", err)
	}
	reopened, err := openEncryptedFileStore(dir, key, aad)
	if err != nil {
		t.Fatal(err)
	}
	for _, store := range []*encryptedFileStore{st, reopened} {
		a, err := store.ReadState(id)
		if err != nil || !bytes.Equal(a, []byte{0, 1, 2, 255}) {
			t.Fatalf("state not preserved: %v, %v", a, err)
		}
	}

	// Force a replacement failure and confirm the in-memory state is not committed.
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0700); err != nil {
		t.Fatal(err)
	}
	if err := st.WriteState(id, []byte("uncommitted")); err == nil {
		t.Fatal("replaced a directory")
	}
	if a, err := st.ReadState(id); err != nil || !bytes.Equal(a, []byte{0, 1, 2, 255}) {
		t.Fatalf("uncommitted state became visible: %v, %v", a, err)
	}
	if files, err := os.ReadDir(dir); err != nil || len(files) != 1 {
		t.Fatalf("temp file leaked: %v, %v", files, err)
	}
}

func TestEncryptedStoreRejectsInvalidState(t *testing.T) {
	dir := stateDir(t)
	path := filepath.Join(dir, stateFile)
	key := fixtureStateKey()
	const aad = "ddg-mesh-state-v1|op|https://cloud.example|account|org|session|node"
	st, err := openEncryptedFileStore(dir, key, aad)
	if err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	wrongKey := *key
	wrongKey[0] ^= 1
	flip := func(i int) []byte {
		b := bytes.Clone(data)
		b[i] ^= 1
		return b
	}
	badJSON := st.aead.Seal(bytes.Clone(data[:17]), data[5:17], []byte("null"), []byte(aad))
	for _, tc := range []struct {
		name string
		data []byte
		key  *[32]byte
		aad  string
	}{
		{"wrong key", data, &wrongKey, aad},
		{"wrong scope", data, key, aad + "2"},
		{"magic", flip(0), key, aad},
		{"version", flip(4), key, aad},
		{"nonce", flip(5), key, aad},
		{"tag", flip(len(data) - 1), key, aad},
		{"truncated", data[:32], key, aad},
		{"empty", nil, key, aad},
		{"oversize", append(bytes.Clone(data), make([]byte, maxStateSize)...), key, aad},
		{"not a map", badJSON, key, aad},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.WriteFile(path, tc.data, 0600); err != nil {
				t.Fatal(err)
			}
			if _, err := openEncryptedFileStore(dir, tc.key, tc.aad); err != unavailable {
				t.Fatalf("open: %v", err)
			}
			if after, err := os.ReadFile(path); err != nil || !bytes.Equal(after, tc.data) {
				t.Fatal("failed open replaced state")
			}
		})
	}
}

func TestOpenNodeRejectsPlaintextAndInsecureLeftovers(t *testing.T) {
	for _, name := range []string{"plaintext", "plaintext directory", "plaintext dangling symlink", "insecure encrypted state", "insecure leftover"} {
		t.Run(name, func(t *testing.T) {
			dir := stateDir(t)
			plain := filepath.Join(dir, "tailscaled.state")
			var err error
			switch name {
			case "plaintext":
				err = os.WriteFile(plain, []byte("{}"), 0600)
			case "plaintext directory":
				err = os.Mkdir(plain, 0700)
			case "plaintext dangling symlink":
				if runtime.GOOS == "windows" {
					t.Skip("symlink creation may require privileges")
				}
				err = os.Symlink(filepath.Join(dir, "missing"), plain)
			case "insecure encrypted state", "insecure leftover":
				if runtime.GOOS == "windows" {
					t.Skip("Unix mode fixture")
				}
				file := stateFile
				if name == "insecure leftover" {
					file += ".tmp-test"
				}
				path := filepath.Join(dir, file)
				if err := os.WriteFile(path, []byte("{}"), 0600); err != nil {
					t.Fatal(err)
				}
				err = os.Chmod(path, 0644)
			}
			if err != nil {
				t.Fatal(err)
			}
			if name != "insecure leftover" {
				if _, err := openEncryptedFileStore(dir, fixtureStateKey(), "scope"); err == nil {
					t.Fatal("store opened despite prohibited entry")
				}
			}
			if _, _, _, err := openNode(t.Context(), dir, nodeConfig{}, fixtureStateKey(), "scope"); err != denied && err != unavailable {
				t.Fatalf("openNode: %v", err)
			}
			if name != "insecure encrypted state" {
				if _, err := os.Lstat(filepath.Join(dir, stateFile)); !os.IsNotExist(err) {
					t.Fatalf("encrypted state was created: %v", err)
				}
			}
		})
	}
}

func TestEncryptedStoreConcurrentState(t *testing.T) {
	st, err := openEncryptedFileStore(stateDir(t), fixtureStateKey(), "scope")
	if err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	for i := range 8 {
		wg.Go(func() {
			id := ipn.StateKey(fmt.Sprint(i))
			if err := st.WriteState(id, []byte(id)); err != nil {
				t.Error(err)
			}
			if b, err := st.ReadState(id); err != nil || string(b) != string(id) {
				t.Errorf("state %s: %q, %v", id, b, err)
			}
		})
	}
	wg.Wait()
}
