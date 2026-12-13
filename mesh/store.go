package main

import (
	"bytes"
	"crypto/aes"
	"crypto/cipher"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"maps"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"tailscale.com/ipn"
)

const (
	stateFile      = "tailscaled.state.enc"
	stateHeader    = "DDGM\x01"
	stateNonceSize = 12
	maxStateSize   = 4 << 20
)

// Decode directly into a caller-owned buffer, clearing it even on partial failure.
func decodeStateKey(s string, dst *[32]byte) error {
	if len(s) != 2*len(dst) || strings.ContainsAny(s, "ABCDEF") {
		clear(dst[:])
		return invalid
	}
	if _, err := hex.Decode(dst[:], []byte(s)); err != nil {
		clear(dst[:])
		return invalid
	}
	return nil
}

func rejectPlaintextState(dir string) error {
	_, err := os.Lstat(filepath.Join(dir, "tailscaled.state"))
	if err == nil {
		return denied
	}
	if !errors.Is(err, os.ErrNotExist) {
		return unavailable
	}
	return nil
}

type encryptedFileStore struct {
	mu     sync.RWMutex
	state  map[ipn.StateKey][]byte
	path   string
	aad    []byte
	aead   cipher.AEAD
	failed bool // A replacement with unconfirmed durability must not be overwritten from stale state.
}

var _ ipn.StateStore = (*encryptedFileStore)(nil)

// dir must already be private. The caller owns and clears key.
func openEncryptedFileStore(dir string, key *[32]byte, aad string) (*encryptedFileStore, error) {
	if err := rejectPlaintextState(dir); err != nil {
		return nil, err
	}
	block, err := aes.NewCipher(key[:])
	if err != nil {
		return nil, unavailable
	}
	aead, err := cipher.NewGCM(block)
	if err != nil {
		return nil, unavailable
	}
	st := &encryptedFileStore{path: filepath.Join(dir, stateFile), aad: []byte(aad), aead: aead, state: make(map[ipn.StateKey][]byte)}
	if err := checkPrivate(st.path, 0600); errors.Is(err, os.ErrNotExist) {
		// Verify that fresh state can be committed before tsnet starts joining.
		if err := st.commit(st.state); err != nil {
			return nil, err
		}
		return st, nil
	} else if err != nil {
		return nil, unavailable
	}
	f, err := os.Open(st.path)
	if err != nil {
		return nil, unavailable
	}
	defer f.Close()
	data, err := io.ReadAll(io.LimitReader(f, maxStateSize+1))
	nonceEnd := len(stateHeader) + stateNonceSize
	if err != nil || len(data) > maxStateSize || len(data) < nonceEnd+aead.Overhead() || !bytes.HasPrefix(data, []byte(stateHeader)) {
		return nil, unavailable
	}
	plain, err := aead.Open(nil, data[len(stateHeader):nonceEnd], data[nonceEnd:], st.aad)
	defer clear(plain)
	if err != nil || json.Unmarshal(plain, &st.state) != nil || st.state == nil {
		return nil, unavailable
	}
	return st, nil
}

func (st *encryptedFileStore) ReadState(id ipn.StateKey) ([]byte, error) {
	st.mu.RLock()
	defer st.mu.RUnlock()
	if st.failed {
		return nil, unavailable
	}
	v, ok := st.state[id]
	if !ok {
		return nil, ipn.ErrStateNotExist
	}
	return bytes.Clone(v), nil
}

func (st *encryptedFileStore) WriteState(id ipn.StateKey, bs []byte) error {
	st.mu.Lock()
	defer st.mu.Unlock()
	if st.failed {
		return unavailable
	}
	next := maps.Clone(st.state)
	next[id] = bytes.Clone(bs)
	if err := st.commit(next); err != nil {
		return err
	}
	st.state = next
	return nil
}

func (st *encryptedFileStore) commit(state map[ipn.StateKey][]byte) error {
	dir := filepath.Dir(st.path)
	if err := rejectPlaintextState(dir); err != nil {
		return err
	}
	if checkPrivate(dir, os.ModeDir|0700) != nil {
		return unavailable
	}
	plain, err := json.Marshal(state)
	defer clear(plain)
	if err != nil || len(plain) > maxStateSize-len(stateHeader)-stateNonceSize-st.aead.Overhead() {
		return unavailable
	}
	var nonce [stateNonceSize]byte
	if _, err := rand.Read(nonce[:]); err != nil {
		return unavailable
	}
	data := st.aead.Seal(append([]byte(stateHeader), nonce[:]...), nonce[:], plain, st.aad)
	tmp := filepath.Join(dir, stateFile+".tmp-"+rand.Text())
	f, err := os.OpenFile(tmp, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return unavailable
	}
	defer os.Remove(tmp)
	if err = checkPrivate(tmp, 0600); err == nil {
		if _, err = f.Write(data); err == nil {
			err = f.Sync()
		}
	}
	closeErr := f.Close()
	if err != nil || closeErr != nil || replaceStateFile(tmp, st.path) != nil {
		return unavailable
	}
	syncErr := syncStateDir(dir)
	if checkPrivate(st.path, 0600) != nil || syncErr != nil {
		st.failed = true
		return unavailable
	}
	return nil
}
