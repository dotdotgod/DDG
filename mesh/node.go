package main

import (
	"context"
	"net"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/ipn/store"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/types/key"
	"time"
)

func noLog(string, ...any) {}

type nodeConfig struct {
	ControlURL string `json:"controlUrl"`
	Hostname   string `json:"hostname"`
	AuthKey    string `json:"authKey"`
}
type nodeInfo struct {
	NodePublicKey key.NodePublic `json:"nodePublicKey"`
	MeshIP        netip.Addr     `json:"meshIp"`
}

func (c nodeConfig) valid() bool {
	u, e := url.Parse(c.ControlURL)
	return e == nil && u.Scheme == "https" && u.Hostname() != "" && u.User == nil
}

func openNode(ctx context.Context, dir string, c nodeConfig) (*tsnet.Server, *local.Client, nodeInfo, error) {
	if e := privateDir(dir); e != nil {
		return nil, nil, nodeInfo{}, unavailable
	}
	files, e := os.ReadDir(dir)
	if e != nil {
		return nil, nil, nodeInfo{}, unavailable
	}
	for _, f := range files {
		if checkPrivate(filepath.Join(dir, f.Name()), 0600) != nil {
			return nil, nil, nodeInfo{}, unavailable
		}
	}
	path := filepath.Join(dir, "tailscaled.state")
	st, e := store.NewFileStore(noLog, path)
	if e != nil {
		return nil, nil, nodeInfo{}, unavailable
	}
	if checkPrivate(path, 0600) != nil {
		return nil, nil, nodeInfo{}, unavailable
	}
	s := &tsnet.Server{Dir: dir, Store: st, ControlURL: c.ControlURL, Hostname: c.Hostname, AuthKey: c.AuthKey, UserLogf: noLog}
	status, e := s.Up(ctx)
	if e != nil || status.Self == nil || len(status.TailscaleIPs) == 0 {
		s.Close()
		return nil, nil, nodeInfo{}, unavailable
	}
	s.AuthKey = ""
	lc, e := s.LocalClient()
	if e != nil {
		s.Close()
		return nil, nil, nodeInfo{}, unavailable
	}
	return s, lc, nodeInfo{status.Self.PublicKey, status.TailscaleIPs[0]}, nil
}
func liveNode(n tailcfg.NodeView) bool {
	return n.Valid() && !n.Expired() && (n.KeyExpiry().IsZero() || n.KeyExpiry().After(time.Now()))
}

type control struct {
	ready bool
	peers map[key.NodePublic]tailcfg.NodeView
	self  tailcfg.NodeView
}

func (c control) peer(k key.NodePublic, ip netip.Addr, tag string, id tailcfg.NodeID) bool {
	n := c.peers[k]
	return c.ready && liveNode(c.self) && liveNode(n) && (id == 0 || id == n.ID()) && slices.Contains(n.Tags().AsSlice(), tag) && slices.ContainsFunc(n.Addresses().AsSlice(), func(p netip.Prefix) bool { return p.Addr() == ip })
}
func watch(ctx context.Context, lc *local.Client, update func(control)) {
	c := control{}
	running := false
	defer func() { update(control{}) }()
	w, e := lc.WatchIPNBus(ctx, ipn.NotifyInitialState|ipn.NotifyInitialNetMap|ipn.NotifyNoPrivateKeys)
	if e != nil {
		return
	}
	defer w.Close()
	for {
		n, e := w.Next()
		if e != nil {
			return
		}
		if n.State == nil && n.NetMap == nil {
			continue
		}
		if n.State != nil {
			running = *n.State == ipn.Running
			if !running {
				c = control{}
			}
		}
		if n.NetMap != nil {
			c.self = n.NetMap.SelfNode
			c.peers = make(map[key.NodePublic]tailcfg.NodeView, len(n.NetMap.Peers))
			for _, p := range n.NetMap.Peers {
				c.peers[p.Key()] = p
			}
		}
		c.ready = running && liveNode(c.self)
		update(c)
	}
}
func remoteIP(c net.Conn) netip.Addr {
	a, e := netip.ParseAddrPort(c.RemoteAddr().String())
	if e != nil {
		return netip.Addr{}
	}
	return a.Addr().Unmap()
}
