package main

import (
	"bytes"
	"context"
	"flag"
	"fmt"
	"io"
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

const maxHostBootstrap = 64 << 10

func readHostBootstrap(ctx context.Context, stdin io.Reader, key *[32]byte) (string, error) {
	line := make(chan []byte)
	// Inherited stdin pipes do not support Go read deadlines on every platform.
	// If startup times out, run returns and the process exits without waiting for stdin.
	go func() {
		b := make([]byte, maxHostBootstrap+1)
		n, err := io.ReadFull(stdin, b)
		if err == io.ErrUnexpectedEOF {
			b = b[:n]
		} else {
			clear(b)
			b = nil
		}
		select {
		case line <- b:
		case <-ctx.Done():
			clear(b)
		}
	}()
	select {
	case <-ctx.Done():
		return "", invalid
	case b := <-line:
		defer clear(b)
		if ctx.Err() != nil || len(b) == 0 || bytes.IndexByte(b, '\n') != len(b)-1 {
			return "", invalid
		}
		var p struct {
			AuthKey  *string `json:"authKey"`
			StateKey string  `json:"stateKey"`
		}
		if decode(b, &p) != nil || p.AuthKey == nil || decodeStateKey(p.StateKey, key) != nil {
			return "", invalid
		}
		return *p.AuthKey, nil
	}
}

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
	for _, name := range []string{"TS_AUTHKEY", "TS_AUTH_KEY", "TS_CLIENT_SECRET", "TS_CLIENT_ID", "TS_ID_TOKEN", "TS_AUDIENCE", "DDG_MESH_AUTH_KEY", "DDG_MESH_STATE_KEY"} {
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
		cfg := nodeConfig{ControlURL: *controlURL, Hostname: *hostname}
		if !cfg.valid() {
			return invalid
		}
		bootstrapCtx, stopBootstrap := context.WithTimeout(ctx, 5*time.Second)
		var stateKey [32]byte
		cfg.AuthKey, e = readHostBootstrap(bootstrapCtx, os.Stdin, &stateKey)
		stopBootstrap()
		if e != nil {
			return e
		}
		aad := fmt.Sprintf("ddg-mesh-state-v1|host|%s|%s|%s", *org, *machine, *meshID)
		s, lc, info, e := openNode(nodeCtx, filepath.Join(*state, *meshID), cfg, &stateKey, aad)
		cfg.AuthKey = ""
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
