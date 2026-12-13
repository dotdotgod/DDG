package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"time"
)

const (
	hostPort  = 41600
	routePort = 41601
	handshake = 2 * time.Second
)

var (
	stale       = errors.New("stale_context")
	denied      = errors.New("access_denied")
	invalid     = errors.New("invalid_request")
	unavailable = errors.New("unavailable")
)

type request struct {
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
}
type reply struct {
	Result any    `json:"result,omitempty"`
	Error  string `json:"error,omitempty"`
}

func result(c io.Writer, v any) error { return json.NewEncoder(c).Encode(reply{Result: v}) }
func failure(c io.Writer, e error)    { _ = json.NewEncoder(c).Encode(reply{Error: e.Error()}) }
func decode(b []byte, v any) error {
	b = bytes.TrimSpace(b)
	if len(b) == 0 || b[0] != '{' {
		return invalid
	}
	d := json.NewDecoder(bytes.NewReader(b))
	d.DisallowUnknownFields()
	if d.Decode(v) != nil || d.Decode(new(any)) != io.EOF {
		return invalid
	}
	return nil
}
func readFrame(r *bufio.Reader, v any) error {
	var b []byte
	for {
		p, e := r.ReadSlice('\n')
		if len(b)+len(p) > 1<<20 {
			return invalid
		}
		b = append(b, p...)
		if e == nil {
			return decode(b, v)
		}
		if e != bufio.ErrBufferFull {
			return e
		}
	}
}

type bufferedConn struct {
	net.Conn
	r *bufio.Reader
}

func (c bufferedConn) Read(p []byte) (int, error) { return c.r.Read(p) }
func bridge(a, b net.Conn) {
	defer a.Close()
	defer b.Close()
	done := make(chan struct{})
	go func() { io.Copy(a, b); a.Close(); close(done) }()
	io.Copy(b, a)
	b.Close()
	a.Close()
	<-done
}
func accept(ctx context.Context, l net.Listener, f func(net.Conn)) error {
	stop := context.AfterFunc(ctx, func() { l.Close() })
	defer stop()
	for {
		c, e := l.Accept()
		if e != nil {
			return e
		}
		go func() { defer c.Close(); f(c) }()
	}
}
func serveIPC(ctx context.Context, l net.Listener, f func(context.Context, string, json.RawMessage, net.Conn, *bufio.Reader) error) error {
	return accept(ctx, l, func(c net.Conn) {
		stop := context.AfterFunc(ctx, func() { c.Close() })
		defer stop()
		c.SetDeadline(time.Now().Add(handshake))
		r := bufio.NewReader(c)
		var req request
		if readFrame(r, &req) != nil {
			failure(c, invalid)
			return
		}
		c.SetDeadline(time.Time{})
		if e := f(ctx, req.Method, req.Params, c, r); e != nil {
			failure(c, e)
		}
	})
}

// A bind connection has no inbound stream after its request frame. Its owner
// closes the connection on return, which also releases the blocked reader.
func bindRequestContext(ctx context.Context, r *bufio.Reader) (context.Context, context.CancelFunc) {
	ctx, cancel := context.WithCancel(ctx)
	go func() {
		defer cancel()
		io.Copy(io.Discard, r)
	}()
	return ctx, cancel
}

func addr(port int) string { return fmt.Sprintf("127.0.0.1:%d", port) }
func validPort(n int) bool { return n > 0 && n <= 65535 }
