package main

import (
	"context"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"testing"

	"github.com/google/uuid"
	"tailscale.com/ipn"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
	"tailscale.com/types/netmap"
)

func TestPreviewDenialDuringDial(t *testing.T) {
	for _, reason := range []string{"needs_login", "peer_removed", "binding_removed"} {
		t.Run(reason, func(t *testing.T) {
			o, org, p := bindFixture(t)
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			started := make(chan struct{})
			release := make(chan struct{})
			defer close(release)
			s := &session{id: p.OperatorSessionID, nodeID: uuid.NewString(), ctx: ctx, cancel: cancel,
				dial: func(ctx context.Context, _, _ string) (net.Conn, error) {
					close(started)
					select {
					case <-ctx.Done():
					case <-release:
					}
					return nil, unavailable
				}}
			o.sessions[s.id] = s
			// An initial incomplete notification must not retire a pending bind.
			starting := ipn.Starting
			o.updateControl(s, &ipn.Notify{State: &starting})
			_, _, v := ipcCall(t, o, "activate_session", p)
			if string(v["result"]) != "true" {
				t.Fatal(v)
			}
			ip := netip.MustParseAddr("100.64.1.2")
			k := key.NewNode().Public()
			self := (&tailcfg.Node{}).View()
			peer := (&tailcfg.Node{ID: 1, Key: k, Addresses: []netip.Prefix{netip.PrefixFrom(ip, 32)}, Tags: []string{tag("host", org.OrganizationID)}}).View()
			running := ipn.Running
			o.updateControl(s, &ipn.Notify{State: &running, NetMap: &netmap.NetworkMap{SelfNode: self, Peers: []tailcfg.NodeView{peer}}})
			b := binding{route{uuid.NewString(), "web", "http", 80, true}, target{uuid.NewString(), uuid.NewString(), 1, k, ip}, "web"}
			if err := o.syncRoutes(p, []binding{b}, httptest.NewRecorder()); err != nil {
				t.Fatal(err)
			}
			host, _ := previewAuthority("web", b.ExposureID, s.nodeID, o.port)
			request := func() int {
				w := httptest.NewRecorder()
				o.ServeHTTP(w, httptest.NewRequest(http.MethodGet, "http://"+host+"/", nil))
				return w.Code
			}
			status := make(chan int, 1)
			go func() { status <- request() }()
			waitBindTest(t, started)
			switch reason {
			case "needs_login":
				needsLogin := ipn.NeedsLogin
				o.updateControl(s, &ipn.Notify{State: &needsLogin})
			case "peer_removed":
				o.updateControl(s, &ipn.Notify{NetMap: &netmap.NetworkMap{SelfNode: self}})
			case "binding_removed":
				if err := o.syncRoutes(p, nil, httptest.NewRecorder()); err != nil {
					t.Fatal(err)
				}
			}
			if got := waitBindTest(t, status); got != http.StatusForbidden {
				t.Fatalf("racing request: %d, want 403", got)
			}
			if got := request(); got != http.StatusForbidden {
				t.Fatalf("new request: %d, want 403", got)
			}
		})
	}
}
