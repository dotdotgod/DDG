package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/google/uuid"
	"tailscale.com/client/local"
	"tailscale.com/client/tailscale/apitype"
	"tailscale.com/ipn"
	"tailscale.com/net/netns"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/key"
)

func eventually(t *testing.T, f func() bool) {
	t.Helper()
	deadline := time.Now().Add(8 * time.Second)
	for !f() {
		if time.Now().After(deadline) {
			t.Fatal("fixture did not converge")
		}
		time.Sleep(10 * time.Millisecond)
	}
}
func opened(t *testing.T, c net.Conn, e error) net.Conn {
	t.Helper()
	if e != nil {
		t.Fatal(e)
	}
	t.Cleanup(func() { c.Close() })
	return c
}
func echo(t *testing.T, c net.Conn) {
	t.Helper()
	c.SetDeadline(time.Now().Add(2 * time.Second))
	if _, e := io.WriteString(c, "marker"); e != nil {
		t.Fatal(e)
	}
	var b [6]byte
	if _, e := io.ReadFull(c, b[:]); e != nil || string(b[:]) != "marker" {
		t.Fatalf("echo %q: %v", b, e)
	}
	c.SetDeadline(time.Time{})
}
func eof(t *testing.T, c net.Conn) {
	t.Helper()
	c.SetReadDeadline(time.Now().Add(5 * time.Second))
	var b [1]byte
	n, e := c.Read(b[:])
	if ne, ok := e.(net.Error); e == nil || n != 0 || ok && ne.Timeout() {
		t.Fatalf("expected close, read %d: %v", n, e)
	}
}
func nodeFixture(t *testing.T) (string, *testcontrol.Server) {
	netns.SetEnabled(false)
	t.Cleanup(func() { netns.SetEnabled(true) })
	ctl := &testcontrol.Server{DERPMap: integration.RunDERPAndSTUN(t, noLog, "127.0.0.1"), DNSConfig: &tailcfg.DNSConfig{}, AllNodesSameUser: true}
	httpCtl := httptest.NewServer(ctl)
	ctl.HTTPTestServer = httpCtl
	t.Cleanup(httpCtl.Close)
	return httpCtl.URL, ctl
}
func testNode(t *testing.T, base, url, name string) (*tsnet.Server, *local.Client, nodeInfo) {
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	s, lc, info, e := openNode(ctx, filepath.Join(base, name), nodeConfig{ControlURL: url, Hostname: name}, fixtureStateKey(), "test|"+name)
	if e != nil {
		t.Fatalf("start %s: %v", name, e)
	}
	t.Cleanup(func() { s.Close() })
	return s, lc, info
}
func authNode(t *testing.T, ctl *testcontrol.Server, info nodeInfo, tag string) *tailcfg.Node {
	n := ctl.Node(info.NodePublicKey)
	if n == nil {
		t.Fatal("missing fixture node")
	}
	n.Tags = []string{tag}
	ctl.UpdateNode(n)
	return n
}
func scopeFor(o *operator, s *session) scope {
	epoch := o.epoch
	return scope{o.boot, &epoch, o.org.CloudOrigin, o.org.AccountID, o.org.OrganizationID, s.id}
}
func ipcCall(t *testing.T, o *operator, method string, p any) (net.Conn, *bufio.Reader, map[string]json.RawMessage) {
	t.Helper()
	a, b := net.Pipe()
	t.Cleanup(func() { a.Close() })
	a.SetReadDeadline(time.Now().Add(4 * time.Second))
	raw, e := json.Marshal(p)
	if e != nil {
		t.Fatal(e)
	}
	go func() {
		defer b.Close()
		if e := o.ipc(t.Context(), method, raw, b, bufio.NewReader(b)); e != nil {
			failure(b, e)
		}
	}()
	r := bufio.NewReader(a)
	var resp map[string]json.RawMessage
	if e := readFrame(r, &resp); e != nil {
		t.Fatal(e)
	}
	a.SetReadDeadline(time.Time{})
	return a, r, resp
}
func TestSidecarScenarios23(t *testing.T) {
	url, ctl := nodeFixture(t)
	base := t.TempDir()
	org, machine := uuid.NewString(), uuid.NewString()
	hs, hl, hi := testNode(t, base, url, "host")
	hn := authNode(t, ctl, hi, tag("host", org))
	run := filepath.Join(base, "run")
	if e := privateDir(run); e != nil {
		t.Fatal(e)
	}
	pub := filepath.Join(run, "host.sock")
	public, e := listenIPC(pub)
	if e != nil {
		t.Fatal(e)
	}
	defer public.Close()
	publicClosed := make(chan struct{}, 16)
	go accept(t.Context(), public, func(c net.Conn) { io.Copy(c, c); publicClosed <- struct{}{} })
	h := newHost(org, machine, pub)
	h.enabled = true
	go watch(t.Context(), hl, h.updateControl)
	for _, p := range []int{hostPort, routePort} {
		l, e := hs.Listen("tcp", ":"+strconv.Itoa(p))
		if e != nil {
			t.Fatal(e)
		}
		t.Cleanup(func() { l.Close() })
		go h.serve(t.Context(), l, hl, p == routePort)
	}
	pl, e := previewListen(0)
	if e != nil {
		t.Fatal(e)
	}
	defer pl.Close()
	paddr := pl.Addr().(*net.TCPAddr)
	if paddr.IP.String() != "127.0.0.1" {
		t.Fatal(paddr)
	}
	o := newOperator(t.Context(), base, paddr.Port)
	defer o.drain()
	preview := &http.Server{Handler: o}
	defer preview.Close()
	go preview.Serve(pl)
	_, _, status := ipcCall(t, o, "status", struct{}{})
	var fields map[string]any
	json.Unmarshal(status["result"], &fields)
	if len(fields) != 4 || fields["sessions"] != nil {
		t.Fatal(fields)
	}
	zero := uint64(0)
	if _, e = o.switchOrg(o.boot, &zero, organization{"https://cloud.fixture", uuid.NewString(), org, "personal"}); e != nil {
		t.Fatal(e)
	}
	for _, a := range []struct {
		boot  string
		epoch *uint64
	}{{"wrong", &o.epoch}, {o.boot, &zero}, {o.boot, nil}} {
		if _, e = o.switchOrg(a.boot, a.epoch, o.org); e != stale {
			t.Fatalf("CAS: %v", e)
		}
	}
	bind := func(name string) (*session, scope, nodeInfo) {
		p := scopeFor(o, &session{id: uuid.NewString()})
		info, err := o.bind(t.Context(), p, uuid.NewString(), nodeConfig{ControlURL: url, Hostname: name}, fixtureStateKey())
		if err != nil {
			t.Fatal(err)
		}
		_, _, v := ipcCall(t, o, "activate_session", p)
		if string(v["result"]) != "true" {
			t.Fatal(v)
		}
		return o.sessions[p.OperatorSessionID], p, info
	}
	native, np, ni := bind("native")
	cli, cp, ci := bind("cli")
	if ni.NodePublicKey == ci.NodePublicKey || ni.MeshIP == ci.MeshIP {
		t.Fatal("nodes not independent")
	}
	authNode(t, ctl, ni, tag("op", org))
	authNode(t, ctl, ci, tag("op", org))
	for _, x := range []nodeInfo{hi, ni, ci} {
		if e := ctl.ForceNetmapUpdate(t.Context(), x.NodePublicKey); e != nil {
			t.Fatal(e)
		}
	}
	for _, m := range []string{"bind_session", "activate_session", "deactivate_session", "dial_host", "sync_routes", "forward_start", "subscribe_events"} {
		bad := np
		bad.Epoch = &zero
		_, _, v := ipcCall(t, o, m, bad)
		if string(v["error"]) != `"stale_context"` {
			t.Fatalf("%s %s", m, v["error"])
		}
	}
	dst := target{machine, uuid.NewString(), hn.ID, hi.NodePublicKey, hi.MeshIP}
	eventually(t, func() bool {
		o.stateMu.Lock()
		defer o.stateMu.Unlock()
		return o.peerOK(native, dst) && o.peerOK(cli, dst)
	})
	eventually(t, func() bool {
		h.stateMu.Lock()
		defer h.stateMu.Unlock()
		return h.control.peer(ni.NodePublicKey, ni.MeshIP, tag("op", org), 0) && h.control.peer(ci.NodePublicKey, ci.MeshIP, tag("op", org), 0)
	})
	grant := lease{Boot: h.boot, Generation: 1, Seq: 1, Started: time.Since(h.origin).Nanoseconds(), Verdict: "Active", Keys: []key.NodePublic{ni.NodePublicKey, ci.NodePublicKey}}
	if e := h.applyLease(grant); e != nil {
		t.Fatal(e)
	}
	var keys atomic.Pointer[[]key.NodePublic]
	initialKeys := grant.Keys
	keys.Store(&initialKeys)
	var leaseMu sync.Mutex
	updateLease := func() {
		leaseMu.Lock()
		defer leaseMu.Unlock()
		h.stateMu.Lock()
		seq := h.seq + 1
		h.stateMu.Unlock()
		if err := h.applyLease(lease{Boot: h.boot, Generation: 1, Seq: seq, Started: time.Since(h.origin).Nanoseconds(), Verdict: "Active", Keys: *keys.Load()}); err != nil {
			t.Error(err)
		}
	}
	go func() {
		tick := time.NewTicker(2 * time.Second)
		defer tick.Stop()
		for {
			select {
			case <-t.Context().Done():
				return
			case <-h.refresh:
				updateLease()
			case <-tick.C:
				h.stateMu.Lock()
				active := len(h.streams) > 0
				h.stateMu.Unlock()
				if active {
					updateLease()
				}
			}
		}
	}()
	var hits atomic.Int64
	release := make(chan struct{})
	defer close(release)
	app := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits.Add(1)
		switch r.URL.Path {
		case "/same":
			w.Header().Set("Location", "http://localhost:"+strings.Split(r.Host, ":")[1]+"/ok?q=1")
			w.WriteHeader(302)
		case "/other":
			w.Header().Set("Location", "http://127.0.0.1:1/no")
			w.WriteHeader(302)
		case "/ws":
			c, err := websocket.Accept(w, r, &websocket.AcceptOptions{InsecureSkipVerify: true})
			if err != nil {
				return
			}
			defer c.CloseNow()
			for {
				kind, data, err := c.Read(r.Context())
				if err != nil || c.Write(r.Context(), kind, data) != nil {
					return
				}
			}
		case "/sse":
			w.Header().Set("Content-Type", "text/event-stream")
			io.WriteString(w, "data: hello\n\n")
			w.(http.Flusher).Flush()
			select {
			case <-release:
			case <-r.Context().Done():
			}
		default:
			w.Header().Add("Set-Cookie", "x=y; dOmAiN=.localhost; Path=/; HttpOnly")
			fmt.Fprintf(w, "%s|%s|%s|%s|%s|%s", r.Host, r.Header.Get("X-Forwarded-Host"), r.Header.Get("X-Forwarded-For"), r.Header.Get("X-Forwarded-Proto"), r.Header.Get("X-Forwarded-Extra"), r.Header.Get("Forwarded"))
		}
	}))
	defer app.Close()
	tp, e := net.Listen("tcp4", addr(0))
	if e != nil {
		t.Fatal(e)
	}
	defer tp.Close()
	go accept(t.Context(), tp, func(c net.Conn) { io.Copy(c, c) })
	web := route{uuid.NewString(), "web", "http", app.Listener.Addr().(*net.TCPAddr).Port, true}
	tcp := route{uuid.NewString(), "raw", "tcp", tp.Addr().(*net.TCPAddr).Port, true}
	sibling := route{uuid.NewString(), "api", "http", web.Port, true}
	if e := h.syncRoutes(1, []route{web, tcp, sibling}); e != nil {
		t.Fatal(e)
	}
	b := binding{web, dst, "web"}
	syncRoute := func(p scope, bindings ...binding) map[string]json.RawMessage {
		_, _, v := ipcCall(t, o, "sync_routes", struct {
			scope
			Routes []binding
		}{p, bindings})
		return v
	}
	if string(syncRoute(np, b, b)["error"]) != `"duplicate_binding"` {
		t.Fatal("duplicate accepted")
	}
	syncRoute(cp, b)
	nh, _ := previewAuthority("web", web.ExposureID, native.nodeID, o.port)
	ch, _ := previewAuthority("web", web.ExposureID, cli.nodeID, o.port)
	if nh == ch {
		t.Fatal("origin collision")
	}
	client := &http.Client{Timeout: 15 * time.Second, Transport: &http.Transport{}, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	get := func(host, method, path string, hdr http.Header, want int) *http.Response {
		t.Helper()
		req, _ := http.NewRequest(method, "http://"+paddr.String()+path, nil)
		req.Host = host
		if hdr != nil {
			req.Header = hdr
		}
		res, e := client.Do(req)
		if e != nil {
			t.Fatal(e)
		}
		t.Cleanup(func() { res.Body.Close() })
		if res.StatusCode != want {
			t.Fatalf("%s %s: %v want %d", method, path, res.Status, want)
		}
		return res
	}
	get(nh, "GET", "/", nil, 403)
	syncRoute(np, b)
	get(paddr.String(), "GET", "/", nil, 403)
	for _, origins := range [][]string{nil, {"null"}, {"http://" + ch}, {"http://" + nh, "http://" + nh}} {
		get(nh, "GET", "/", http.Header{"Upgrade": {"websocket"}, "Origin": origins}, 403)
	}
	get(nh, "POST", "/", http.Header{"Origin": {"http://" + ch}}, 403)
	get(nh, "DELETE", "/", nil, 403)
	nc, _, v := ipcCall(t, o, "dial_host", struct {
		scope
		Target target
	}{np, dst})
	if string(v["result"]) != "true" {
		t.Fatal(v)
	}
	echo(t, nc)
	cc, _, v := ipcCall(t, o, "dial_host", struct {
		scope
		Target target
	}{cp, dst})
	if string(v["result"]) != "true" {
		t.Fatal(v)
	}
	echo(t, cc)
	for _, wrong := range []target{{machine, dst.MeshNodeID, hn.ID + 1, dst.NodePublicKey, dst.MeshIP}, {machine, dst.MeshNodeID, hn.ID, ci.NodePublicKey, dst.MeshIP}} {
		_, _, v := ipcCall(t, o, "dial_host", struct {
			scope
			Target target
		}{np, wrong})
		if string(v["error"]) != `"access_denied"` {
			t.Fatal(v)
		}
	}
	res := get(nh, "POST", "/", http.Header{"Origin": {"http://" + nh}, "X-Forwarded-For": {"spoof"}, "X-Forwarded-Host": {"spoof"}, "X-Forwarded-Proto": {"spoof"}, "X-Forwarded-Extra": {"spoof"}, "Forwarded": {"for=spoof"}}, 200)
	body, _ := io.ReadAll(res.Body)
	if string(body) != fmt.Sprintf("localhost:%d|%s|127.0.0.1|http||", web.Port, nh) || res.Header.Get("Set-Cookie") != "x=y; Path=/; HttpOnly" {
		t.Fatalf("rewrite: %q %v", body, res.Header)
	}
	if l := get(nh, "GET", "/same", nil, 302).Header.Get("Location"); l != "http://"+nh+"/ok?q=1" {
		t.Fatal(l)
	}
	get(nh, "GET", "/other", nil, 502)
	// A current exposure whose app listener has closed still fails as a gateway.
	closedApp := httptest.NewServer(http.NotFoundHandler())
	refused := route{uuid.NewString(), "refused", "http", closedApp.Listener.Addr().(*net.TCPAddr).Port, true}
	closedApp.Close()
	if e := h.syncRoutes(2, []route{web, tcp, sibling, refused}); e != nil {
		t.Fatal(e)
	}
	refusedHost, _ := previewAuthority("refused", refused.ExposureID, native.nodeID, o.port)
	syncRoute(np, b, binding{refused, dst, "refused"})
	get(refusedHost, "GET", "/", nil, 502)
	openWS := func(host string) *websocket.Conn {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		ws, _, e := websocket.Dial(ctx, "ws://"+paddr.String()+"/ws", &websocket.DialOptions{Host: host, HTTPHeader: http.Header{"Origin": {"http://" + host}}})
		if e != nil {
			t.Fatal(e)
		}
		t.Cleanup(func() { ws.CloseNow() })
		return ws
	}
	wsEcho := func(ws *websocket.Conn, marker string) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		if e := ws.Write(ctx, websocket.MessageText, []byte(marker)); e != nil {
			t.Fatal(e)
		}
		_, msg, e := ws.Read(ctx)
		if e != nil || string(msg) != marker {
			t.Fatalf("ws %q: %v", msg, e)
		}
	}
	wsClosed := func(ws *websocket.Conn) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		if _, _, e := ws.Read(ctx); e == nil || ctx.Err() != nil {
			t.Fatalf("expected close before timeout: %v", e)
		}
	}
	api := binding{sibling, dst, "api"}
	ah, _ := previewAuthority("api", sibling.ExposureID, native.nodeID, o.port)
	syncRoute(np, b, api)
	ws := openWS(nh)
	defer ws.CloseNow()
	otherWS := openWS(ah)
	defer otherWS.CloseNow()
	wsEcho(ws, "before-refresh")
	wsEcho(otherWS, "before-refresh")
	syncRoute(np, api, b) // Identical snapshot, different order.
	wsEcho(ws, "after-refresh")
	wsEcho(otherWS, "after-refresh")
	changed := api
	changed.PreviewRoutePrefix = "changed"
	syncRoute(np, b, changed)
	wsClosed(otherWS)
	get(ah, "GET", "/", nil, 403)
	wsEcho(ws, "after-sibling-change")
	changedHost, _ := previewAuthority("changed", sibling.ExposureID, native.nodeID, o.port)
	clash := openWS(changedHost)
	defer clash.CloseNow()
	if v := syncRoute(np, b, changed, changed); string(v["error"]) != `"duplicate_binding"` {
		t.Fatal(v)
	}
	wsClosed(clash)
	get(changedHost, "GET", "/", nil, 403)
	wsEcho(ws, "after-duplicate")
	syncRoute(np, b, api)
	removed := openWS(ah)
	defer removed.CloseNow()
	syncRoute(np, b)
	wsClosed(removed)
	get(ah, "GET", "/", nil, 403)
	wsEcho(ws, "after-sibling-removal")
	ws.CloseNow()
	sse := get(nh, "GET", "/sse", nil, 200)
	line, e := bufio.NewReader(sse.Body).ReadString(10)
	sse.Body.Close()
	if e != nil || line != "data: hello\n" {
		t.Fatalf("SSE before upstream completed: %q %v", line, e)
	}
	// A preview transport request must not reach a TCP-only exposure.
	badPreview := binding{tcp, dst, ""}
	badPreview.Protocol = "http"
	if c, e := o.dial(t.Context(), native, dst, &badPreview); e != unavailable {
		if c != nil {
			c.Close()
		}
		t.Fatalf("HTTP header to TCP-only route: %v", e)
	}
	evConn, events, v := ipcCall(t, o, "subscribe_events", np)
	if string(v["result"]) != "true" {
		t.Fatal(v)
	}
	var obs observation
	evConn.SetReadDeadline(time.Now().Add(4 * time.Second))
	if e := readFrame(events, &obs); e != nil || obs.ObserverSessionID != native.id || obs.TargetMachineID != machine || (obs.PathKind != "direct" && obs.PathKind != "derp") {
		t.Fatalf("observation %+v: %v", obs, e)
	}
	fwd, _, v := ipcCall(t, o, "forward_start", struct {
		scope
		Route     binding
		LocalPort int
	}{np, binding{tcp, dst, ""}, 0})
	var f map[string]string
	json.Unmarshal(v["result"], &f)
	c, e := net.DialTimeout("tcp4", f["address"], time.Second)
	echo(t, opened(t, c, e))
	fwd.Close()
	fwd, _, v = ipcCall(t, o, "forward_start", struct {
		scope
		Route     binding
		LocalPort int
	}{np, b, 0})
	if e := json.Unmarshal(v["result"], &f); e != nil {
		t.Fatalf("HTTP exposure forward: %v", v)
	}
	c, e = net.DialTimeout("tcp4", f["address"], time.Second)
	httpRaw := opened(t, c, e)
	httpRaw.SetDeadline(time.Now().Add(5 * time.Second))
	if _, e = io.WriteString(httpRaw, "GET / HTTP/1.1\r\nHost: raw-forward\r\nConnection: close\r\n\r\n"); e != nil {
		t.Fatal(e)
	}
	response, e := http.ReadResponse(bufio.NewReader(httpRaw), nil)
	if e != nil {
		t.Fatal(e)
	}
	rawBody, e := io.ReadAll(response.Body)
	response.Body.Close()
	if e != nil || response.StatusCode != 200 || string(rawBody) != "raw-forward|||||" {
		t.Fatalf("raw HTTP forward: %q %v", rawBody, e)
	}
	httpRaw.Close()
	fwd.Close()
	cliPreview := get(ch, "GET", "/sse", nil, 200)
	defer cliPreview.Body.Close()
	nativePreview := get(nh, "GET", "/sse", nil, 200)
	defer nativePreview.Body.Close()
	cliSSE := bufio.NewReader(cliPreview.Body)
	natSSE := bufio.NewReader(nativePreview.Body)
	for _, r := range []*bufio.Reader{cliSSE, natSSE} {
		if line, e := r.ReadString(10); e != nil || line != "data: hello\n" {
			t.Fatal(line, e)
		}
	}
	cliForward, _, v := ipcCall(t, o, "forward_start", struct {
		scope
		Route     binding
		LocalPort int
	}{cp, binding{tcp, dst, ""}, 0})
	defer cliForward.Close()
	var cliAddr map[string]string
	if e := json.Unmarshal(v["result"], &cliAddr); e != nil {
		t.Fatal(e)
	}
	cliTCP, e := net.DialTimeout("tcp4", cliAddr["address"], time.Second)
	cliTCP = opened(t, cliTCP, e)
	echo(t, cliTCP)
	// Expire only the CLI self node, without a local deactivate RPC or lease change.
	self := ctl.Node(ci.NodePublicKey).Clone()
	self.KeyExpiry = time.Now().Add(-time.Minute)
	if !ctl.AddRawMapResponse(ci.NodePublicKey, &tailcfg.MapResponse{Node: self}) {
		t.Fatal("no CLI watcher map session")
	}
	waitBindTest(t, cli.ctx.Done())
	eof(t, cc)
	eof(t, cliTCP)
	eof(t, cliForward)
	if c, e := net.DialTimeout("tcp4", cliAddr["address"], time.Second); e == nil {
		c.Close()
		t.Fatal("expired CLI forward still listening")
	}
	if _, e := cliSSE.ReadString(10); e != nil {
		t.Fatal(e)
	} // blank line already flushed
	cliEnded := make(chan error, 1)
	go func() { _, err := cliSSE.ReadByte(); cliEnded <- err }()
	select {
	case err := <-cliEnded:
		if err == nil {
			t.Fatal("revoked SSE delivered another byte")
		}
		if ne, ok := err.(net.Error); ok && ne.Timeout() {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("revoked SSE still open")
	}
	remainingKeys := []key.NodePublic{ni.NodePublicKey}
	keys.Store(&remainingKeys)
	updateLease()
	echo(t, nc)
	get(ch, "GET", "/", nil, 403)
	get(nh, "GET", "/", nil, 200)
	// A late update and activation cannot reopen the old incarnation.
	running := ipn.Running
	o.updateControl(cli, &ipn.Notify{State: &running})
	_, _, v = ipcCall(t, o, "activate_session", cp)
	if string(v["error"]) != `"stale_context"` {
		t.Fatal(v)
	}
	get(ch, "GET", "/", nil, 403)
	_, _, v = ipcCall(t, o, "deactivate_session", cp)
	if string(v["result"]) != "true" {
		t.Fatal(v)
	}
	nativePreview.Body.Close()
	next := web
	next.ExposureID = uuid.NewString()
	if e := h.syncRoutes(3, []route{next, tcp}); e != nil {
		t.Fatal(e)
	}
	before := hits.Load()
	get(nh, "GET", "/", nil, 502)
	if hits.Load() != before {
		t.Fatal("old exposure reached app")
	}
	if !ctl.AddRawMapResponse(ni.NodePublicKey, &tailcfg.MapResponse{PeersRemoved: []tailcfg.NodeID{hn.ID}}) {
		t.Fatal("no watcher map session")
	}
	eof(t, nc)
	get(nh, "GET", "/", nil, 403)
	epoch := o.epoch
	v2, e := o.switchOrg(o.boot, &epoch, organization{o.org.CloudOrigin, o.org.AccountID, uuid.NewString(), "team"})
	if e != nil || v2["epoch"] != epoch+1 || v2["state"] != "inactive_team_org" {
		t.Fatalf("%v %v", v2, e)
	}
	get(nh, "GET", "/", nil, 403)
	// A daemon restart can't attach an old URL to the fresh CLI incarnation.
	restarted := newOperator(t.Context(), base, o.port)
	defer restarted.drain()
	epoch = 0
	if _, e = restarted.switchOrg(restarted.boot, &epoch, organization{np.CloudOrigin, np.AccountID, np.OrganizationID, "personal"}); e != nil {
		t.Fatal(e)
	}
	p := scopeFor(restarted, &session{id: uuid.NewString()})
	meshID := uuid.NewString()
	if _, e = restarted.bind(t.Context(), p, meshID, nodeConfig{ControlURL: url, Hostname: "cli-next"}, fixtureStateKey()); e != nil {
		t.Fatal(e)
	}
	ipcCall(t, restarted, "activate_session", p)
	b.route = next
	ipcCall(t, restarted, "sync_routes", struct {
		scope
		Routes []binding
	}{p, []binding{b}})
	r := httptest.NewRequest("GET", "http://"+ch+"/", nil)
	rr := httptest.NewRecorder()
	restarted.ServeHTTP(rr, r)
	if rr.Code != 403 || hits.Load() != before {
		t.Fatal("old CLI URL was reused")
	}
	nextSession := restarted.sessions[p.OperatorSessionID]
	authNode(t, ctl, nextSession.info, tag("op", org))
	for _, node := range []nodeInfo{hi, nextSession.info} {
		if e := ctl.ForceNetmapUpdate(t.Context(), node.NodePublicKey); e != nil {
			t.Fatal(e)
		}
	}
	eventually(t, func() bool {
		restarted.stateMu.Lock()
		defer restarted.stateMu.Unlock()
		return restarted.peerOK(nextSession, dst)
	})
	eventually(t, func() bool {
		h.stateMu.Lock()
		defer h.stateMu.Unlock()
		return h.control.peer(nextSession.info.NodePublicKey, nextSession.info.MeshIP, tag("op", org), 0)
	})
	finalKeys := []key.NodePublic{nextSession.info.NodePublicKey}
	keys.Store(&finalKeys)
	updateLease()
	fresh, _ := previewAuthority("web", next.ExposureID, meshID, restarted.port)
	rr = httptest.NewRecorder()
	restarted.ServeHTTP(rr, httptest.NewRequest("GET", "http://"+fresh+"/", nil))
	if rr.Code != 200 || hits.Load() != before+1 {
		t.Fatalf("fresh CLI binding: %d", rr.Code)
	}
	freshConn, _, v := ipcCall(t, restarted, "dial_host", struct {
		scope
		Target target
	}{p, dst})
	if string(v["result"]) != "true" {
		t.Fatal(v)
	}
	echo(t, freshConn)
	for len(publicClosed) != 0 {
		<-publicClosed
	}
	if err := hl.Logout(t.Context()); err != nil {
		t.Fatal(err)
	}
	select {
	case <-publicClosed:
	case <-time.After(5 * time.Second):
		t.Fatal("host self logout did not close the local stream")
	}
	// Revocation propagates independently to the surviving operator via its map.
	if !ctl.AddRawMapResponse(nextSession.info.NodePublicKey, &tailcfg.MapResponse{PeersRemoved: []tailcfg.NodeID{hn.ID}}) {
		t.Fatal("no survivor map session")
	}
	eof(t, freshConn)
}

type meshFixtureConn struct {
	net.Conn
	ip netip.Addr
}

func (c meshFixtureConn) RemoteAddr() net.Addr {
	return net.TCPAddrFromAddrPort(netip.AddrPortFrom(c.ip, 10000))
}

func TestIdleAdmissionRaces(t *testing.T) {
	for _, port := range []int{hostPort, routePort} {
		for _, change := range []string{"revoked", "expired", "unexpose", "off", "transient", "cold_transient", "fresh"} {
			if port == hostPort && change == "unexpose" {
				continue
			}
			t.Run(fmt.Sprintf("%d/%s", port, change), func(t *testing.T) {
				h := newHost(uuid.NewString(), uuid.NewString(), "")
				h.enabled = true
				h.origin = time.Now().Add(-31 * time.Second)
				peer := key.NewNode().Public()
				ip := netip.MustParseAddr("100.64.1.2")
				h.control = control{ready: true, self: (&tailcfg.Node{}).View(), peers: map[key.NodePublic]tailcfg.NodeView{peer: (&tailcfg.Node{Key: peer, Addresses: []netip.Prefix{netip.PrefixFrom(ip, 32)}, Tags: []string{tag("op", h.org)}}).View()}}
				r := route{uuid.NewString(), "web", "http", 8080, true}
				h.syncRoutes(1, []route{r})
				var hdr *routeHeader
				if port == routePort {
					hdr = &routeHeader{r.ExposureID, h.machine, r.Slug, r.Protocol}
				}
				l := lease{Boot: h.boot, Generation: 1, Seq: 1, Started: int64(28 * time.Second), Verdict: "Active", Keys: []key.NodePublic{peer}}
				if change != "cold_transient" {
					if e := h.applyLease(l); e != nil {
						t.Fatal(e)
					}
				}
				a, b := net.Pipe()
				defer a.Close()
				defer b.Close()
				done := make(chan struct{})
				ctx, cancel := context.WithTimeout(t.Context(), handshake)
				defer cancel()
				if change == "fresh" {
					go func() {
						defer close(done)
						if _, e := h.admit(ctx, a, peer, ip, hdr); e != nil {
							t.Error(e)
						}
					}()
				} else {
					// Run the real handler; a fixture WhoIs supplies the peer while the refresh blocks admission.
					touched := atomic.Bool{}
					l, e := net.Listen("tcp4", addr(0))
					if e != nil {
						t.Fatal(e)
					}
					defer l.Close()
					r.Port = l.Addr().(*net.TCPAddr).Port
					if e := h.syncRoutes(2, []route{r}); e != nil {
						t.Fatal(e)
					}
					go accept(ctx, l, func(c net.Conn) { touched.Store(true) })
					a2, b2 := meshFixtureConn{a, ip}, b
					if port == hostPort {
						dir := filepath.Join(t.TempDir(), "run")
						if e := privateDir(dir); e != nil {
							t.Fatal(e)
						}
						h.socket = filepath.Join(dir, "host.sock")
						public, e := listenIPC(h.socket)
						if e != nil {
							t.Fatal(e)
						}
						defer public.Close()
						go accept(ctx, public, func(c net.Conn) { touched.Store(true) })
					}
					go func() {
						defer close(done)
						defer a2.Close()
						h.handle(ctx, a2, func(context.Context, string) (*apitype.WhoIsResponse, error) {
							return &apitype.WhoIsResponse{Node: &tailcfg.Node{Key: peer, Tags: []string{tag("op", h.org)}}}, nil
						}, port == routePort)
					}()
					go func() {
						if hdr != nil {
							json.NewEncoder(b2).Encode(hdr)
						}
						io.WriteString(b2, "must-not-forward")
					}()
					defer func() {
						if touched.Load() {
							t.Error("denied dial connected to upstream")
						}
					}()
				}
				select {
				case <-h.refresh:
				case <-ctx.Done():
					t.Fatal("no on-demand refresh")
				}
				l.Seq++
				l.Started = time.Since(h.origin).Nanoseconds()
				switch change {
				case "revoked":
					l.Verdict = "DefinitiveRevoked"
				case "transient", "cold_transient":
					l.Verdict = "TransientError"
				case "expired":
					l.Started = 0
				case "unexpose":
					h.syncRoutes(3, nil)
				case "off":
					h.stateMu.Lock()
					h.enabled = false
					h.signal()
					h.stateMu.Unlock()
				}
				if err := h.applyLease(l); err != nil {
					t.Fatal(err)
				}
				<-done
				if change != "fresh" {
					eof(t, b)
				}
				if change != "fresh" && len(h.streams) != 0 {
					t.Fatal("registered despite denial")
				}
				if change == "transient" || change == "cold_transient" {
					next, client := net.Pipe()
					defer next.Close()
					defer client.Close()
					admitted := make(chan error, 1)
					go func() { _, err := h.admit(ctx, next, peer, ip, hdr); admitted <- err }()
					select {
					case <-h.refresh:
					case err := <-admitted:
						t.Fatalf("retry skipped fresh lease: %v", err)
					case <-ctx.Done():
						t.Fatal("recovery did not request fresh lease")
					}
					l.Seq++
					l.Started = time.Since(h.origin).Nanoseconds()
					l.Verdict = "Active"
					if err := h.applyLease(l); err != nil {
						t.Fatal(err)
					}
					if err := <-admitted; err != nil {
						t.Fatalf("fresh lease did not restore admission: %v", err)
					}
				}
			})
		}
	}
}
