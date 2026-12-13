package main

import (
	"context"
	"encoding/base32"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"regexp"
	"strings"

	"github.com/google/uuid"
)

var slugPattern = regexp.MustCompile(`^[a-z0-9]([a-z0-9-]{0,14}[a-z0-9])?$`)
var prefixPattern = regexp.MustCompile(`^[a-z0-9]{1,8}$`)

func validRoute(r route) bool {
	return idOK(r.ExposureID) && slugPattern.MatchString(r.Slug) && validPort(r.Port) && (r.Protocol == "http" || r.Protocol == "tcp")
}
func previewAuthority(prefix, exposure, node string, port int) (string, error) {
	if !prefixPattern.MatchString(prefix) || !idOK(exposure) || !idOK(node) || !validPort(port) {
		return "", invalid
	}
	b32 := base32.StdEncoding.WithPadding(base32.NoPadding)
	a, b := uuid.MustParse(exposure), uuid.MustParse(node)
	return fmt.Sprintf("%s-%s-%s.localhost:%d", prefix, strings.ToLower(b32.EncodeToString(a[:])), strings.ToLower(b32.EncodeToString(b[:])), port), nil
}

type previewBinding struct {
	binding
	authority string
	ctx       context.Context
	cancel    context.CancelFunc
}

func (o *operator) syncRoutes(p scope, next []binding, w io.Writer) error {
	o.stateMu.Lock()
	s := o.sessions[p.OperatorSessionID]
	if !o.contextOK(p) || s == nil || !s.active {
		o.stateMu.Unlock()
		return stale
	}
	hosts := map[string]string{}
	entries := make(map[string]previewBinding, len(next))
	duplicates := map[string]bool{}
	for _, b := range next {
		if !validRoute(b.route) || !b.Target.valid() || !b.Enabled || b.Protocol != "http" {
			o.stateMu.Unlock()
			return invalid
		}
		name, e := previewAuthority(b.PreviewRoutePrefix, b.ExposureID, s.nodeID, o.port)
		if e != nil {
			o.stateMu.Unlock()
			return e
		}
		if hosts[b.ExposureID] != "" {
			duplicates[b.ExposureID] = true
		}
		hosts[b.ExposureID] = "http://" + name
		entries[b.ExposureID] = previewBinding{binding: b, authority: name}
	}
	for id := range duplicates {
		delete(entries, id)
	}
	for id, old := range s.bindings {
		if entry, ok := entries[id]; ok && entry.binding == old.binding {
			entries[id] = old
		} else {
			old.cancel()
		}
	}
	for id, entry := range entries {
		if entry.ctx == nil {
			entry.ctx, entry.cancel = context.WithCancel(s.ctx)
			entries[id] = entry
		}
	}
	s.bindings = entries
	o.stateMu.Unlock()
	if len(duplicates) > 0 {
		return fmt.Errorf("duplicate_binding")
	}
	return result(w, hosts)
}
func (o *operator) previewFor(authority string) (*session, previewBinding) {
	o.stateMu.Lock()
	defer o.stateMu.Unlock()
	var s *session
	var b previewBinding
	for _, x := range o.sessions {
		if !x.active {
			continue
		}
		for _, v := range x.bindings {
			if v.authority == authority {
				if s != nil {
					return nil, previewBinding{}
				}
				s, b = x, v
			}
		}
	}
	if s == nil || b.ctx.Err() != nil || !o.peerOK(s, b.Target) {
		return nil, previewBinding{}
	}
	return s, b
}

func (o *operator) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	s, b := o.previewFor(r.Host)
	origin := "http://" + r.Host
	if s == nil || !previewOriginOK(r, origin) {
		http.Error(w, "Forbidden", http.StatusForbidden)
		return
	}
	o.proxy(s, b, origin, w, r)
}
func previewOriginOK(r *http.Request, origin string) bool {
	if len(r.Header.Values("Upgrade")) != 0 || (r.Method != "GET" && r.Method != "HEAD" && r.Method != "OPTIONS") {
		a := r.Header.Values("Origin")
		return len(a) == 1 && a[0] == origin
	}
	return true
}
func (o *operator) proxy(s *session, b previewBinding, origin string, w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithCancel(r.Context())
	defer cancel()
	stop := context.AfterFunc(b.ctx, cancel)
	defer stop()
	current := func() bool {
		sess, entry := o.previewFor(r.Host)
		return sess == s && entry.ctx == b.ctx
	}
	if b.ctx.Err() != nil {
		http.Error(w, "Forbidden", 403)
		return
	}
	upstream := &url.URL{Scheme: "http", Host: addr(b.Port)}
	// Transport detaches its dial context from request cancellation. This transport serves only this request.
	tr := &http.Transport{DisableKeepAlives: true, DialContext: func(context.Context, string, string) (net.Conn, error) {
		if !current() {
			return nil, stale
		}
		return o.dial(ctx, s, b.Target, &b.binding)
	}}
	p := httputil.ReverseProxy{Transport: tr, FlushInterval: -1, Rewrite: func(q *httputil.ProxyRequest) {
		q.SetURL(upstream)
		q.Out.Host = fmt.Sprintf("localhost:%d", b.Port)
		q.Out.Header.Del("Forwarded")
		for k := range q.Out.Header {
			if strings.HasPrefix(strings.ToLower(k), "x-forwarded-") {
				q.Out.Header.Del(k)
			}
		}
		q.SetXForwarded()
	}, ModifyResponse: func(resp *http.Response) error {
		if !current() {
			return stale
		}
		return rewriteResponse(resp, origin, b.Port)
	}, ErrorHandler: func(w http.ResponseWriter, _ *http.Request, err error) {
		if errors.Is(err, denied) || errors.Is(err, stale) || (!errors.Is(err, unsafeRedirect) && !current()) {
			http.Error(w, "Forbidden", http.StatusForbidden)
			return
		}
		http.Error(w, "Bad Gateway", http.StatusBadGateway)
	}}
	p.ServeHTTP(w, r.WithContext(ctx))
}

var unsafeRedirect = errors.New("unsafe preview redirect")

func rewriteResponse(resp *http.Response, origin string, port int) error {
	if loc := resp.Header.Values("Location"); len(loc) > 0 {
		if len(loc) != 1 {
			return unsafeRedirect
		}
		raw := strings.TrimSpace(loc[0])
		l, e := url.Parse(raw)
		if e != nil || strings.Contains(raw, "\\") {
			return unsafeRedirect
		}
		if l.IsAbs() || l.Host != "" || strings.HasPrefix(raw, "//") {
			if l.User != nil || l.Opaque != "" || (l.Scheme != "" && l.Scheme != "http") || (l.Host != addr(port) && l.Host != fmt.Sprintf("localhost:%d", port)) {
				return unsafeRedirect
			}
			p, _ := url.Parse(origin)
			l.Host, l.Scheme = p.Host, p.Scheme
			resp.Header.Set("Location", l.String())
		}
	}
	cookies := resp.Header.Values("Set-Cookie")
	resp.Header.Del("Set-Cookie")
	for _, c := range cookies {
		p := strings.Split(c, ";")
		parts := p[:1]
		for _, a := range p[1:] {
			k, _, _ := strings.Cut(a, "=")
			if !strings.EqualFold(strings.TrimSpace(k), "domain") {
				parts = append(parts, a)
			}
		}
		resp.Header.Add("Set-Cookie", strings.Join(parts, ";"))
	}
	return nil
}
func previewListen(port int) (net.Listener, error) { return net.Listen("tcp4", addr(port)) }
