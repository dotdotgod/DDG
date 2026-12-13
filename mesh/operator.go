package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/netip"
	"net/url"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/types/key"
)

type organization struct {
	CloudOrigin    string `json:"cloudOrigin"`
	AccountID      string `json:"accountId"`
	OrganizationID string `json:"organizationId"`
	OrgKind        string `json:"orgKind"`
}
type scope struct {
	DaemonBootID      string  `json:"daemonBootId"`
	Epoch             *uint64 `json:"epoch"`
	CloudOrigin       string  `json:"cloudOrigin"`
	AccountID         string  `json:"accountId"`
	OrganizationID    string  `json:"organizationId"`
	OperatorSessionID string  `json:"operatorSessionId"`
}
type target struct {
	MachineID       string         `json:"machineId"`
	MeshNodeID      string         `json:"meshNodeId"`
	HeadscaleNodeID tailcfg.NodeID `json:"headscaleNodeId,string"`
	NodePublicKey   key.NodePublic `json:"nodePublicKey"`
	MeshIP          netip.Addr     `json:"meshIp"`
}

func (t target) valid() bool {
	return idOK(t.MachineID) && idOK(t.MeshNodeID) && t.HeadscaleNodeID > 0 && !t.NodePublicKey.IsZero() && t.MeshIP.IsValid()
}

type binding struct {
	route
	Target             target `json:"target"`
	PreviewRoutePrefix string `json:"previewRoutePrefix,omitempty"`
}
type session struct {
	id, nodeID   string
	ctx          context.Context
	cancel       context.CancelFunc
	node         *tsnet.Server
	local        *local.Client
	info         nodeInfo
	active       bool
	control      control
	running      bool
	bindings     map[string]previewBinding
	streams      map[*opStream]bool
	forwards     map[net.Listener]bool
	observations map[target]*observation
	changed      chan struct{}
	pending      sync.WaitGroup // Add under stateMu before detach.
	dial         func(context.Context, string, string) (net.Conn, error)
}
type opStream struct {
	net.Conn
	t target
}
type orgLifetime struct {
	ctx          context.Context
	cancel       context.CancelFunc
	pendingBinds map[string]string // session ID -> mesh node ID, under stateMu
	expiredNodes map[string]string // mesh node ID -> session ID, under stateMu
	pending      sync.WaitGroup    // Add under stateMu before fencing the org.
}

type operator struct {
	stateMu, transition sync.Mutex
	boot, dir           string
	port                int
	ctx                 context.Context
	epoch               uint64
	org                 organization
	lifetime            *orgLifetime
	switching           bool
	sessions            map[string]*session
	openNode            func(context.Context, string, nodeConfig, *[32]byte, string) (*tsnet.Server, *local.Client, nodeInfo, error)
}

func newOperator(ctx context.Context, dir string, port int) *operator {
	return &operator{boot: uuid.NewString(), dir: dir, port: port, ctx: ctx, sessions: map[string]*session{}, openNode: openNode}
}
func (o *operator) status() map[string]any {
	o.stateMu.Lock()
	defer o.stateMu.Unlock()
	return o.statusLocked()
}
func (o *operator) statusLocked() map[string]any {
	state := "inactive"
	if o.switching {
		state = "switching"
	} else if o.org.OrgKind == "personal" {
		state = "active"
	} else if o.org.OrgKind == "team" {
		state = "inactive_team_org"
	}
	return map[string]any{"daemonBootId": o.boot, "epoch": o.epoch, "state": state, "hasActiveOrg": !o.switching && o.org.OrganizationID != ""}
}
func (o *operator) contextOK(s scope) bool {
	return !o.switching && o.org.OrgKind == "personal" && s.DaemonBootID == o.boot && s.Epoch != nil && *s.Epoch == o.epoch && s.CloudOrigin == o.org.CloudOrigin && s.AccountID == o.org.AccountID && s.OrganizationID == o.org.OrganizationID && idOK(s.OperatorSessionID)
}
func (o *operator) switchOrg(boot string, epoch *uint64, next organization) (map[string]any, error) {
	o.transition.Lock()
	defer o.transition.Unlock()
	o.stateMu.Lock()
	if o.switching || boot != o.boot || epoch == nil || *epoch != o.epoch {
		o.stateMu.Unlock()
		return nil, stale
	}
	o.drainLocked()
	o.stateMu.Lock()
	defer o.stateMu.Unlock()
	ctx, cancel := context.WithCancel(o.ctx)
	o.lifetime = &orgLifetime{ctx: ctx, cancel: cancel, pendingBinds: map[string]string{}, expiredNodes: map[string]string{}}
	o.epoch++
	o.org = next
	o.switching = false
	return o.statusLocked(), nil
}
func stopSession(s *session) {
	s.cancel()
	for l := range s.forwards {
		l.Close()
	}
	for c := range s.streams {
		c.Conn.Close()
	}
	if s.node != nil {
		s.node.Close()
	}
	s.pending.Wait()
}
func (o *operator) drain() {
	o.transition.Lock()
	defer o.transition.Unlock()
	o.stateMu.Lock()
	o.drainLocked()
}

// drainLocked fences under stateMu, then releases it before waiting on resources.
// The caller holds transition until drain and any publication are complete.
func (o *operator) drainLocked() {
	o.switching = true
	old, lifetime := o.sessions, o.lifetime
	o.sessions = map[string]*session{}
	if lifetime != nil {
		lifetime.cancel()
	}
	o.stateMu.Unlock()
	for _, s := range old {
		stopSession(s)
	}
	if lifetime != nil {
		lifetime.pending.Wait()
	}
}

// reserve and release run under stateMu. Retiring sessions also reserve both IDs
// so a new bind cannot reopen the node's state before stopSession returns.
func (l *orgLifetime) reserve(sessionID, meshID string) {
	l.pendingBinds[sessionID] = meshID
	l.pending.Add(1)
}
func (l *orgLifetime) release(sessionID string) {
	delete(l.pendingBinds, sessionID)
	l.pending.Done()
}

func idOK(s string) bool { u, e := uuid.Parse(s); return e == nil && u != uuid.Nil && u.String() == s }
func cloudOriginOK(s string) bool {
	u, e := url.Parse(s)
	if e != nil || u.Hostname() == "" || u.User != nil || (u.EscapedPath() != "" && u.EscapedPath() != "/") || u.ForceQuery || u.RawQuery != "" || strings.Contains(s, "#") {
		return false
	}
	if p := u.Port(); p != "" {
		port, err := strconv.Atoi(p)
		if err != nil || !validPort(port) {
			return false
		}
	}
	if u.Scheme == "https" {
		return true
	}
	if u.Scheme != "http" {
		return false
	}
	host := strings.ToLower(u.Hostname())
	switch host {
	case "localhost", "127.0.0.1":
	case "::1":
		host = "[::1]"
	default:
		return false
	}
	authority := strings.ToLower(u.Host)
	return authority == host || authority == host+":"+u.Port()
}
func tag(role, org string) string { return "tag:" + role + "-" + strings.ReplaceAll(org, "-", "") }
func (o *operator) bind(ctx context.Context, p scope, meshID string, c nodeConfig, stateKey *[32]byte) (nodeInfo, error) {
	o.stateMu.Lock()
	lifetime := o.lifetime
	if !o.contextOK(p) || ctx.Err() != nil || lifetime.ctx.Err() != nil {
		o.stateMu.Unlock()
		return nodeInfo{}, stale
	}
	if lifetime.expiredNodes[meshID] != "" {
		o.stateMu.Unlock()
		return nodeInfo{}, denied
	}
	if s := o.sessions[p.OperatorSessionID]; s != nil {
		o.stateMu.Unlock()
		if s.nodeID != meshID {
			return nodeInfo{}, denied
		}
		return s.info, nil
	}
	for _, s := range o.sessions {
		if s.nodeID == meshID {
			o.stateMu.Unlock()
			return nodeInfo{}, denied
		}
	}
	for id, nodeID := range lifetime.pendingBinds {
		if id == p.OperatorSessionID || nodeID == meshID {
			o.stateMu.Unlock()
			return nodeInfo{}, denied
		}
	}
	if !idOK(meshID) {
		o.stateMu.Unlock()
		return nodeInfo{}, invalid
	}
	lifetime.reserve(p.OperatorSessionID, meshID)
	o.stateMu.Unlock()
	published := false
	defer func() {
		if !published {
			o.stateMu.Lock()
			lifetime.release(p.OperatorSessionID)
			o.stateMu.Unlock()
		}
	}()

	join, cancel := context.WithTimeout(lifetime.ctx, 30*time.Second)
	defer cancel()
	stopRequest := context.AfterFunc(ctx, cancel)
	defer stopRequest()
	// Scope persistent keys to the Cloud/account/org/session and Cloud node incarnation.
	root := filepath.Join(o.dir, uuid.NewSHA1(uuid.NameSpaceURL, []byte(p.CloudOrigin)).String())
	for _, sub := range []string{"", p.AccountID, p.OrganizationID, p.OperatorSessionID} {
		root = filepath.Join(root, sub)
		if privateDir(root) != nil {
			return nodeInfo{}, unavailable
		}
	}
	if ctx.Err() != nil || lifetime.ctx.Err() != nil {
		return nodeInfo{}, stale
	}
	if join.Err() != nil {
		return nodeInfo{}, unavailable
	}
	aad := fmt.Sprintf("ddg-mesh-state-v1|op|%s|%s|%s|%s|%s", p.CloudOrigin, p.AccountID, p.OrganizationID, p.OperatorSessionID, meshID)
	node, lc, info, e := o.openNode(join, filepath.Join(root, meshID), c, stateKey, aad)
	o.stateMu.Lock()
	if !o.contextOK(p) || o.lifetime != lifetime || lifetime.pendingBinds[p.OperatorSessionID] != meshID || ctx.Err() != nil || lifetime.ctx.Err() != nil {
		e = stale
	} else if join.Err() != nil {
		e = unavailable
	}
	if e != nil {
		o.stateMu.Unlock()
		if node != nil {
			node.Close()
		}
		return nodeInfo{}, e
	}
	sessCtx, stop := context.WithCancel(lifetime.ctx)
	s := &session{id: p.OperatorSessionID, nodeID: meshID, ctx: sessCtx, cancel: stop, node: node, local: lc, info: info, dial: node.Dial, streams: map[*opStream]bool{}, forwards: map[net.Listener]bool{}, observations: map[target]*observation{}, changed: make(chan struct{})}
	o.sessions[s.id] = s
	lifetime.release(s.id)
	published = true
	go o.watchSession(s)
	go o.observe(s)
	o.stateMu.Unlock()
	return info, nil
}
func (o *operator) watchSession(s *session) {
	// Unlike the host watcher, retain the distinction between NeedsLogin and a missing map.
	noState := ipn.NoState
	defer o.updateControl(s, &ipn.Notify{State: &noState})
	w, e := s.local.WatchIPNBus(s.ctx, ipn.NotifyInitialState|ipn.NotifyInitialNetMap|ipn.NotifyNoPrivateKeys)
	if e != nil {
		return
	}
	defer w.Close()
	for {
		n, e := w.Next()
		if e != nil {
			return
		}
		if n.State != nil || n.NetMap != nil {
			o.updateControl(s, &n)
		}
	}
}

func (o *operator) updateControl(s *session, n *ipn.Notify) {
	o.stateMu.Lock()
	if o.sessions[s.id] != s {
		o.stateMu.Unlock()
		return
	}
	if n.State != nil {
		s.running = *n.State == ipn.Running
		if !s.running {
			s.control = control{}
		}
	}
	if n.NetMap != nil {
		s.control.self = n.NetMap.SelfNode
	}
	// The watcher starts only after Up succeeded. A missing initial map (or
	// transient non-running state) is not proof that this incarnation expired.
	if (n.State != nil && *n.State == ipn.NeedsLogin) || (s.control.self.Valid() && !liveNode(s.control.self)) {
		o.lifetime.expiredNodes[s.nodeID] = s.id
		o.retireSessionLocked(s)
		return
	}
	if n.NetMap != nil {
		s.control.peers = make(map[key.NodePublic]tailcfg.NodeView, len(n.NetMap.Peers))
		for _, p := range n.NetMap.Peers {
			s.control.peers[p.Key()] = p
		}
	}
	s.control.ready = s.running && liveNode(s.control.self)
	var close []*opStream
	for conn := range s.streams {
		if !o.peerOK(s, conn.t) {
			close = append(close, conn)
		}
	}
	o.stateMu.Unlock()
	for _, c := range close {
		c.Conn.Close()
	}
}

// retireSessionLocked fences the session, then releases stateMu before draining it.
func (o *operator) retireSessionLocked(s *session) {
	delete(o.sessions, s.id)
	lifetime := o.lifetime
	lifetime.reserve(s.id, s.nodeID)
	o.stateMu.Unlock()
	stopSession(s)
	o.stateMu.Lock()
	lifetime.release(s.id)
	o.stateMu.Unlock()
}

func (o *operator) peerOK(s *session, t target) bool {
	return o.sessions[s.id] == s && s.active && s.control.peer(t.NodePublicKey, t.MeshIP, tag("host", o.org.OrganizationID), t.HeadscaleNodeID)
}
func (o *operator) dial(ctx context.Context, s *session, t target, b *binding) (net.Conn, error) {
	pending, cancel := context.WithTimeout(ctx, handshake)
	defer cancel()
	stop := context.AfterFunc(s.ctx, cancel)
	defer stop()
	o.stateMu.Lock()
	if !o.peerOK(s, t) || ctx.Err() != nil {
		o.stateMu.Unlock()
		return nil, denied
	}
	s.pending.Add(1)
	o.stateMu.Unlock()
	defer s.pending.Done()
	port := hostPort
	if b != nil {
		port = routePort
	}
	c, e := s.dial(pending, "tcp", net.JoinHostPort(t.MeshIP.String(), strconv.Itoa(port)))
	if e != nil {
		return nil, unavailable
	}
	o.stateMu.Lock()
	if !o.peerOK(s, t) || ctx.Err() != nil || remoteIP(c) != t.MeshIP {
		o.stateMu.Unlock()
		c.Close()
		return nil, denied
	}
	if pending.Err() != nil {
		o.stateMu.Unlock()
		c.Close()
		return nil, unavailable
	}
	sc := &opStream{c, t}
	s.streams[sc] = true
	o.stateMu.Unlock()
	active := &trackedConn{Conn: c, done: func() {
		o.stateMu.Lock()
		if o.sessions[s.id] == s {
			delete(s.streams, sc)
		}
		o.stateMu.Unlock()
	}}
	if b != nil {
		abort := context.AfterFunc(pending, func() { c.Close() })
		defer abort()
		deadline, _ := pending.Deadline()
		c.SetDeadline(deadline)
		r := bufio.NewReader(c)
		var ack struct{ Result bool }
		if json.NewEncoder(c).Encode(routeHeader{b.ExposureID, t.MachineID, b.Slug, b.Protocol}) != nil || readFrame(r, &ack) != nil {
			// The host closes without an ACK on a refused app dial as well as
			// on admission failures. EOF alone is not evidence of denial.
			active.Close()
			return nil, unavailable
		}
		if !ack.Result {
			active.Close()
			return nil, denied
		}
		if !abort() || pending.Err() != nil {
			active.Close()
			return nil, unavailable
		}
		c.SetDeadline(time.Time{})
		active.Conn = bufferedConn{c, r}
	}
	return active, nil
}

type trackedConn struct {
	net.Conn
	done func()
	once sync.Once
}

func (c *trackedConn) Close() error { err := c.Conn.Close(); c.once.Do(c.done); return err }
func (o *operator) ipc(ctx context.Context, method string, raw json.RawMessage, c net.Conn, r *bufio.Reader) error {
	switch method {
	case "status":
		if e := decode(raw, &struct{}{}); e != nil {
			return e
		}
		return result(c, o.status())
	case "switch_org":
		var p struct {
			ExpectedDaemonBootID string
			ExpectedEpoch        *uint64
			organization
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		if !idOK(p.AccountID) || !idOK(p.OrganizationID) || !cloudOriginOK(p.CloudOrigin) || (p.OrgKind != "personal" && p.OrgKind != "team") {
			return invalid
		}
		v, e := o.switchOrg(p.ExpectedDaemonBootID, p.ExpectedEpoch, p.organization)
		if e != nil {
			return e
		}
		return result(c, v)
	case "bind_session":
		var p struct {
			scope
			MeshNodeID string
			StateKey   string `json:"stateKey"`
			nodeConfig
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		o.stateMu.Lock()
		current := o.contextOK(p.scope)
		o.stateMu.Unlock()
		if !current {
			return stale
		}
		var stateKey [32]byte
		defer clear(stateKey[:])
		if !p.nodeConfig.valid() || decodeStateKey(p.StateKey, &stateKey) != nil {
			return invalid
		}
		p.StateKey = ""
		join, cancel := bindRequestContext(ctx, r)
		defer cancel()
		v, e := o.bind(join, p.scope, p.MeshNodeID, p.nodeConfig, &stateKey)
		if e != nil {
			return e
		}
		return result(c, v)
	case "activate_session", "deactivate_session":
		var p scope
		if e := decode(raw, &p); e != nil {
			return e
		}
		o.stateMu.Lock()
		if !o.contextOK(p) {
			o.stateMu.Unlock()
			return stale
		}
		s := o.sessions[p.OperatorSessionID]
		if s == nil {
			// Cloud-driven deactivation may arrive after the watcher retired it.
			expired := false
			if method == "deactivate_session" {
				for _, id := range o.lifetime.expiredNodes {
					expired = expired || id == p.OperatorSessionID
				}
			}
			o.stateMu.Unlock()
			if expired {
				return result(c, true)
			}
			return stale
		}
		if method == "activate_session" {
			s.active = true
			o.stateMu.Unlock()
		} else {
			o.retireSessionLocked(s)
		}
		return result(c, true)
	case "dial_host":
		var p struct {
			scope
			Target target
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		s, e := o.active(p.scope)
		if e != nil {
			return e
		}
		if !p.Target.valid() {
			return invalid
		}
		dst, e := o.dial(ctx, s, p.Target, nil)
		if e != nil {
			return e
		}
		defer dst.Close()
		if s.ctx.Err() != nil {
			return stale
		}
		c.SetWriteDeadline(time.Now().Add(handshake))
		if result(c, true) != nil {
			return nil
		}
		c.SetWriteDeadline(time.Time{})
		bridge(bufferedConn{c, r}, dst)
		return nil
	case "sync_routes":
		var p struct {
			scope
			Routes []binding
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		return o.syncRoutes(p.scope, p.Routes, c)
	case "forward_start":
		var p struct {
			scope
			Route     binding
			LocalPort int
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		s, e := o.active(p.scope)
		if e != nil {
			return e
		}
		if !validRoute(p.Route.route) || !p.Route.Enabled || !p.Route.Target.valid() || p.LocalPort < 0 || p.LocalPort > 65535 {
			return invalid
		}
		return o.forward(s, p.Route, p.LocalPort, c, r)
	case "subscribe_events":
		var p scope
		if e := decode(raw, &p); e != nil {
			return e
		}
		s, e := o.active(p)
		if e != nil {
			return e
		}
		return o.subscribe(s, c, r)
	default:
		return invalid
	}
}
func (o *operator) active(p scope) (*session, error) {
	o.stateMu.Lock()
	defer o.stateMu.Unlock()
	s := o.sessions[p.OperatorSessionID]
	if !o.contextOK(p) || s == nil || !s.active {
		return nil, stale
	}
	return s, nil
}
func (o *operator) forward(s *session, b binding, port int, c net.Conn, r *bufio.Reader) error {
	l, e := net.Listen("tcp4", addr(port))
	if e != nil {
		return unavailable
	}
	defer l.Close()
	o.stateMu.Lock()
	if o.sessions[s.id] != s {
		o.stateMu.Unlock()
		return stale
	}
	s.forwards[l] = true
	o.stateMu.Unlock()
	defer func() {
		o.stateMu.Lock()
		if o.sessions[s.id] == s {
			delete(s.forwards, l)
		}
		o.stateMu.Unlock()
	}()
	if result(c, map[string]any{"address": l.Addr().String()}) != nil {
		return nil
	}
	fctx, cancel := context.WithCancel(s.ctx)
	defer cancel()
	go func() {
		select {
		case <-clientDone(r):
			cancel()
		case <-fctx.Done():
		}
	}()
	// The header describes transport, not the exposed application's protocol.
	b.Protocol = "tcp"
	_ = accept(fctx, l, func(src net.Conn) {
		dst, e := o.dial(fctx, s, b.Target, &b)
		if e != nil {
			return
		}
		defer dst.Close()
		stop := context.AfterFunc(fctx, func() { dst.Close() })
		defer stop()
		bridge(src, dst)
	})
	return nil
}
