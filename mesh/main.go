package main

import (
	"context"
	"flag"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"syscall"
	"time"

	"tailscale.com/logtail"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "ddg-mesh:", err)
		os.Exit(1)
	}
}
func run() error {
	if len(os.Args) < 2 {
		return invalid
	}
	mode := os.Args[1]
	if mode != "host-serve" && mode != "operator-serve" {
		return invalid
	}
	fs := flag.NewFlagSet(mode, flag.ContinueOnError)
	runDir := fs.String("run-dir", "", "private IPC directory")
	state := fs.String("state-dir", "", "private state directory")
	port := fs.Int("preview-port", 18080, "preview loopback port")
	org := fs.String("organization-id", "", "host organization UUID")
	machine := fs.String("machine-id", "", "host machine UUID")
	meshID := fs.String("mesh-node-id", "", "host MeshNode UUID")
	controlURL := fs.String("control-url", "", "Headscale HTTPS client URL")
	hostname := fs.String("hostname", "", "Headscale node name")
	if fs.Parse(os.Args[2:]) != nil || fs.NArg() != 0 || !filepath.IsAbs(*runDir) || !filepath.IsAbs(*state) || !validPort(*port) {
		return invalid
	}
	for _, p := range []string{*runDir, *state} {
		if e := privateDir(p); e != nil {
			return e
		}
	}
	logtail.Disable()
	// Never let tsnet use a different session's ambient credentials.
	for _, name := range []string{"TS_AUTHKEY", "TS_CLIENT_SECRET", "TS_CLIENT_ID", "TS_ID_TOKEN", "TS_AUDIENCE"} {
		if err := os.Unsetenv(name); err != nil {
			return err
		}
	}
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()
	sock := "mesh-operator.sock"
	if mode == "host-serve" {
		sock = "mesh-host.sock"
	}
	l, e := listenIPC(filepath.Join(*runDir, sock))
	if e != nil {
		return e
	}
	defer l.Close()
	errs := make(chan error, 3)
	if mode == "host-serve" {
		if !idOK(*org) || !idOK(*machine) || !idOK(*meshID) {
			return invalid
		}
		nodeCtx, stop := context.WithTimeout(ctx, 120*time.Second)
		defer stop()
		joinKey := os.Getenv("DDG_MESH_AUTH_KEY")
		if err := os.Unsetenv("DDG_MESH_AUTH_KEY"); err != nil {
			return err
		}
		cfg := nodeConfig{*controlURL, *hostname, joinKey}
		if !cfg.valid() {
			return invalid
		}
		s, lc, info, e := openNode(nodeCtx, filepath.Join(*state, *meshID), cfg)
		stop()
		if e != nil {
			return e
		}
		defer s.Close()
		h := newHost(*org, *machine, filepath.Join(*runDir, "host.sock"))
		h.info = info
		go watch(ctx, lc, h.updateControl)
		var ls []net.Listener
		for _, p := range []int{hostPort, routePort} {
			tl, e := s.Listen("tcp", ":"+strconv.Itoa(p))
			if e != nil {
				return unavailable
			}
			defer tl.Close()
			ls = append(ls, tl)
		}
		go func() { errs <- serveIPC(ctx, l, h.ipc) }()
		go func() { errs <- h.serve(ctx, ls[0], lc, false) }()
		go func() { errs <- h.serve(ctx, ls[1], lc, true) }()
	} else {
		o := newOperator(ctx, *state, *port)
		defer o.drain()
		p, e := previewListen(*port)
		if e != nil {
			return unavailable
		}
		defer p.Close()
		srv := &http.Server{Handler: o, ReadHeaderTimeout: handshake}
		defer srv.Close()
		go func() { errs <- serveIPC(ctx, l, o.ipc) }()
		go func() { errs <- srv.Serve(p) }()
	}
	select {
	case <-ctx.Done():
		return nil
	case e := <-errs:
		if ctx.Err() != nil {
			return nil
		}
		return e
	}
}
