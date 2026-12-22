#!/bin/sh
set -eu
# Run only in a disposable Bookworm container with --network none (see README).
release=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
exec python3 -I - "$release" "${1:-/fixtures}" <<'PY'
import base64
from contextlib import ExitStack
import ctypes
import fcntl
import io
import gzip
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pwd
import shutil
import socket
import ssl
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from urllib.parse import unquote

REPO = 'dotdotgod/DDG'
NOTICE = 'THIRD_PARTY_NOTICES.txt'
BINS = ('ddg', 'ddg-host', 'ddg-terminal-server')
FILES = (*BINS, NOTICE)
RELEASE, FIXTURES = map(Path, sys.argv[1:])
ARCH = os.uname().machine
USER = pwd.getpwnam('nobody')
assert os.getuid() == 0, 'root needed for disposable CA, dpkg, and non-root fixture setup'
assert not any(name != 'lo' and int(Path(f'/sys/class/net/{name}/flags').read_text(), 16) & 1
               for _, name in socket.if_nameindex()), 'use docker --network none'
assert Path('/.dockerenv').exists(), 'run only in the disposable Docker container'
ELF_MACHINE = {'aarch64': 183, 'x86_64': 62}
assert ARCH in ELF_MACHINE, f'unsupported Linux test architecture: {ARCH}'


def run(*args, **kw):
    return subprocess.run(args, check=True, **kw)


def openssl(*args):
    return subprocess.check_output(['/usr/bin/openssl', *args], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def owned(path, mode=0o700):
    path.mkdir(mode=mode)
    os.chown(path, USER.pw_uid, USER.pw_gid)
    return path


def digest(data):
    return hashlib.sha256(data).hexdigest()


def snapshot(*roots):
    result = {}
    for root in roots:
        for path in [root, *sorted(root.rglob('*'))]:
            if not path.exists():
                continue
            st = path.lstat()
            result[str(path)] = (st.st_ino, st.st_mode, digest(path.read_bytes()) if path.is_file() else None)
    return result


def demo_archive(version, path):
    with tarfile.open(path, 'w:gz', format=tarfile.USTAR_FORMAT) as archive:
        for name in FILES:
            source = FIXTURES / version / name
            info = archive.gettarinfo(str(source), arcname=name)
            if name == NOTICE:
                notice = source.read_bytes() + f'\nOffline fixture {version}\n'.encode()
                info.size = len(notice)
                archive.addfile(info, io.BytesIO(notice))
            else:
                with source.open('rb') as file:
                    archive.addfile(info, file)


def publish(root, version, key):
    output = root / version
    output.mkdir()
    asset = f'ddg-agents-{version}-linux-{ARCH}.tar.gz'
    demo_archive(version, output / asset)
    tag = 'v' + version
    run('python3', '-I', RELEASE / 'generate-manifest.py', '--tag', tag, '--artifacts-dir', output,
        '--sums-ed25519-key-file', key, '--sums-ed25519-key-id', 'fixture')
    return tag, {p.name: p.read_bytes() for p in output.iterdir()}


def sign_files(root, files, key, key_id='fixture'):
    sums_path = root / 'signed-input'
    sums_path.write_bytes(files['SHA256SUMS'])
    sig = openssl('pkeyutl', '-sign', '-rawin', '-inkey', key, '-in', sums_path)
    return json.dumps(dict(algorithm='ed25519', key_id=key_id, value=base64.b64encode(sig).decode())).encode()


def bad_archive(kind, name='ddg', size=0):
    # These are inert header bytes, not filesystem links or writes via a member name.
    info = tarfile.TarInfo(name)
    if kind == 'symlink':
        info.type, info.linkname = tarfile.SYMTYPE, 'inert-target'
    elif kind == 'hardlink':
        info.type, info.linkname = tarfile.LNKTYPE, 'inert-target'
    elif kind == 'type':
        info.type = tarfile.FIFOTYPE
    elif kind == 'path':
        info.name, info.size = '../inert-name', 1
    elif kind == 'absolute':
        info.name, info.size = '/inert-name', 1
    elif kind == 'size':
        info.size = size
    elif kind == 'duplicate':
        info.size = 1
        entry = info.tobuf(tarfile.USTAR_FORMAT) + b'x' + bytes(511)
        return gzip.compress(entry + entry + bytes(1024))
    return gzip.compress(info.tobuf(tarfile.USTAR_FORMAT) + bytes(1024))


def replace_once(text, old, new):
    assert text.count(old) == 1, old
    return text.replace(old, new)


with tempfile.TemporaryDirectory(prefix='t5-', dir='/tmp') as temp, ExitStack() as cleanup:
    work = Path(temp)
    work.chmod(0o755)
    for version in ('0.1.0', '0.1.1', '0.1.1-beta.1'):
        assert all((FIXTURES / version / name).is_file() for name in FILES), f'missing fixture files for {version}'
        for name in BINS:
            binary = FIXTURES / version / name
            with binary.open('rb') as file:
                header = file.read(20)
            assert header[:6] == b'\x7fELF\x02\x01' and int.from_bytes(header[18:20], 'little') == ELF_MACHINE[ARCH], (
                f'fixture must be a native {ARCH} ELF: {binary}')
        print('fixture', ARCH, version, *(digest((FIXTURES / version / name).read_bytes()) for name in BINS), flush=True)

    ca, ca_key = work / 'ca.crt', work / 'ca.key'
    crt, tls_key, csr = work / 'tls.crt', work / 'tls.key', work / 'tls.csr'
    openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', '/CN=T5 disposable CA',
            '-addext', 'basicConstraints=critical,CA:true', '-keyout', ca_key, '-out', ca)
    openssl('req', '-new', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=localhost', '-keyout', tls_key, '-out', csr)
    extensions = work / 'tls.ext'
    extensions.write_text('basicConstraints=critical,CA:false\nextendedKeyUsage=serverAuth\n'
                          'subjectAltName=DNS:localhost,DNS:github.com,DNS:api.github.com,DNS:objects.githubusercontent.com\n')
    openssl('x509', '-req', '-in', csr, '-CA', ca, '-CAkey', ca_key, '-CAcreateserial', '-days', '1', '-extfile', extensions, '-out', crt)
    shutil.copyfile(ca, '/usr/local/share/ca-certificates/ddg-t5-disposable.crt')
    run('update-ca-certificates', stdout=subprocess.DEVNULL)
    with Path('/etc/hosts').open('a') as hosts:
        hosts.write('\n127.0.0.1 github.com api.github.com objects.githubusercontent.com\n')
    key, wrong_key = work / 'fixture.pem', work / 'wrong.pem'
    for k in (key, wrong_key):
        openssl('genpkey', '-algorithm', 'ED25519', '-out', k)
    public = openssl('pkey', '-in', key, '-pubout').decode()
    releases = dict(publish(work, v, key) for v in ('0.1.0', '0.1.1', '0.1.1-beta.1'))
    old_tag, stable_tag, pre_tag = releases.keys()
    old_asset = f'ddg-agents-0.1.0-linux-{ARCH}.tar.gz'
    hits = []
    overrides = {}

    def info(tag):
        return {'tag_name': tag, 'draft': False, 'prerelease': '-beta' in tag}

    class HTTPS(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            path = unquote(self.path)
            host = self.headers['Host']
            hits.append((host, path))
            assert not self.headers.get('Authorization')
            api = f'/repos/{REPO}/releases'
            if path in overrides:
                status, headers, body = overrides[path]
            elif path == api + '/latest':
                status, headers, body = 200, {}, json.dumps(info(old_tag)).encode()
            elif path == api + '?per_page=100':
                # A draft and an older stable must not supersede the selected prerelease.
                status, headers, body = 200, {}, json.dumps([{**info('v9.9.9'), 'draft': True}, info(old_tag), info(pre_tag)]).encode()
            elif path.startswith(api + '/tags/') and (tag := path.rsplit('/', 1)[-1]) in releases:
                status, headers, body = 200, {}, json.dumps(info(tag)).encode()
            elif path.startswith(f'/{REPO}/releases/download/'):
                tag, name = path.split('/')[-2:]
                body = releases.get(tag, {}).get(name)
                if body is None:
                    status, headers, body = 404, {}, b'not found'
                elif name == 'SHA256SUMS' and host == 'localhost':
                    status, headers, body = 302, {'Location': 'https://objects.githubusercontent.com' + path}, b''
                else:
                    status, headers = 200, {}
            else:
                status, headers, body = 404, {}, b'not found'
            self.send_response(status)
            for k, v in headers.items():
                self.send_header(k, v)
            if 'Content-Length' not in headers:
                self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError, ssl.SSLEOFError):
                pass

    server = ThreadingHTTPServer(('127.0.0.1', 443), HTTPS)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(crt, tls_key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    cleanup.callback(server.server_close)
    cleanup.callback(server.shutdown)

    source = (RELEASE / 'install.sh').read_text()
    source = replace_once(source, 'PINS = {}', f'PINS = {dict(fixture=public)!r}')
    for host in ('api.github.com', 'github.com'):
        source = replace_once(source, f"= 'https://{host}'", "= 'https://localhost'")
    source = replace_once(source, 'HOSTS = {', "HOSTS = {'localhost', ")
    installer = work / 'install.sh'
    installer.write_text(source)
    preflight = work / 'preflight.sh'
    preflight.write_text(replace_once(source, 'os.umask(0o077)\n',
        "def preflight_only(event, _args):\n"
        "    if event in ('socket.__new__', 'tempfile.mkdtemp'):\n"
        "        raise ValueError('unexpected socket or staging access during preflight')\n"
        "sys.addaudithook(preflight_only)\n"
        'os.umask(0o077)\n'))
    observed = work / 'observed.sh'
    observed.write_text(replace_once(source, "                require(subprocess.run([*command, '--yes'], env=env).returncode == 0,",
        "                print('DELEGATE ' + json.dumps([list(map(str, [*command, '--yes'])), "
        "{key: env.get(key) for key in ('DDG_UPDATE_REPO', 'DDG_CONFIG_DIR', 'DDG_STATE_DIR', 'DDG_RUN_DIR')}]), flush=True)\n"
        "                require(subprocess.run([*command, '--yes'], env=env).returncode == 0,"))
    partial = work / 'partial.sh'
    partial.write_text(replace_once(source, '            os.link(stage / dest.name, dest)',
        "            if dest.name == 'ddg-terminal-server':\n"
        "                with dest.open('xb') as collision:\n"
        "                    collision.write(b'concurrent file')\n"
        '            os.link(stage / dest.name, dest)'))

    def environment(name):
        home = owned(work / name)
        return dict(PATH='/usr/bin:/bin', HOME=str(home), DDG_CONFIG_DIR=str(owned(home / 'c')),
                    DDG_STATE_DIR=str(owned(home / 's')), DDG_RUN_DIR=str(owned(home / 'r')),
                    DDG_UPDATE_REPO='custom/parent', GITHUB_TOKEN='inert-test-token')

    def unprivileged(args, env, **options):
        return subprocess.Popen(args, env=env, cwd=env['HOME'], user=USER.pw_uid, group=USER.pw_gid, extra_groups=[], **options)

    def command(args, env, error=None, root=False, input_text=None):
        options = dict(stdin=subprocess.PIPE if input_text is not None else subprocess.DEVNULL,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        proc = subprocess.Popen(args, env=env, **options) if root else unprivileged(args, env, **options)
        with proc:
            out, _ = proc.communicate(input_text, timeout=240)
        print(f'[{proc.returncode}] {" ".join(map(str, args))}\n{out}', end='', flush=True)
        assert (proc.returncode == 0 if error is None else proc.returncode != 0 and error in out), (error, out)
        return out

    def install(env, *args, error=None, script=installer, root=False):
        return command(['sh', script, *args], env, error, root)

    def unchanged(env, *args, error, script=installer):
        home = Path(env['HOME'])
        before = snapshot(home)
        install(env, *args, error=error, script=script)
        assert snapshot(home) == before, error

    def route(tag, name):
        return f'/{REPO}/releases/download/{tag}/{name}'

    verify = environment('verify')
    verify_home = Path(verify['HOME'])
    public_path = verify_home / 'trusted.pem'
    public_path.write_text(public)
    (verify_home / 'SHA256SUMS').write_bytes(releases[old_tag]['SHA256SUMS'])
    (verify_home / 'SHA256SUMS.sig').write_bytes(releases[old_tag]['SHA256SUMS.sig'])
    (verify_home / old_asset).write_bytes(releases[old_tag][old_asset])
    readme = (RELEASE.parent.parent / 'README.md').read_text().splitlines()
    start = next(i for i, line in enumerate(readme) if line.startswith("python3 -I - 'ddg-agents-"))
    recipe = '\n'.join(readme[start + 1:readme.index('PY', start + 1)])
    fingerprint = digest(openssl('pkey', '-pubin', '-in', public_path, '-outform', 'DER'))
    command(['python3', '-I', '-', old_asset, public_path, 'fixture', fingerprint], verify, input_text=recipe)
    command(['python3', '-I', '-', old_asset, public_path, 'fixture', '0' * 64], verify,
            error='Not the independently verified Ed25519 public key', input_text=recipe)
    sums = releases[old_tag]['SHA256SUMS']
    repeat = next(line for line in sums.splitlines() if line.endswith(b'  ' + old_asset.encode()))
    for suffix, error in ((b'', 'Missing SHA256SUMS record terminator'), (b'\n', 'Malformed or duplicate SHA256SUMS entry')):
        payload = sums + repeat + suffix
        (verify_home / 'SHA256SUMS').write_bytes(payload)
        (verify_home / 'SHA256SUMS.sig').write_bytes(sign_files(work, {'SHA256SUMS': payload}, key))
        command(['python3', '-I', '-', old_asset, public_path, 'fixture', fingerprint], verify, error=error, input_text=recipe)

    fresh = environment('a')
    default = Path(fresh['HOME']) / '.local'
    unchanged(fresh, error='keyset is not provisioned', script=RELEASE / 'install.sh')
    assert not hits
    install(fresh, error='as root', root=True)
    unchanged(fresh, '--prefix', '/usr/local', error='system prefixes')
    assert not hits
    install(fresh)
    assert (default / 'bin/ddg').read_bytes() == (FIXTURES / '0.1.0/ddg').read_bytes()
    assert stat.S_IMODE((default / 'bin/ddg').stat().st_mode) == 0o755
    assert stat.S_IMODE((default / 'share/doc/ddg-agents' / NOTICE).stat().st_mode) == 0o644
    before = snapshot(default)
    install(fresh, '--version', old_tag)
    assert snapshot(default) == before
    existing_notice = default / 'share/doc/ddg-agents' / NOTICE
    existing_notice.write_text('stale notice for already-installed genuine payload')
    install(fresh, '--version', old_tag)
    assert existing_notice.read_bytes().endswith(b'Offline fixture 0.1.0\n')
    assert snapshot(default / 'bin') == {p: v for p, v in before.items() if p.startswith(str(default / 'bin'))}
    start = len(hits)
    for env_key in ('DDG_RUN_DIR', 'DDG_STATE_DIR', 'XDG_RUNTIME_DIR', 'XDG_STATE_HOME'):
        for value in ('', 'relative/path'):
            unchanged(dict(fresh, **{env_key: value}), '--version', old_tag, script=preflight,
                      error=f'{env_key} must be an absolute path when set')
    assert len(hits) == start
    override_prefix = Path(fresh['HOME']) / 'custom prefix'
    install(fresh, '--prefix', override_prefix, '--version', old_tag)
    assert (override_prefix / 'bin/ddg').read_bytes() == (FIXTURES / '0.1.0/ddg').read_bytes()
    assert not list(Path(fresh['HOME']).glob('.*rc'))

    bad = environment('bad')
    bad_home = Path(bad['HOME'])
    prefix = bad_home / 'target'
    for redirect in ('https://outside.invalid/inert', 'http://localhost/inert', 'https://localhost@outside.invalid/inert'):
        start = len(hits)
        sums_route = route(old_tag, 'SHA256SUMS')
        overrides[sums_route] = (302, {'Location': '/hop'}, b'')
        overrides['/hop'] = (302, {'Location': redirect}, b'')
        unchanged(bad, '--prefix', prefix, error='disallowed HTTPS host')
        assert [p for _, p in hits[start:]] == [f'/repos/{REPO}/releases/latest', sums_route, '/hop']
    overrides.clear()
    overrides[f'/repos/{REPO}/releases/tags/{old_tag}'] = (200, {}, json.dumps({**info(old_tag), 'draft': True}).encode())
    unchanged(bad, '--prefix', prefix, '--version', old_tag, error='no matching published release')
    overrides.clear()
    original = releases[old_tag].copy()
    def override_files(**files):
        releases[old_tag] = original | files

    override_files(**{'SHA256SUMS.sig': sign_files(work, original, key, 'other')})
    unchanged(bad, '--prefix', prefix, error='unknown installer signing key ID')
    override_files(**{'SHA256SUMS.sig': sign_files(work, original, wrong_key)})
    unchanged(bad, '--prefix', prefix, error='signature verification failed')
    override_files(**{'SHA256SUMS': original['SHA256SUMS'] + b'\n'})
    unchanged(bad, '--prefix', prefix, error='signature verification failed')
    override_files(**{old_asset: original[old_asset] + b'not authenticated'})
    unchanged(bad, '--prefix', prefix, error='archive SHA-256 mismatch')
    rejected_archives = [
        (bad_archive(kind), error)
        for kind, error in (('symlink', 'unsupported tar entry type'), ('hardlink', 'unsupported tar entry type'),
                            ('type', 'unsupported tar entry type'), ('path', 'unexpected tar member path'),
                            ('absolute', 'unexpected tar member path'), ('duplicate', 'duplicate tar member'))
    ]
    for name, limit in (('ddg', 128), ('ddg-terminal-server', 128), ('ddg-host', 224)):
        rejected_archives.append((bad_archive('size', name, limit * 1024 * 1024 + 1), 'tar member exceeds size limit'))
    # At the host limit, the header passes size validation; the fixture is still rejected as incomplete.
    rejected_archives.append((bad_archive('size', 'ddg-host', 224 * 1024 * 1024), 'truncated tar member'))
    for bad_bytes, error in rejected_archives:
        sums = original['SHA256SUMS'].replace(digest(original[old_asset]).encode(), digest(bad_bytes).encode())
        override_files(**{old_asset: bad_bytes, 'SHA256SUMS': sums, 'SHA256SUMS.sig': sign_files(work, {'SHA256SUMS': sums}, key)})
        unchanged(bad, '--prefix', prefix, error=error)
    releases[old_tag] = original
    overrides[route(old_tag, old_asset)] = (200, {'Content-Length': str(256 * 1024 * 1024 + 1)}, b'')
    unchanged(bad, '--prefix', prefix, error='download exceeds size limit')
    overrides.clear()

    install(bad, '--prefix', prefix, script=partial, error='initial commit failed')
    assert list(prefix.glob('**/*')) == [prefix / 'bin', prefix / 'bin/ddg-terminal-server']
    assert (prefix / 'bin/ddg-terminal-server').read_bytes() == b'concurrent file'
    (prefix / 'bin/ddg-terminal-server').chmod(0o755)
    os.chown(prefix / 'bin/ddg-terminal-server', USER.pw_uid, USER.pw_gid)
    unchanged(bad, '--prefix', prefix, error='half-installed')
    prefix.chmod(0o777)
    unchanged(bad, '--prefix', prefix, error='unsafe directory')
    prefix.chmod(0o700)
    root_owned = bad_home / 'not-owned'
    root_owned.mkdir()
    unchanged(bad, '--prefix', root_owned, error='user-owned and writable')
    symlink = bad_home / 'link'
    symlink.symlink_to(prefix, target_is_directory=True)
    install(bad, '--prefix', symlink, error='unsafe directory')
    symlink.unlink()
    # Install an inert dpkg fixture into this disposable tree, not a system prefix.
    managed = owned(bad_home / 'managed')
    package_tree = work / 'package'
    (package_tree / 'DEBIAN').mkdir(parents=True)
    (package_tree / 'DEBIAN/control').write_text('Package: ddg-t5-fixture\nVersion: 1\nArchitecture: all\n'
                                               'Maintainer: T5 fixture <nobody@example.invalid>\nDescription: Disposable test ownership record\n')
    payload = package_tree / (managed / 'bin/ddg').relative_to('/')
    payload.parent.mkdir(parents=True)
    payload.write_bytes(b'not executable: package ownership fixture')
    package = work / 'fixture.deb'
    run('dpkg-deb', '--build', package_tree, package)
    run('dpkg', '--install', package)
    os.chown(managed / 'bin', USER.pw_uid, USER.pw_gid)
    unchanged(bad, '--prefix', managed, error='dpkg owns or diverts')
    run('dpkg', '--purge', 'ddg-t5-fixture')
    if not managed.exists():
        owned(managed)
    # A real diversion must also block even when the target is absent.
    owned_bin = managed / 'bin/ddg'
    run('dpkg-divert', '--quiet', '--no-rename', '--local', '--add', '--divert', str(owned_bin) + '.disabled', owned_bin)
    unchanged(bad, '--prefix', managed, error='dpkg owns or diverts')
    run('dpkg-divert', '--quiet', '--no-rename', '--local', '--remove', '--divert', str(owned_bin) + '.disabled', owned_bin)
    shadow = dict(bad, PATH=str(default / 'bin') + ':/usr/bin:/bin')
    unchanged(shadow, error='another ddg is on PATH')
    install(shadow, '--prefix', managed)

    old = environment('old')
    legacy = Path(old['HOME']) / 'p'
    install(old, '--prefix', legacy)
    # Separate inert old-CLI stub: never alter genuine binaries used in end-to-end tests.
    legacy_cli = legacy / 'bin/ddg'
    legacy_cli.unlink()
    legacy_cli.write_text('#!/bin/sh\ncase "$1" in\n--version) echo "ddg 0.1.0";;\n*) echo "No digest flag";;\nesac\n')
    legacy_cli.chmod(0o755)
    os.chown(legacy_cli, USER.pw_uid, USER.pw_gid)
    (legacy / 'share/doc/ddg-agents' / NOTICE).write_text('old CLI must not repair this stale notice')
    start = len(hits)
    for tag in (old_tag, stable_tag):
        unchanged(old, '--prefix', legacy, '--version', tag, script=preflight, error='cannot bind the manifest digest')
    assert len(hits) == start

    def case_upgrade(name):
        env = environment(name)
        home = Path(env['HOME'])
        prefix = home / 'p'
        install(env, '--prefix', prefix, '--version', old_tag)
        real = prefix / 'bin/ddg'
        command([real, 'update', 'config', '--repo', 'custom/configured', '--auto-check', 'off'], env)
        for var in ('DDG_CONFIG_DIR', 'DDG_STATE_DIR', 'DDG_RUN_DIR'):
            keep = Path(env[var]) / 'preserve'
            keep.write_text(var)
            os.chown(keep, USER.pw_uid, USER.pw_gid)
        return env, prefix

    def assert_fwd(out, env, prefix, version, channel, restart):
        observed_line = next(line for line in out.splitlines() if line.startswith('DELEGATE '))
        selected = releases[version]['SHA256SUMS'].splitlines()
        manifest_digest = next(line.split()[0].decode() for line in selected if line.endswith(b'  manifest.json'))
        args, forwarded = json.loads(observed_line.removeprefix('DELEGATE '))
        assert args == [str(prefix / 'bin/ddg'), 'update', 'apply', '--channel', channel, '--version', version,
                        '--expected-manifest-sha256', manifest_digest, *(['--restart-sessions'] if restart else []), '--yes']
        assert forwarded == {k: env[k] for k in ('DDG_STATE_DIR', 'DDG_CONFIG_DIR', 'DDG_RUN_DIR')} | {'DDG_UPDATE_REPO': REPO}

    env, prefix = case_upgrade('live')
    notice = prefix / 'share/doc/ddg-agents' / NOTICE
    prev_notice = notice.read_bytes()
    mismatched = unprivileged([override_prefix / 'bin/ddg-host', 'serve'], env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    def ready(proc, env):
        end = time.monotonic() + 10
        while time.monotonic() < end and proc.poll() is None:
            path = Path(env['DDG_RUN_DIR']) / 'host.sock'
            with socket.socket(socket.AF_UNIX) as conn:
                try:
                    conn.connect(str(path))
                except OSError:
                    time.sleep(0.05)
                else:
                    return
        raise AssertionError('genuine ddg-host did not bind host.sock')

    try:
        ready(mismatched, env)
        start = len(hits)
        install(env, '--prefix', prefix, '--version', stable_tag, error='active runtime prefix mismatch')
        assert len(hits) == start and notice.read_bytes() == prev_notice
    finally:
        mismatched.terminate()
        mismatched.wait(timeout=10)
    # Use a separate test environment rather than reusing the mismatched host's core/holder.
    env, prefix = case_upgrade('real')
    state = Path(env['DDG_STATE_DIR'])
    config = Path(env['DDG_CONFIG_DIR'])
    runtime = Path(env['DDG_RUN_DIR'])
    notice = prefix / 'share/doc/ddg-agents' / NOTICE
    prev_notice = notice.read_bytes()
    lock = state / 'update.lock'
    lock.touch(exist_ok=True)
    os.chown(lock, USER.pw_uid, USER.pw_gid)
    with lock.open('rb') as file:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        out = install(env, '--prefix', prefix, '--channel', 'stable', '--version', stable_tag, '--restart-sessions',
                      error='update.lock', script=observed)
        assert_fwd(out, env, prefix, stable_tag, 'stable', True)
        assert notice.read_bytes() == prev_notice
    before = snapshot(prefix, state, config, runtime)
    raw = releases[stable_tag]['manifest.json']
    overrides[route(stable_tag, 'manifest.json')] = (200, {}, raw + b'\n')
    print(f'same tag raw sha256 A={digest(raw)} B={digest(raw + bytes([10]))}', flush=True)
    start = len(hits)
    libc = ctypes.CDLL(None, use_errno=True)
    watch = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    assert watch >= 0, os.strerror(ctypes.get_errno())
    with os.fdopen(watch, 'rb', buffering=0) as events:
        for path in (Path(p) for p in before):
            if path.is_dir():
                # MODIFY | ATTRIB | MOVED_FROM/TO | CREATE | DELETE | DELETE_SELF | MOVE_SELF
                assert libc.inotify_add_watch(watch, os.fsencode(path), 0xFC6) >= 0, path
        out = install(env, '--prefix', prefix, '--version', stable_tag, error='does not match --expected-manifest-sha256', script=observed)
        assert events.read(65536) is None, 'same-tag refusal transiently modified prefix/config/state/run'
    assert_fwd(out, env, prefix, stable_tag, 'stable', False)
    assert snapshot(prefix, state, config, runtime) == before and notice.read_bytes() == prev_notice
    assert hits[start:] == [('localhost', f'/repos/{REPO}/releases/tags/{stable_tag}'),
                            ('localhost', route(stable_tag, 'SHA256SUMS')),
                            ('objects.githubusercontent.com', route(stable_tag, 'SHA256SUMS')),
                            ('localhost', route(stable_tag, 'SHA256SUMS.sig')),
                            ('github.com', route(stable_tag, 'manifest.json'))], hits[start:]
    print('same-tag refusal: manifest only; no prefix/config/state/run write events or diff', flush=True)
    overrides.clear()

    blockers = []

    def genuine_upgrade(env, prefix, tag, channel, *args):
        before = snapshot(prefix)
        start = len(hits)
        asset_route = route(tag, f'ddg-agents-{tag[1:]}-linux-{ARCH}.tar.gz')
        try:
            out = install(env, '--prefix', prefix, *args, script=observed)
        except AssertionError as error:
            # Do not mask T1 failures, but finish the other independent coverage first.
            actual = error.args[0][1]
            if 'install_dir_not_writable: File exists (os error 17)' not in actual:
                raise
            assert_fwd(actual, env, prefix, tag, channel, False)
            assert ('github.com', asset_route) in hits[start:] and ('localhost', asset_route) not in hits[start:]
            assert snapshot(prefix) == before, 'failed T1 changed the installed binaries or notice'
            blockers.append(f'{channel} {tag}: genuine T1 EEXIST after archive download; binaries and notice untouched')
            return False
        assert_fwd(out, env, prefix, tag, channel, False)
        assert ('github.com', asset_route) in hits[start:] and ('localhost', asset_route) in hits[start:]
        for name in BINS:
            assert (prefix / 'bin' / name).read_bytes() == (FIXTURES / tag[1:] / name).read_bytes()
        assert (prefix / 'share/doc/ddg-agents' / NOTICE).read_bytes().endswith(f'Offline fixture {tag[1:]}\n'.encode())
        return True

    host_log = work / 'runtime.log'
    with host_log.open('w') as log:
        host = unprivileged([prefix / 'bin/ddg-host', 'serve'], env, stdout=log, stderr=log)
        ready(host, env)
        config_before = snapshot(config)
        try:
            updated = genuine_upgrade(env, prefix, stable_tag, 'stable', '--version', stable_tag)
        finally:
            print(host_log.read_text(), end='', flush=True)
        assert snapshot(config) == config_before
        assert all((Path(env[var]) / 'preserve').read_text() == var for var in ('DDG_CONFIG_DIR', 'DDG_STATE_DIR', 'DDG_RUN_DIR'))
        if updated:
            before = snapshot(prefix)
            install(env, '--prefix', prefix, '--version', stable_tag)
            assert snapshot(prefix) == before

    env, prefix = case_upgrade('pre')
    genuine_upgrade(env, prefix, pre_tag, 'prerelease', '--channel', 'prerelease')
    if blockers:
        sys.exit('BLOCKED (fresh installs, notice refresh, installer negatives and raw digest gate passed):\n' + '\n'.join(blockers))
    print('PASS: offline non-root installer and genuine T1 updates; no production pins or credentials', flush=True)
PY
