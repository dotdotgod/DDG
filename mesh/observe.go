package main

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"net"
	"tailscale.com/tailcfg"
	"time"
)

type observation struct {
	TargetMachineID    string    `json:"targetMachineId"`
	TargetMeshNodeID   string    `json:"targetMeshNodeId"`
	ObserverMeshNodeID string    `json:"observerMeshNodeId"`
	ObserverSessionID  string    `json:"observerSessionId"`
	PathKind           string    `json:"pathKind"`
	DerpRegionCode     string    `json:"derpRegionCode,omitempty"`
	ObservedAt         time.Time `json:"observedAt"`
	Sequence           int64     `json:"sequence"`
}

func clientDone(r *bufio.Reader) <-chan struct{} {
	d := make(chan struct{})
	go func() { defer close(d); io.Copy(io.Discard, r) }()
	return d
}
func writeEvent(c net.Conn, v any) error {
	c.SetWriteDeadline(time.Now().Add(handshake))
	return json.NewEncoder(c).Encode(v)
}
func (o *operator) observe(s *session) {
	tick := time.NewTicker(time.Second)
	defer tick.Stop()
	for {
		select {
		case <-s.ctx.Done():
			return
		case <-tick.C:
		}
		o.stateMu.Lock()
		if o.sessions[s.id] != s {
			o.stateMu.Unlock()
			return
		}
		active := map[target]bool{}
		for c := range s.streams {
			active[c.t] = true
		}
		o.stateMu.Unlock()
		ctx, cancel := context.WithTimeout(s.ctx, time.Second)
		status, e := s.local.Status(ctx)
		cancel()
		if e != nil {
			continue
		}
		// Relay in Status is the peer's home region, not proof that this path used it.
		paths := make(map[target][2]string, len(active))
		for t := range active {
			p := status.Peer[t.NodePublicKey]
			if p == nil {
				continue
			}
			if p.CurAddr != "" {
				paths[t] = [2]string{"direct", ""}
				continue
			}
			ctx, cancel := context.WithTimeout(s.ctx, time.Second)
			pr, err := s.local.Ping(ctx, t.MeshIP, tailcfg.PingDisco)
			cancel()
			if err != nil || pr == nil || pr.Err != "" {
				continue
			}
			if pr.DERPRegionCode != "" {
				paths[t] = [2]string{"derp", pr.DERPRegionCode}
			} else if pr.Endpoint != "" && pr.PeerRelay == "" {
				paths[t] = [2]string{"direct", ""}
			}
		}
		o.stateMu.Lock()
		if o.sessions[s.id] != s {
			o.stateMu.Unlock()
			return
		}
		clear(active)
		for c := range s.streams {
			active[c.t] = true
		}
		now := time.Now()
		for t := range s.observations {
			if !active[t] {
				active[t] = false
			}
		}
		for t, connected := range active {
			path, region := "disconnected", ""
			if connected {
				p, observed := paths[t]
				if !observed {
					continue
				}
				path, region = p[0], p[1]
			}
			prev := s.observations[t]
			if prev != nil && prev.PathKind == path && prev.DerpRegionCode == region && (path == "disconnected" || now.Sub(prev.ObservedAt) < 59*time.Second) {
				continue
			}
			seq := now.UnixNano()
			if prev != nil && seq <= prev.Sequence {
				seq = prev.Sequence + 1
			}
			s.observations[t] = &observation{t.MachineID, t.MeshNodeID, s.nodeID, s.id, path, region, now, seq}
			close(s.changed)
			s.changed = make(chan struct{})
		}
		o.stateMu.Unlock()
	}
}
func (o *operator) subscribe(s *session, c net.Conn, r *bufio.Reader) error {
	if result(c, true) != nil {
		return nil
	}
	done := clientDone(r)
	seen := map[target]int64{}
	for {
		o.stateMu.Lock()
		var events []*observation
		for t, v := range s.observations {
			if v.Sequence > seen[t] {
				events = append(events, v)
				seen[t] = v.Sequence
			}
		}
		changed := s.changed
		o.stateMu.Unlock()
		for _, v := range events {
			if s.ctx.Err() != nil || writeEvent(c, v) != nil {
				return nil
			}
		}
		select {
		case <-s.ctx.Done():
			return nil
		case <-done:
			return nil
		case <-changed:
		}
	}
}
