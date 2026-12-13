//go:build darwin || linux

package main

import (
	"context"
	"net"
	"os"
	"syscall"
)

func checkPrivate(path string, mode os.FileMode) error {
	fi, e := os.Lstat(path)
	if e != nil {
		return e
	}
	if fi.Mode() != mode || fi.Sys().(*syscall.Stat_t).Uid != uint32(os.Geteuid()) {
		return denied
	}
	return nil
}
func privateDir(path string) error {
	if e := os.Mkdir(path, 0700); e != nil && !os.IsExist(e) {
		return e
	}
	return checkPrivate(path, os.ModeDir|0700)
}

type privateListener struct{ *net.UnixListener }

func (l privateListener) Accept() (net.Conn, error) {
	for {
		c, e := l.AcceptUnix()
		if e != nil {
			return nil, e
		}
		if sameUser(c) {
			return c, nil
		}
		c.Close()
	}
}
func listenIPC(path string) (net.Listener, error) {
	l, e := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if e != nil {
		return nil, e
	}
	if e = os.Chmod(path, 0600); e == nil {
		e = checkPrivate(path, os.ModeSocket|0600)
	}
	if e != nil {
		l.Close()
		return nil, e
	}
	return privateListener{l}, nil
}
func dialPublic(ctx context.Context, path string) (net.Conn, error) {
	if e := checkPrivate(path, os.ModeSocket|0600); e != nil {
		return nil, e
	}
	c, e := (&net.Dialer{}).DialContext(ctx, "unix", path)
	if e != nil {
		return nil, e
	}
	if !sameUser(c.(*net.UnixConn)) {
		c.Close()
		return nil, denied
	}
	return c, nil
}
