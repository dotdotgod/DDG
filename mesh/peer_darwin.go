package main

import (
	"golang.org/x/sys/unix"
	"net"
	"os"
)

func sameUser(c *net.UnixConn) bool {
	raw, e := c.SyscallConn()
	if e != nil {
		return false
	}
	ok := false
	e = raw.Control(func(fd uintptr) {
		cred, e := unix.GetsockoptXucred(int(fd), unix.SOL_LOCAL, unix.LOCAL_PEERCRED)
		ok = e == nil && cred.Uid == uint32(os.Geteuid())
	})
	return e == nil && ok
}
