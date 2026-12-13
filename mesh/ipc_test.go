package main

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"net"
	"net/netip"
	"path/filepath"
	"testing"
	"time"

	"github.com/google/uuid"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
)

func TestOrgSwitchDrainsBeforePublishingEpoch(t *testing.T) {
	o := newOperator(t.Context(), t.TempDir(), 18080)
	o.org = organization{"https://fixture.test", uuid.NewString(), uuid.NewString(), "personal"}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	k := key.NewNode().Public()
	ip := netip.MustParseAddr("100.64.1.2")
	n := (&tailcfg.Node{ID: 1, Key: k, Addresses: []netip.Prefix{netip.PrefixFrom(ip, 32)}, Tags: []string{tag("host", o.org.OrganizationID)}}).View()
	began, cancelled, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	a, b := net.Pipe()
	defer b.Close()
	s := &session{id: uuid.NewString(), ctx: ctx, cancel: cancel, active: true, control: control{ready: true, self: (&tailcfg.Node{}).View(), peers: map[key.NodePublic]tailcfg.NodeView{k: n}}, streams: map[*opStream]bool{&opStream{Conn: a}: true}}
	s.dial = func(ctx context.Context, _, _ string) (net.Conn, error) {
		close(began)
		<-ctx.Done()
		close(cancelled)
		<-release
		return nil, ctx.Err()
	}
	o.sessions[s.id] = s
	done := make(chan error, 1)
	go func() {
		_, err := o.dial(t.Context(), s, target{HeadscaleNodeID: 1, NodePublicKey: k, MeshIP: ip}, nil)
		done <- err
	}()
	select {
	case <-began:
	case <-time.After(time.Second):
		t.Fatal("dial did not start")
	}
	epoch := uint64(0)
	next := o.org
	next.OrganizationID = uuid.NewString()
	switched := make(chan error, 1)
	go func() { _, err := o.switchOrg(o.boot, &epoch, next); switched <- err }()
	select {
	case <-cancelled:
	case <-time.After(time.Second):
		close(release)
		t.Fatal("switch did not cancel the dial")
	}
	state := o.status()
	close(release)
	if state["state"] != "switching" || state["epoch"] != epoch {
		t.Error(state)
	}
	if err := <-done; err == nil {
		t.Fatal("pending dial survived")
	}
	if err := <-switched; err != nil {
		t.Fatal(err)
	}
	eof(t, b)
	if state = o.status(); state["epoch"] != epoch+1 || state["state"] != "active" {
		t.Fatal(state)
	}
}

func TestPrivateOperatorIPC(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	dir := filepath.Join(t.TempDir(), "run")
	if e := privateDir(dir); e != nil {
		t.Fatal(e)
	}
	path := filepath.Join(dir, "mesh-operator.sock")
	l, e := listenIPC(path)
	if e != nil {
		t.Fatal(e)
	}
	defer l.Close()
	o := newOperator(ctx, dir, 18080)
	defer o.drain()
	go serveIPC(ctx, l, o.ipc)
	call := func(raw string) map[string]any {
		t.Helper()
		c, e := dialPublic(ctx, path)
		if e != nil {
			t.Fatal(e)
		}
		defer c.Close()
		c.SetDeadline(time.Now().Add(3 * time.Second))
		if _, e = io.WriteString(c, raw+"\n"); e != nil {
			t.Fatal(e)
		}
		var r map[string]any
		if e = readFrame(bufio.NewReader(c), &r); e != nil {
			t.Fatal(e)
		}
		return r
	}
	r := call(`{"method":"status","params":{}}`)
	status := r["result"].(map[string]any)
	if len(status) != 4 || status["daemonBootId"] != o.boot || status["hasActiveOrg"] != false {
		t.Fatal(status)
	}
	req := map[string]any{"method": "switch_org", "params": map[string]any{"expectedDaemonBootId": o.boot, "expectedEpoch": 0, "cloudOrigin": "https://fixture.test", "accountId": "00000000-0000-0000-0000-000000000001", "organizationId": "00000000-0000-0000-0000-000000000002", "orgKind": "personal"}}
	b, _ := json.Marshal(req)
	r = call(string(b))
	if r["result"].(map[string]any)["epoch"] != float64(1) {
		t.Fatal(r)
	}
	if r = call(string(b)); r["error"] != "stale_context" {
		t.Fatal(r)
	}
	if r = call(`{"method":"status","params":null}`); r["error"] != "invalid_request" {
		t.Fatal(r)
	}
}
