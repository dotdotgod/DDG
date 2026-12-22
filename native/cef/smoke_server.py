import http.server
import pathlib
import sys
import time
import urllib.parse

root = pathlib.Path(sys.argv[1])
html = b"""<!doctype html><meta charset=utf-8><h1>DDG CEF smoke</h1>
<div id="moving" style="width:40px;height:40px;background:coral"></div>
<script>
if (window.open('/popup') !== null) throw Error('popup was not denied');
let start, count = 0;
requestAnimationFrame(function tick(now) {
  if (start === undefined) start = now;
  moving.style.transform = 'translateX(' + count * 3 + 'px)';
  if (count++ < 60) requestAnimationFrame(tick);
  else fetch('/raf?ms=' + (now - start));
});
</script>"""



class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        if url.path == '/':
            body = html
        elif url.path in ('/links', '/link-frame'):
            kind = 'frame' if url.path == '/link-frame' else url.query
            content = {
                'ordinary': '<a href="/ordinary">Ordinary link</a>',
                'blank': '<a href="/blank" target="_blank">New-tab link</a>',
                'post': '<form action="/popup-post" method="post" target="_blank"><button>Post</button></form>',
                'userinfo': f'<a href="http://test@127.0.0.1:{self.server.server_port}/popup-userinfo" target="_blank">Userinfo</a>',
                'unsafe': '<a href="data:text/html,unsafe" target="_blank">Unsafe scheme</a>',
                'iframe': '<iframe src="/link-frame" style="border:0"></iframe>',
                'frame': '<a href="/popup-frame" target="_blank">Iframe link</a>',
                'inactive': '<a href="/popup-inactive" target="_blank">Inactive link</a>',
                'hidden': '<a href="/popup-hidden" target="_blank">Hidden link</a>',
                'stale': """<a href="/popup-stale" target="_blank"
                    onclick="history.replaceState(null, '', '#changed')">Stale link</a>""",
                'script': """<button onclick="window.open('/popup-script')">Script popup</button>""",
            }.get(kind)
            if content is None:
                self.send_error(404)
                return
            body = ('''<!doctype html><title>Link fixture</title>
<style>body{margin:0} a,button{display:block;width:200px;height:32px}</style>
<script>
if (top === window) window.open('/popup-auto');
function report(title) {
  if (top === window) document.title = title;
  else top.postMessage(title, location.origin);
}
addEventListener('message', event => {if (event.origin === location.origin) report(event.data);});
addEventListener('pointermove', event => {if (event.isTrusted) report('Trusted pointer moved');});
addEventListener('pointerdown', event => {if (event.isTrusted) report('Trusted pointer pressed');});
addEventListener('click', event => {if (event.isTrusted) report('Trusted click');});
</script>''' + content).encode()
        elif url.path in ('/ordinary', '/blank'):
            body = b'<!doctype html><title>Link destination</title>'
        elif url.path == '/other':
            body = '<!doctype html><meta charset=utf-8><title>DDG other 🧭</title>'.encode()
        elif url.path == '/set':
            body = b'''<!doctype html><script>
localStorage.setItem('ddg', 'stored');
document.cookie = 'ddg=stored; Path=/';
document.title = 'stored';
</script>'''
        elif url.path == '/read':
            body = b'''<!doctype html><script>
document.title = (localStorage.getItem('ddg') || 'empty') + ':' +
    (document.cookie.includes('ddg=stored') ? 'stored' : 'empty');
</script>'''
        elif url.path == '/download':
            body = b'CEF smoke download'
            self.send_response(200)
            self.send_header('Content-Type', 'application/octet-stream')
            self.send_header('Content-Disposition', 'attachment; filename=smoke.txt')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        elif url.path == '/pending':
            # Leave the navigation pending longer than the smoke test's stop timeout.
            time.sleep(8)
            return
        elif url.path == '/raf':
            elapsed = float(urllib.parse.parse_qs(url.query)['ms'][0])
            (root / 'result').write_text(f'60 rAF intervals in {elapsed:.1f} ms ({60000 / elapsed:.1f} Hz)\n')
            body = b'OK'
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/html; charset=utf-8')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
    (root / 'port.tmp').write_text(str(server.server_port))
    (root / 'port.tmp').rename(root / 'port')
    server.serve_forever()
