package main

import (
	"io"
	"net"
	"net/netip"
	"testing"
	"time"

	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
)

func TestLeaseOrdering(t *testing.T) {
	h := newHost("org", "machine", "")
	k := key.NewNode().Public()
	l := lease{Boot: h.boot, Generation: 1, Seq: 2, Started: 0, Verdict: "Active", Keys: []key.NodePublic{k}}
	if err := h.applyLease(l); err != nil {
		t.Fatal(err)
	}
	l.Seq--
	l.Verdict = "DefinitiveRevoked"
	if err := h.applyLease(l); err != stale {
		t.Fatal(err)
	}
	if !h.allowed[k] || time.Until(h.deadline) > 30*time.Second {
		t.Fatal("lease changed")
	}
}

// Backdate the request to exercise the real monotonic timer without sleeping 30s.
func TestTransientLeaseKeepsStreamsUntilConfirmedExpiry(t *testing.T) {
	h := newHost("org", "machine", "")
	h.origin = time.Now().Add(-28 * time.Second)
	h.enabled = true
	k := key.NewNode().Public()
	ip := netip.MustParseAddr("100.64.0.1")
	h.control = control{ready: true, self: (&tailcfg.Node{}).View(), peers: map[key.NodePublic]tailcfg.NodeView{k: (&tailcfg.Node{Key: k, Addresses: []netip.Prefix{netip.PrefixFrom(ip, 32)}, Tags: []string{tag("op", h.org)}}).View()}}
	l := lease{Boot: h.boot, Generation: 1, Seq: 2, Verdict: "Active", Keys: []key.NodePublic{k}}
	if err := h.applyLease(l); err != nil {
		t.Fatal(err)
	}
	a, b := net.Pipe()
	defer a.Close()
	defer b.Close()
	// Model a stream already admitted before the outage.
	h.stateMu.Lock()
	h.streams[a] = hostStream{conn: a, peer: k, ip: ip}
	deadline, confirmed := h.deadline, h.last
	h.stateMu.Unlock()
	l.Seq++
	l.Started = time.Since(h.origin).Nanoseconds()
	l.Verdict = "TransientError"
	l.Keys = nil
	if err := h.applyLease(l); err != nil {
		t.Fatal(err)
	}
	h.stateMu.Lock()
	retained := h.deadline.Equal(deadline) && h.last.Equal(confirmed) && h.allowed[k] && len(h.streams) == 1
	h.stateMu.Unlock()
	if !retained {
		t.Fatal("transient error changed confirmed authorization or removed the stream")
	}
	go func() { io.Copy(a, a) }()
	echo(t, b)
	other, client := net.Pipe()
	defer other.Close()
	defer client.Close()
	if _, err := h.admit(t.Context(), other, k, ip, nil); err != denied {
		t.Fatalf("new stream during outage: %v", err)
	}
	l.Seq--
	l.Verdict = "Active"
	l.Keys = []key.NodePublic{k}
	if err := h.applyLease(l); err != stale {
		t.Fatalf("stale Active during outage: %v", err)
	}
	eof(t, b)
	if time.Now().Before(deadline) {
		t.Fatal("closed before request-based deadline")
	}
	h.stateMu.Lock()
	n := len(h.streams)
	h.stateMu.Unlock()
	if n != 0 {
		t.Fatal("expired stream still registered")
	}
	l.Seq--
	if err := h.applyLease(l); err != stale {
		t.Fatal(err)
	}
	l.Generation++
	l.Seq = 1
	l.Started = 0
	if err := h.applyLease(l); err != nil {
		t.Fatal(err)
	}
	if !h.deadline.IsZero() {
		t.Fatal("expired request resurrected lease")
	}
	l.Boot = "old-boot"
	if err := h.applyLease(l); err != stale {
		t.Fatal(err)
	}
}

func TestLeaseInvalidationClosesWithoutWaitingForExpiry(t *testing.T) {
	for _, verdict := range []string{"DefinitiveRevoked", "TransientError", "Active"} {
		t.Run(verdict, func(t *testing.T) {
			h := newHost("org", "machine", "")
			h.enabled = true
			k := key.NewNode().Public()
			ip := netip.MustParseAddr("100.64.0.1")
			h.control = control{ready: true, self: (&tailcfg.Node{}).View(), peers: map[key.NodePublic]tailcfg.NodeView{k: (&tailcfg.Node{Key: k, Addresses: []netip.Prefix{netip.PrefixFrom(ip, 32)}, Tags: []string{tag("op", h.org)}}).View()}}
			l := lease{Boot: h.boot, Generation: 1, Seq: 1, Verdict: "Active", Keys: []key.NodePublic{k}}
			if err := h.applyLease(l); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() {
				h.stateMu.Lock()
				defer h.stateMu.Unlock()
				if h.timer != nil {
					h.timer.Stop()
				}
			})
			a, b := net.Pipe()
			defer a.Close()
			defer b.Close()
			if _, err := h.admit(t.Context(), a, k, ip, nil); err != nil {
				t.Fatal(err)
			}
			if verdict != "DefinitiveRevoked" {
				l.Generation++
			}
			l.Seq++
			l.Verdict = verdict
			l.Started = time.Since(h.origin).Nanoseconds()
			if err := h.applyLease(l); err != nil {
				t.Fatal(err)
			}
			eof(t, b)
			if l.Generation > 1 {
				l.Generation--
				l.Seq++
				if err := h.applyLease(l); err != stale {
					t.Fatalf("old generation: %v", err)
				}
			}
		})
	}
}

func TestCloudOriginPolicy(t *testing.T) {
	for _, s := range []string{"HTTPS://A.Example/", "https://a.example:443", "http://127.0.0.1:8084", "http://[::1]:8084", "HTTP://LOCALHOST:8084/", "http://localhost"} {
		if !cloudOriginOK(s) {
			t.Errorf("rejected %s", s)
		}
	}
	for _, s := range []string{"http://a.example", "http://127.0.0.2", "http://127.1", "http://2130706433", "http://localhost.example", "http://localhost.", "http://[::ffff:127.0.0.1]", "http://[0:0:0:0:0:0:0:1]", "https://name:pass@a.example", "https://a.example/path", "https://a.example/?q=1", "https://a.example/?", "https://a.example/#", "https://a.example:0", "https://a.example:65536", "https://", "http://::1"} {
		if cloudOriginOK(s) {
			t.Errorf("accepted %s", s)
		}
	}
}

func TestPreviewAuthorityUsesBothIDs(t *testing.T) {
	a, err := previewAuthority("web", "00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002", 18080)
	if err != nil || a != "web-aaaaaaaaaaaaaaaaaaaaaaaaae-aaaaaaaaaaaaaaaaaaaaaaaaai.localhost:18080" {
		t.Fatalf("%q %v", a, err)
	}
}
