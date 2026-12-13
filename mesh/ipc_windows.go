package main

import (
	"context"
	"fmt"
	"hash/fnv"
	"net"
	"os"
	"path/filepath"
	"unicode/utf16"
	"unsafe"

	"github.com/Microsoft/go-winio"
	"golang.org/x/sys/windows"
)

func userSID() (*windows.SID, error) {
	u, e := windows.GetCurrentProcessToken().GetTokenUser()
	if e != nil {
		return nil, e
	}
	return u.User.Sid, nil
}
func security(dir bool) (string, error) {
	s, e := userSID()
	if e != nil {
		return "", e
	}
	inherit := ""
	if dir {
		inherit = "OICI"
	}
	return fmt.Sprintf("O:%sD:P(A;%s;GA;;;%s)", s, inherit, s), nil
}
func checkACL(sd *windows.SECURITY_DESCRIPTOR, dir bool) error {
	user, e := userSID()
	if e != nil {
		return e
	}
	owner, _, e := sd.Owner()
	if e != nil || !owner.Equals(user) {
		return denied
	}
	acl, _, e := sd.DACL()
	if e != nil || acl == nil || acl.AceCount != 1 {
		return denied
	}
	var ace *windows.ACCESS_ALLOWED_ACE
	if windows.GetAce(acl, 0, &ace) != nil || ace.Header.AceType != windows.ACCESS_ALLOWED_ACE_TYPE || !(*windows.SID)(unsafe.Pointer(&ace.SidStart)).Equals(user) {
		return denied
	}
	if dir {
		bits, _, e := sd.Control()
		if e != nil || bits&windows.SE_DACL_PROTECTED == 0 || ace.Header.AceFlags&3 != 3 {
			return denied
		}
	}
	return nil
}
func checkPrivate(path string, mode os.FileMode) error {
	f, e := os.Lstat(path)
	if e != nil {
		return e
	}
	if f.Mode().Type() != mode.Type() {
		return denied
	}
	sd, e := windows.GetNamedSecurityInfo(path, windows.SE_FILE_OBJECT, windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION)
	if e != nil {
		return e
	}
	return checkACL(sd, mode.IsDir())
}
func privateDir(path string) error {
	str, e := security(true)
	if e != nil {
		return e
	}
	sd, e := windows.SecurityDescriptorFromString(str)
	if e != nil {
		return e
	}
	name, e := windows.UTF16PtrFromString(path)
	if e != nil {
		return e
	}
	sa := windows.SecurityAttributes{Length: uint32(unsafe.Sizeof(windows.SecurityAttributes{})), SecurityDescriptor: sd}
	if e = windows.CreateDirectory(name, &sa); e != nil && e != windows.ERROR_ALREADY_EXISTS {
		return e
	}
	return checkPrivate(path, os.ModeDir|0700)
}
func pipeName(path string) (string, error) {
	parent, e := windows.UTF16PtrFromString(filepath.Dir(path))
	if e != nil {
		return "", e
	}
	h, e := windows.CreateFile(parent, 0, windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE|windows.FILE_SHARE_DELETE, nil, windows.OPEN_EXISTING, windows.FILE_FLAG_BACKUP_SEMANTICS, 0)
	if e != nil {
		return "", e
	}
	defer windows.CloseHandle(h)
	buf := make([]uint16, 32768)
	n, e := windows.GetFinalPathNameByHandle(h, &buf[0], uint32(len(buf)), 0)
	if e != nil || n >= uint32(len(buf)) {
		return "", unavailable
	}
	base := filepath.Base(path)
	full := filepath.Join(windows.UTF16ToString(buf[:n]), base)
	hash := fnv.New64a()
	for _, u := range utf16.Encode([]rune(full)) {
		hash.Write([]byte{byte(u), byte(u >> 8)})
	}
	return fmt.Sprintf(`\\.\pipe\ddg-%016x-%s`, hash.Sum64(), base), nil
}
func samePipeUser(c net.Conn, server bool) bool {
	fd, ok := c.(interface{ Fd() uintptr })
	if !ok {
		return false
	}
	h := windows.Handle(fd.Fd())
	var pid uint32
	if server {
		if windows.GetNamedPipeClientProcessId(h, &pid) != nil {
			return false
		}
	} else {
		sd, e := windows.GetSecurityInfo(h, windows.SE_KERNEL_OBJECT, windows.OWNER_SECURITY_INFORMATION)
		if e != nil {
			return false
		}
		owner, _, e := sd.Owner()
		me, se := userSID()
		if e != nil || se != nil || !owner.Equals(me) {
			return false
		}
		if windows.GetNamedPipeServerProcessId(h, &pid) != nil {
			return false
		}
	}
	p, e := windows.OpenProcess(windows.PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
	if e != nil {
		return false
	}
	defer windows.CloseHandle(p)
	var token windows.Token
	if windows.OpenProcessToken(p, windows.TOKEN_QUERY, &token) != nil {
		return false
	}
	defer token.Close()
	peer, e := token.GetTokenUser()
	me, se := userSID()
	return e == nil && se == nil && peer.User.Sid.Equals(me)
}

type sidListener struct{ net.Listener }

func (l sidListener) Accept() (net.Conn, error) {
	for {
		c, e := l.Listener.Accept()
		if e != nil {
			return nil, e
		}
		if samePipeUser(c, true) {
			return c, nil
		}
		c.Close()
	}
}
func listenIPC(path string) (net.Listener, error) {
	name, e := pipeName(path)
	if e != nil {
		return nil, e
	}
	s, e := security(false)
	if e != nil {
		return nil, e
	}
	l, e := winio.ListenPipe(name, &winio.PipeConfig{SecurityDescriptor: s})
	if e != nil {
		return nil, e
	}
	return sidListener{l}, nil
}
func dialPublic(ctx context.Context, path string) (net.Conn, error) {
	name, e := pipeName(path)
	if e != nil {
		return nil, e
	}
	c, e := winio.DialPipeAccessImpLevel(ctx, name, windows.GENERIC_READ|windows.GENERIC_WRITE|windows.READ_CONTROL, winio.PipeImpLevelIdentification)
	if e != nil {
		return nil, e
	}
	if !samePipeUser(c, false) {
		c.Close()
		return nil, denied
	}
	return c, nil
}
