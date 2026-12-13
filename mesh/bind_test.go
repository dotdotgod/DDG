package main

import (
	"bufio"
	"context"
	"encoding/json"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
	"tailscale.com/client/local"
	"tailscale.com/tsnet"
)

func TestOrgSwitchFencesStalledBind(t *testing.T) {
	o, org, p := bindFixture(t)
	meshID := uuid.NewString()
	// Return a real, already-started node late, despite join cancellation.
	url, _ := nodeFixture(t)
	node, lc, info := testNode(t, o.dir, url, "late")
	listener, err := node.Listen("tcp", ":41600")
	if err != nil {
		t.Fatal(err)
	}
	started, release := stallBind(t, o, node, lc, info)
	bind := func(p scope, meshID string) <-chan error {
		done := make(chan error, 1)
		go func() { _, err := o.bind(t.Context(), p, meshID, nodeConfig{}, fixtureStateKey()); done <- err }()
		return done
	}
	bound := bind(p, meshID)
	join := waitBindTest(t, started)
	deadline, ok := join.Deadline()
	if !ok || time.Until(deadline) <= 0 || time.Until(deadline) > 30*time.Second {
		t.Fatalf("join deadline: %v", deadline)
	}

	oldLifetime := o.lifetime
	next := org
	next.OrganizationID = uuid.NewString()
	switched := make(chan error, 1)
	go func() { _, err := o.switchOrg(o.boot, p.Epoch, next); switched <- err }()
	waitBindTest(t, join.Done())
	if state := o.status(); state["state"] != "switching" || state["epoch"] != *p.Epoch || state["hasActiveOrg"] != false {
		t.Fatal(state)
	}
	_, _, ack := ipcCall(t, o, "activate_session", p)
	if string(ack["error"]) != `"stale_context"` {
		t.Fatal(ack)
	}
	if err := waitBindTest(t, bind(p, uuid.NewString())); err != stale {
		t.Fatalf("old epoch bind: %v", err)
	}
	release()
	if err := waitBindTest(t, switched); err != nil {
		t.Fatal(err)
	}
	accepted := make(chan error, 1)
	go func() {
		c, err := listener.Accept()
		if err == nil {
			c.Close()
		}
		accepted <- err
	}()
	if err := waitBindTest(t, accepted); err == nil {
		t.Fatal("late node listener stayed open")
	}
	if err := waitBindTest(t, bound); err != stale {
		t.Fatalf("late bind: %v", err)
	}
	if len(oldLifetime.pendingBinds) != 0 || len(o.sessions) != 0 {
		t.Fatal("old bind reservation or session survived the switch")
	}
	if state := o.status(); state["state"] != "active" || state["epoch"] != *p.Epoch+1 {
		t.Fatal(state)
	}
}

func TestIPCDisconnectCancelsBind(t *testing.T) {
	o, _, p := bindFixture(t)
	path := filepath.Join(t.TempDir(), "op.sock")
	l, err := listenIPC(path)
	if err != nil {
		t.Fatal(err)
	}
	defer l.Close()
	meshID := uuid.NewString()
	started, release := stallBind(t, o, nil, nil, nodeInfo{})
	served := make(chan error, 1)
	go serveIPC(t.Context(), l, func(ctx context.Context, method string, raw json.RawMessage, c net.Conn, r *bufio.Reader) error {
		err := o.ipc(ctx, method, raw, c, r)
		served <- err
		return err
	})
	c, err := dialPublic(t.Context(), path)
	c = opened(t, c, err)
	if err := json.NewEncoder(c).Encode(map[string]any{"method": "bind_session", "params": struct {
		scope
		MeshNodeID string
		StateKey   string `json:"stateKey"`
		nodeConfig
	}{p, meshID, fixtureStateKeyHex, nodeConfig{ControlURL: "https://fixture.test"}}}); err != nil {
		t.Fatal(err)
	}
	join := waitBindTest(t, started)
	other := p
	other.OperatorSessionID = uuid.NewString()
	for _, pair := range []struct {
		p      scope
		meshID string
	}{{p, meshID}, {p, uuid.NewString()}, {other, meshID}} {
		duplicate := make(chan error, 1)
		go func() {
			_, err := o.bind(t.Context(), pair.p, pair.meshID, nodeConfig{}, fixtureStateKey())
			duplicate <- err
		}()
		if err := waitBindTest(t, duplicate); err != denied {
			t.Fatalf("duplicate reservation: %v", err)
		}
	}

	c.Close()
	waitBindTest(t, join.Done())
	release()
	if err := waitBindTest(t, served); err != stale {
		t.Fatalf("disconnected bind: %v", err)
	}

	// The same pair can retry: no pending slot and no published session.
	if _, err := o.bind(t.Context(), p, meshID, nodeConfig{}, fixtureStateKey()); err != unavailable {
		t.Fatalf("retry after disconnect: %v", err)
	}
}

func TestOperatorBindValidatesStateKeyAndScope(t *testing.T) {
	o, _, p := bindFixture(t)
	meshID := uuid.NewString()
	calls := make(chan string, 1)
	o.openNode = func(_ context.Context, _ string, _ nodeConfig, key *[32]byte, aad string) (*tsnet.Server, *local.Client, nodeInfo, error) {
		if *key != *fixtureStateKey() {
			t.Error("unexpected decoded key")
		}
		calls <- aad
		return nil, nil, nodeInfo{}, unavailable
	}
	for _, key := range []string{"", strings.ToUpper(fixtureStateKeyHex), fixtureStateKeyHex[:63], fixtureStateKeyHex} {
		_, _, reply := ipcCall(t, o, "bind_session", struct {
			scope
			MeshNodeID string
			StateKey   string `json:"stateKey,omitempty"`
			nodeConfig
		}{p, meshID, key, nodeConfig{ControlURL: "https://fixture.test"}})
		want := `"invalid_request"`
		if key == fixtureStateKeyHex {
			want = `"unavailable"`
		}
		if string(reply["error"]) != want || len(reply) != 1 {
			t.Fatal("unexpected bind reply")
		}
	}
	wantAAD := strings.Join([]string{"ddg-mesh-state-v1", "op", p.CloudOrigin, p.AccountID, p.OrganizationID, p.OperatorSessionID, meshID}, "|")
	if got := waitBindTest(t, calls); got != wantAAD {
		t.Fatalf("operator AAD: %q", got)
	}
}

func bindFixture(t *testing.T) (*operator, organization, scope) {
	t.Helper()
	o := newOperator(t.Context(), t.TempDir(), 18080)
	t.Cleanup(o.drain)
	org := organization{"https://fixture.test", uuid.NewString(), uuid.NewString(), "personal"}
	zero := uint64(0)
	if _, err := o.switchOrg(o.boot, &zero, org); err != nil {
		t.Fatal(err)
	}
	return o, org, scopeFor(o, &session{id: uuid.NewString()})
}

func stallBind(t *testing.T, o *operator, node *tsnet.Server, lc *local.Client, info nodeInfo) (<-chan context.Context, func()) {
	t.Helper()
	started := make(chan context.Context, 8)
	release := make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	t.Cleanup(unblock)
	o.openNode = func(ctx context.Context, _ string, _ nodeConfig, _ *[32]byte, _ string) (*tsnet.Server, *local.Client, nodeInfo, error) {
		started <- ctx
		<-release
		if node == nil {
			return nil, nil, nodeInfo{}, unavailable
		}
		return node, lc, info, nil
	}
	return started, unblock
}

func waitBindTest[T any](t *testing.T, ch <-chan T) T {
	t.Helper()
	select {
	case v := <-ch:
		return v
	case <-time.After(3 * time.Second):
		t.Fatal("bind fixture did not advance")
		panic("unreachable")
	}
}
