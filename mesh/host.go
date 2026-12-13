package main

import (
	"bufio"
	"context"
	"encoding/json"
	"net"
	"net/netip"
	"slices"
	"sync"
	"tailscale.com/client/local"
	"tailscale.com/client/tailscale/apitype"
	"tailscale.com/types/key"
	"time"

	"github.com/google/uuid"
)

type lease struct {
	Boot       string           `json:"hostBootId"`
	Generation uint64           `json:"credentialGeneration"`
	Seq        uint64           `json:"leaseSeq"`
	Started    int64            `json:"requestStartedAtMonotonic"`
	Verdict    string           `json:"verdict"`
	Keys       []key.NodePublic `json:"allowedOperatorKeys"`
}
type route struct {
	ExposureID string `json:"exposureId"`
	Slug       string `json:"routeSlug"`
	Protocol   string `json:"protocol"`
	Port       int    `json:"targetPort"`
	Enabled    bool   `json:"enabled"`
}
type routeHeader struct {
	ExposureID string `json:"exposureId"`
	MachineID  string `json:"expectedMachineId"`
	Slug       string `json:"routeSlug"`
	Protocol   string `json:"protocol"`
}
type hostStream struct {
	conn  net.Conn
	peer  key.NodePublic
	ip    netip.Addr
	route route
}
type host struct {
	stateMu                    sync.Mutex
	boot, org, machine, socket string
	info                       nodeInfo
	origin                     time.Time
	gen, seq, revision         uint64
	last, deadline             time.Time // confirmed request start and its expiry
	leaseActive                bool      // latest verdict authorizes new streams
	enabled                    bool
	allowed                    map[key.NodePublic]bool
	routes                     map[string]route
	streams                    map[net.Conn]hostStream
	control                    control
	timer                      *time.Timer
	changed                    chan struct{}
	refresh                    chan struct{}
}

func newHost(org, machine, socket string) *host {
	return &host{boot: uuid.NewString(), org: org, machine: machine, socket: socket, origin: time.Now(), streams: map[net.Conn]hostStream{}, changed: make(chan struct{}), refresh: make(chan struct{}, 1)}
}
func (h *host) signal() { close(h.changed); h.changed = make(chan struct{}) }
func (h *host) take(match func(hostStream) bool) []net.Conn {
	var out []net.Conn
	for c, s := range h.streams {
		if match(s) {
			delete(h.streams, c)
			out = append(out, c)
		}
	}
	return out
}
func closeConns(cs []net.Conn) {
	for _, c := range cs {
		c.Close()
	}
}
func (h *host) valid(s hostStream) bool {
	return h.enabled && time.Now().Before(h.deadline) && h.allowed[s.peer] && h.control.peer(s.peer, s.ip, tag("op", h.org), 0) && (s.route.ExposureID == "" || h.routes[s.route.Slug] == s.route)
}
func (h *host) prune() []net.Conn { return h.take(func(s hostStream) bool { return !h.valid(s) }) }
func (h *host) updateControl(c control) {
	h.stateMu.Lock()
	h.control = c
	cs := h.prune()
	h.stateMu.Unlock()
	closeConns(cs)
}
func (h *host) applyLease(l lease) error {
	h.stateMu.Lock()
	if l.Boot != h.boot || l.Generation < h.gen || (l.Generation == h.gen && l.Seq <= h.seq) {
		h.stateMu.Unlock()
		return stale
	}
	if l.Generation == 0 || l.Seq == 0 || l.Started < 0 || l.Started > time.Since(h.origin).Nanoseconds() || (l.Verdict != "Active" && l.Verdict != "TransientError" && l.Verdict != "DefinitiveRevoked") {
		h.stateMu.Unlock()
		return invalid
	}
	now := time.Now()
	var closed []net.Conn
	newGeneration := l.Generation != h.gen
	if newGeneration || !now.Before(h.deadline) {
		closed = h.take(func(hostStream) bool { return true })
	}
	h.gen, h.seq = l.Generation, l.Seq
	started := h.origin.Add(time.Duration(l.Started))
	h.leaseActive = l.Verdict == "Active" && now.Before(started.Add(30*time.Second))
	// A same-generation outage is not a revocation or a renewal.
	if l.Verdict != "TransientError" || newGeneration || !now.Before(h.deadline) {
		if h.timer != nil {
			h.timer.Stop()
		}
		h.last, h.deadline = time.Time{}, time.Time{}
		h.allowed = nil
	}
	if h.leaseActive {
		h.last, h.deadline = started, started.Add(30*time.Second)
		h.allowed = make(map[key.NodePublic]bool, len(l.Keys))
		for _, k := range l.Keys {
			h.allowed[k] = true
		}
		h.timer = time.AfterFunc(time.Until(h.deadline), func() { h.stateMu.Lock(); cs := h.prune(); h.stateMu.Unlock(); closeConns(cs) })
	}
	cs := append(closed, h.prune()...)
	h.signal()
	h.stateMu.Unlock()
	closeConns(cs)
	return nil
}
func (h *host) admit(ctx context.Context, c net.Conn, k key.NodePublic, ip netip.Addr, rh *routeHeader) (route, error) {
	h.stateMu.Lock()
	if !h.enabled || !h.control.peer(k, ip, tag("op", h.org), 0) {
		h.stateMu.Unlock()
		return route{}, denied
	}
	if len(h.streams) == 0 && (!h.leaseActive || time.Since(h.last) > 2*time.Second) {
		requested := time.Now()
		select {
		case h.refresh <- struct{}{}:
		default:
		}
		gen, seq := h.gen, h.seq
		for h.last.Before(requested) && h.enabled && (h.gen == gen && h.seq == seq || h.leaseActive) {
			changed := h.changed
			h.stateMu.Unlock()
			select {
			case <-ctx.Done():
				return route{}, denied
			case <-changed:
			}
			h.stateMu.Lock()
		}
	}
	defer h.stateMu.Unlock()
	if ctx.Err() != nil || !h.leaseActive {
		return route{}, denied
	}
	s := hostStream{conn: c, peer: k, ip: ip}
	if rh != nil {
		r := h.routes[rh.Slug]
		protocolOK := rh.Protocol == "tcp" || (rh.Protocol == "http" && r.Protocol == "http")
		if !r.Enabled || r.ExposureID != rh.ExposureID || rh.MachineID != h.machine || !protocolOK {
			return route{}, denied
		}
		s.route = r
	}
	if !h.valid(s) {
		return route{}, denied
	}
	h.streams[c] = s
	h.signal()
	return s.route, nil
}
func (h *host) remove(c net.Conn) {
	h.stateMu.Lock()
	delete(h.streams, c)
	h.signal()
	h.stateMu.Unlock()
}
func (h *host) serve(ctx context.Context, l net.Listener, lc *local.Client, preview bool) error {
	return accept(ctx, l, func(c net.Conn) { h.handle(ctx, c, lc.WhoIs, preview) })
}
func (h *host) handle(ctx context.Context, c net.Conn, whoIs func(context.Context, string) (*apitype.WhoIsResponse, error), preview bool) {
	pending, cancel := context.WithTimeout(ctx, handshake)
	defer cancel()
	c.SetDeadline(time.Now().Add(handshake))
	r := bufio.NewReader(c)
	var hdr *routeHeader
	if preview {
		hdr = new(routeHeader)
		if readFrame(r, hdr) != nil {
			return
		}
	}
	who, e := whoIs(pending, c.RemoteAddr().String())
	if e != nil || who.Node == nil || !slices.Contains(who.Node.Tags, tag("op", h.org)) {
		return
	}
	rt, e := h.admit(pending, c, who.Node.Key, remoteIP(c), hdr)
	if e != nil {
		return
	}
	defer h.remove(c)
	var dst net.Conn
	if preview {
		dst, e = (&net.Dialer{}).DialContext(pending, "tcp4", addr(rt.Port))
	} else {
		dst, e = dialPublic(pending, h.socket)
	}
	if e != nil {
		return
	}
	defer dst.Close()
	h.stateMu.Lock()
	s, registered := h.streams[c]
	stillAllowed := registered && h.valid(s)
	h.stateMu.Unlock()
	if !stillAllowed {
		return
	}
	if preview && result(c, true) != nil {
		return
	}
	c.SetDeadline(time.Time{})
	bridge(bufferedConn{c, r}, dst)
}
func (h *host) ipc(ctx context.Context, method string, raw json.RawMessage, c net.Conn, r *bufio.Reader) error {
	switch method {
	case "status", "begin_lease":
		if e := decode(raw, &struct{}{}); e != nil {
			return e
		}
		h.stateMu.Lock()
		n := len(h.streams)
		h.stateMu.Unlock()
		return result(c, map[string]any{"hostBootId": h.boot, "requestStartedAtMonotonic": time.Since(h.origin).Nanoseconds(), "activeStreams": n, "node": h.info})
	case "apply_lease":
		var l lease
		if e := decode(raw, &l); e != nil {
			return e
		}
		if e := h.applyLease(l); e != nil {
			return e
		}
	case "set_remote_access":
		var p struct {
			HostBootID string
			Enabled    *bool
		}
		if e := decode(raw, &p); e != nil || p.Enabled == nil {
			return invalid
		}
		if p.HostBootID != h.boot {
			return stale
		}
		h.stateMu.Lock()
		h.enabled = *p.Enabled
		cs := h.prune()
		h.signal()
		h.stateMu.Unlock()
		closeConns(cs)
	case "sync_routes":
		var p struct {
			HostBootID       string
			SnapshotRevision uint64
			Routes           []route
		}
		if e := decode(raw, &p); e != nil {
			return e
		}
		if p.HostBootID != h.boot {
			return stale
		}
		if e := h.syncRoutes(p.SnapshotRevision, p.Routes); e != nil {
			return e
		}
	case "subscribe_lease_requests":
		if e := decode(raw, &struct{}{}); e != nil {
			return e
		}
		if result(c, true) != nil {
			return nil
		}
		done := clientDone(r)
		for {
			select {
			case <-ctx.Done():
				return nil
			case <-done:
				return nil
			case <-h.refresh:
				if writeEvent(c, map[string]any{"event": "lease_refresh", "hostBootId": h.boot}) != nil {
					return nil
				}
			}
		}
	default:
		return invalid
	}
	return result(c, true)
}
func (h *host) syncRoutes(rev uint64, routes []route) error {
	next := map[string]route{}
	ids := map[string]bool{}
	for _, r := range routes {
		if !validRoute(r) || next[r.Slug].Slug != "" || ids[r.ExposureID] {
			return invalid
		}
		next[r.Slug] = r
		ids[r.ExposureID] = true
	}
	h.stateMu.Lock()
	if rev <= h.revision {
		h.stateMu.Unlock()
		return stale
	}
	h.routes = next
	h.revision = rev
	cs := h.prune()
	h.stateMu.Unlock()
	closeConns(cs)
	return nil
}
