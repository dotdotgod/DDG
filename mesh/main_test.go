package main

import (
	"context"
	"io"
	"strings"
	"testing"
	"time"
)

func TestHostBootstrap(t *testing.T) {
	valid := `{"authKey":"fixture","stateKey":"` + fixtureStateKeyHex + `"}`
	for _, tc := range []struct {
		name, input, auth string
		ok                bool
	}{
		{"valid", valid + "\n", "fixture", true},
		{"empty auth", strings.Replace(valid, "fixture", "", 1) + "\n", "", true},
		{"limit", valid + strings.Repeat(" ", maxHostBootstrap-len(valid)-1) + "\n", "fixture", true},
		{"empty", "", "", false},
		{"missing LF", valid, "", false},
		{"trailing bytes", valid + "\nx", "", false},
		{"second line", valid + "\n\n", "", false},
		{"unknown field", valid[:len(valid)-1] + `,"extra":true}` + "\n", "", false},
		{"missing auth", `{"stateKey":"` + fixtureStateKeyHex + `"}` + "\n", "", false},
		{"missing state key", `{"authKey":""}` + "\n", "", false},
		{"uppercase", strings.Replace(valid, fixtureStateKeyHex, strings.ToUpper(fixtureStateKeyHex), 1) + "\n", "", false},
		{"non-hex", strings.Replace(valid, fixtureStateKeyHex, fixtureStateKeyHex[:63]+"g", 1) + "\n", "", false},
		{"short", strings.Replace(valid, fixtureStateKeyHex, fixtureStateKeyHex[:63], 1) + "\n", "", false},
		{"oversize", valid + strings.Repeat(" ", maxHostBootstrap-len(valid)) + "\n", "", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var key [32]byte
			auth, err := readHostBootstrap(t.Context(), strings.NewReader(tc.input), &key)
			if tc.ok {
				if err != nil || auth != tc.auth || key != *fixtureStateKey() {
					t.Fatal("valid bootstrap was not decoded")
				}
			} else if err != invalid || auth != "" || key != [32]byte{} {
				t.Fatal("invalid bootstrap was not rejected cleanly")
			}
		})
	}
}

func TestHostBootstrapRequiresEOFBeforeDeadline(t *testing.T) {
	r, w := io.Pipe()
	defer r.Close()
	defer w.Close()
	go io.WriteString(w, `{"authKey":"","stateKey":"`+fixtureStateKeyHex+`"}`+"\n")
	ctx, cancel := context.WithTimeout(t.Context(), 50*time.Millisecond)
	defer cancel()
	var key [32]byte
	if auth, err := readHostBootstrap(ctx, r, &key); err != invalid || auth != "" || key != [32]byte{} {
		t.Fatal("bootstrap without EOF was not rejected")
	}
}
