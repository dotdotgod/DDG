#!/bin/sh
# Standalone GNU/Linux installer. Python handles structured inputs and bounded I/O.
exec /usr/bin/python3 -I - "$@" <<'PY'
import argparse
import base64
import gzip
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import ssl
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
from urllib.parse import quote, urljoin, urlsplit

# K1: add independently provisioned installer SPKI PEM pins by key ID. Never use updater keys.
PINS = {}
REPO = 'dotdotgod/DDG'
API = 'https://api.github.com'
WEB = 'https://github.com'
HOSTS = {'github.com', 'api.github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com'}
BINARIES = ('ddg-host', 'ddg-terminal-server', 'ddg')
NOTICE = 'THIRD_PARTY_NOTICES.txt'
MIB = 1024 * 1024
ARCHIVE_LIMIT = 256 * MIB
MEMBER_LIMITS = dict.fromkeys(BINARIES, 128 * MIB) | {'ddg-host': 224 * MIB, NOTICE: 4 * MIB}
NUMBER = r'(?:0|[1-9][0-9]*)'
PRE = rf'(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
TAG = re.compile(rf'v?({NUMBER})\.({NUMBER})\.({NUMBER})(?:-({PRE}(?:\.{PRE})*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?')
UID = os.getuid()


def require(ok, message):
    if not ok:
        raise ValueError(message)


def interrupted(sig, _frame):
    raise ValueError('installer I/O timed out' if sig == signal.SIGALRM else 'installation interrupted')


def fetch(url, path, limit):
    # Explicit system roots; no user curl config, proxies, credentials, or automatic redirects.
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile='/etc/ssl/certs/ca-certificates.crt')
    signal.alarm(180)
    try:
        for hop in range(6):
            require(url.isascii() and not re.search(r'[\x00-\x20\x7f\\#]', url), 'invalid HTTPS URL')
            target = urlsplit(url)
            require(target.scheme == 'https' and target.netloc in HOSTS, 'disallowed HTTPS host or redirect')
            connection = http.client.HTTPSConnection(target.netloc, timeout=15, context=context)
            try:
                resource = target.path or '/'
                if target.query:
                    resource += '?' + target.query
                connection.request('GET', resource, headers={'User-Agent': 'DDG-installer', 'Accept-Encoding': 'identity'})
                response = connection.getresponse()
                if response.status in (301, 302, 303, 307, 308):
                    locations = response.headers.get_all('Location', [])
                    require(hop < 5 and len(locations) == 1 and locations[0], 'invalid redirect or redirect limit')
                    require(not re.search(r'[\x00-\x20\x7f\\#]', locations[0]), 'invalid redirect URL')
                    url = urljoin(url, locations[0])
                    continue
                require(response.status == 200, f'HTTPS request failed (HTTP {response.status})')
                lengths = response.headers.get_all('Content-Length', [])
                require(not lengths or (len(lengths) == 1 and lengths[0].isascii() and lengths[0].isdigit()
                                        and int(lengths[0]) <= limit), 'download exceeds size limit or invalid length')
                with path.open('xb') as out:
                    left = limit
                    while block := response.read(min(MIB, left + 1)):
                        left -= len(block)
                        require(left >= 0, 'download exceeds size limit')
                        out.write(block)
                    require(not lengths or limit - left == int(lengths[0]), 'incomplete download')
                return
            finally:
                connection.close()
    finally:
        signal.alarm(0)


def json_file(path):
    def unique(pairs):
        result = dict(pairs)
        require(len(result) == len(pairs), 'duplicate JSON fields')
        return result
    return json.loads(path.read_text(encoding='utf-8'), object_pairs_hook=unique)


def semver(tag):
    match = TAG.fullmatch(tag) if isinstance(tag, str) and len(tag) <= 128 else None
    require(match, 'invalid release tag (expected SemVer)')
    major, minor, patch, pre = match.groups()
    rank = tuple((0, int(part)) if part.isdigit() else (1, part) for part in pre.split('.')) if pre else ()
    return int(major), int(minor), int(patch), not pre, rank


def resolve(args, work):
    channel = args.channel or ('prerelease' if args.version and not semver(args.version)[3] else 'stable')
    require(not args.version or channel != 'stable' or semver(args.version)[3], 'a prerelease tag requires the prerelease channel')
    releases = f'{API}/repos/{REPO}/releases'
    suffix = ('/tags/' + quote(args.version, safe='')) if args.version else ('/latest' if channel == 'stable' else '?per_page=100')
    path = work / 'release.json'
    fetch(releases + suffix, path, 2 * MIB)
    data = json_file(path)
    candidates = data if isinstance(data, list) and not args.version and channel == 'prerelease' else [data]
    tags = []
    for item in candidates:
        if not isinstance(item, dict) or item.get('draft') is not False or type(item.get('prerelease')) is not bool:
            continue
        tag = item.get('tag_name')
        try:
            version = semver(tag)
        except ValueError:
            continue
        if item['prerelease'] == version[3] or (channel == 'stable' and item['prerelease']):
            continue
        if args.version is None or args.version == tag:
            tags.append((version, tag))
    require(tags, 'no matching published release for the selected tag/channel')
    return max(tags)[1], channel


def verify_sums(base, work):
    sums = work / 'SHA256SUMS'
    envelope = work / 'SHA256SUMS.sig'
    fetch(base + '/SHA256SUMS', sums, 64 * 1024)
    fetch(base + '/SHA256SUMS.sig', envelope, 4 * 1024)
    sig = json_file(envelope)
    require(isinstance(sig, dict) and set(sig) == {'algorithm', 'key_id', 'value'} and sig['algorithm'] == 'ed25519'
            and isinstance(sig['key_id'], str) and isinstance(sig['value'], str), 'invalid Ed25519 signature envelope')
    pin = PINS.get(sig['key_id'])
    require(pin, 'unknown installer signing key ID')
    raw = base64.b64decode(sig['value'], validate=True)
    require(len(raw) == 64 and base64.b64encode(raw).decode() == sig['value'], 'invalid Ed25519 signature encoding')
    key, detached = work / 'public.pem', work / 'detached'
    key.write_text(pin, encoding='ascii')
    detached.write_bytes(raw)
    check = subprocess.run(['/usr/bin/openssl', 'pkeyutl', '-verify', '-pubin', '-inkey', key,
                            '-rawin', '-in', sums, '-sigfile', detached], stdout=subprocess.DEVNULL,
                           stdin=subprocess.DEVNULL, env={'OPENSSL_CONF': '/dev/null'}, timeout=10)
    require(check.returncode == 0, 'SHA256SUMS signature verification failed')
    entries = {}
    payload = sums.read_bytes()
    require(payload.endswith(b'\n'), 'invalid SHA256SUMS record termination')
    for line in payload[:-1].split(b'\n'):
        match = re.fullmatch(rb'([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)', line)
        require(match, 'invalid SHA256SUMS record')
        digest, name = (s.decode('ascii') for s in match.groups())
        require(name not in entries, 'duplicate SHA256SUMS asset')
        entries[name] = digest
    return entries


def sha(path):
    h = hashlib.sha256()
    with path.open('rb') as file:
        for block in iter(lambda: file.read(MIB), b''):
            h.update(block)
    return h.hexdigest()


def extract(source, stage):
    # Release Linux archives are flat USTAR. Inspect raw headers, including type, before using any member data.
    seen = set()
    total = 0
    with gzip.open(source, 'rb') as stream:
        while True:
            header = stream.read(512)
            if header == bytes(512):
                trailer = stream.read(MIB + 1)
                require(512 <= len(trailer) <= MIB and len(trailer) % 512 == 0 and not any(trailer), 'invalid tar trailer')
                break
            require(len(header) == 512 and header[257:265] == b'ustar\x0000' and not any(header[345:500])
                    and header[156:157] in (b'0', b'\0') and not any(header[157:257]), 'unsupported tar entry type or header')
            member = tarfile.TarInfo.frombuf(header, 'ascii', 'strict')
            name = member.name
            require(name in MEMBER_LIMITS and header[:100] == name.encode().ljust(100, b'\0'), 'unexpected tar member path')
            require(name not in seen, 'duplicate tar member')
            require(re.fullmatch(rb'[0-7]{11}\x00', header[124:136]) and 0 < member.size <= MEMBER_LIMITS[name], 'tar member exceeds size limit or is empty')
            total += member.size
            require(total <= ARCHIVE_LIMIT, 'expanded tar exceeds size limit')
            seen.add(name)
            with (stage / name).open('xb') as out:
                left = member.size
                while left:
                    block = stream.read(min(MIB, left))
                    require(block, 'truncated tar member')
                    out.write(block)
                    left -= len(block)
                out.flush()
                os.fchmod(out.fileno(), 0o644 if name == NOTICE else 0o755)
                os.fsync(out.fileno())
            padding = (-member.size) % 512
            require(stream.read(padding) == bytes(padding), 'invalid tar member padding')
    require(seen == MEMBER_LIMITS.keys(), 'archive must contain exactly the three binaries and notice')


def directory(path, writable=False):
    """Check existing ancestors without following links; return the deepest existing directory."""
    nearest = Path('/')
    for part in reversed((path, *path.parents)[:-1]):
        try:
            meta = part.lstat()
        except FileNotFoundError:
            break
        mode = meta.st_mode
        require(stat.S_ISDIR(mode) and meta.st_uid in (0, UID)
                and (not mode & 0o022 or (meta.st_uid == 0 and mode & stat.S_ISVTX)), f'unsafe directory: {part}')
        nearest = part
    if writable:
        meta = nearest.stat()
        require(meta.st_uid == UID and os.access(nearest, os.W_OK | os.X_OK), f'destination must be user-owned and writable: {nearest}')
    return nearest


def regular(path, executable=False):
    try:
        meta = path.lstat()
    except FileNotFoundError:
        return False
    require(stat.S_ISREG(meta.st_mode) and meta.st_uid == UID and not meta.st_mode & 0o022
            and (not executable or (meta.st_mode & stat.S_IXUSR and os.access(path, os.X_OK))), f'unsafe installed file: {path}')
    return True


def unmanaged(path):
    if not Path('/var/lib/dpkg').exists():
        return
    require(Path('/var/lib/dpkg/status').is_file(), 'cannot check dpkg ownership')
    pattern = re.sub(r'([\\*?\[])', r'\\\1', str(path))
    result = subprocess.run(['/usr/bin/dpkg-query', '--admindir=/var/lib/dpkg', '-S', '--', pattern],
                            env={'LC_ALL': 'C'}, capture_output=True, text=True, timeout=10)
    require(result.returncode != 0, f'dpkg owns or diverts {path}; use apt')
    require(result.returncode == 1 and not result.stdout and
            result.stderr == f'dpkg-query: no path found matching pattern {pattern}\n', 'cannot determine dpkg ownership')


def runtime_matches(bindir, installed):
    env = os.environ
    # The CLI and daemons resolve empty/relative overrides differently.
    for key in ('DDG_RUN_DIR', 'DDG_STATE_DIR', 'XDG_RUNTIME_DIR', 'XDG_STATE_HOME'):
        require(key not in env or Path(env[key]).is_absolute(), f'{key} must be an absolute path when set')
    if 'DDG_RUN_DIR' in env:
        run = Path(env['DDG_RUN_DIR'])
    elif 'XDG_RUNTIME_DIR' in env:
        run = Path(env['XDG_RUNTIME_DIR']) / 'ddg'
    elif 'DDG_STATE_DIR' in env:
        run = Path(env['DDG_STATE_DIR'])
    else:
        state_home = Path(env['XDG_STATE_HOME']) if 'XDG_STATE_HOME' in env else Path.home() / '.local/state'
        run = state_home / 'ddg'
    for name, binary in (('host.sock', BINARIES[0]), ('host-admin.sock', BINARIES[0]),
                         ('terminal.sock', BINARIES[1]), ('terminal-admin.sock', BINARIES[1]), ('holder.sock', BINARIES[1])):
        path = run / name
        try:
            meta = path.lstat()
        except FileNotFoundError:
            continue
        require(installed and stat.S_ISSOCK(meta.st_mode) and meta.st_uid == UID, f'runtime prefix mismatch or unsafe socket: {path}')
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(2)
            # An unidentifiable runtime (including stale sockets) must not select another installation.
            try:
                conn.connect(str(path))
                pid, owner, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                exe = os.readlink(f'/proc/{pid}/exe').removesuffix(' (deleted)')
            except OSError as error:
                raise ValueError(f'cannot verify runtime ownership at {path}: {error}') from error
            require(owner == UID and Path(exe) == bindir / binary, f'active runtime prefix mismatch: {path}')


def cli_version(exe):
    output = subprocess.check_output([exe, '--version'], text=True, timeout=10).strip()
    require(output.startswith('ddg '), 'unrecognized installed DDG CLI')
    semver(output[4:])
    return output[4:]


def fetch_archive(base, asset, digest, stage):
    archive = stage / asset
    fetch(base + '/' + quote(asset, safe=''), archive, ARCHIVE_LIMIT)
    signal.alarm(180)
    try:
        require(sha(archive) == digest, 'archive SHA-256 mismatch')
        extract(archive, stage)
    finally:
        signal.alarm(0)


def mkdirs(path, created):
    nearest = directory(path, writable=True)
    for part in path.relative_to(nearest).parts:
        nearest /= part
        nearest.mkdir(mode=0o755)
        created.append(nearest)


def commit_initial(stage, bindir, notice):
    created = []
    targets = [notice, *(bindir / name for name in BINARIES)]
    try:
        mkdirs(bindir, created)
        mkdirs(notice.parent, created)
        # Hard links refuse to replace anything; publish the CLI last.
        for dest in targets:
            os.link(stage / dest.name, dest)
    except BaseException as error:
        for dest in reversed(targets):
            try:
                if os.path.samestat(dest.lstat(), (stage / dest.name).stat()):
                    dest.unlink()
            except FileNotFoundError:
                pass
            except OSError as cleanup_error:
                print(f'install.sh: could not clean {dest}: {cleanup_error}', file=sys.stderr)
        for path in reversed(created):
            try:
                path.rmdir()
            except OSError:
                pass
        raise ValueError(f'initial commit failed ({error}); only newly linked files were eligible for cleanup. Inspect this prefix before retrying.') from error


def main():
    parser = argparse.ArgumentParser(description='Install or upgrade DDG for the current GNU/Linux user.', allow_abbrev=False)
    parser.add_argument('--prefix', type=Path)
    parser.add_argument('--version', metavar='TAG')
    parser.add_argument('--channel', choices=('stable', 'prerelease'))
    parser.add_argument('--restart-sessions', action='store_true')
    args = parser.parse_args()
    require(UID != 0, 'do not run this installer as root; use a user-owned prefix')
    require(sys.platform == 'linux', 'GNU/Linux is required')
    libc = re.fullmatch(r'glibc (\d+)\.(\d+)(?:\.\d+)?', os.confstr('CS_GNU_LIBC_VERSION') or '')
    require(libc and tuple(map(int, libc.groups())) >= (2, 36), 'glibc 2.36 or newer is required')
    arch = os.uname().machine
    require(arch in ('aarch64', 'x86_64'), 'unsupported Linux architecture')
    default = Path.home() / '.local'
    prefix = args.prefix if args.prefix is not None else default
    require(prefix.is_absolute() and prefix.anchor == '/' and '..' not in prefix.parts and
            not any(ord(c) < 32 or ord(c) == 127 for c in str(prefix)), 'prefix must be an absolute, non-traversing directory')
    require(len(prefix.parts) > 1 and prefix.parts[1] not in
            ('usr', 'bin', 'sbin', 'etc', 'opt', 'var', 'lib', 'lib32', 'lib64', 'libx32', 'dev', 'proc', 'sys', 'run', 'boot'), 'system prefixes are not allowed')
    bindir = prefix / 'bin'
    notice = prefix / 'share/doc/ddg-agents' / NOTICE
    directory(prefix, writable=True)
    stage_base = directory(bindir, writable=True)
    directory(notice.parent, writable=True)
    for path in (*(bindir / name for name in BINARIES), notice):
        unmanaged(path)
    exe = bindir / 'ddg'
    if prefix == default:
        unmanaged(Path('/usr/bin/ddg'))
        unmanaged(Path('/bin/ddg'))
        on_path = shutil.which('ddg')
        require(not on_path or Path(on_path).resolve() == exe, 'another ddg is on PATH; use its package manager or an isolated --prefix')
    present = [regular(bindir / name, executable=True) for name in BINARIES]
    installed = all(present)
    require(installed or not any(present), 'half-installed DDG; recover the complete existing installation before retrying')
    require(not regular(notice) or installed, 'orphaned DDG notice; inspect the partial installation before retrying')
    runtime_matches(bindir, installed)
    require(PINS, 'installer signing keyset is not provisioned; refusing installation')
    old = cli_version(exe) if installed else None
    if installed:
        help_text = subprocess.check_output([exe, 'update', 'apply', '--help'], text=True, timeout=10)
        require('--expected-manifest-sha256' in help_text,
                'installed CLI cannot bind the manifest digest; use a separately verified recovery installation (no tag-only fallback)')

    with tempfile.TemporaryDirectory(prefix='ddg-meta-', dir='/tmp') as temp:
        work = Path(temp)
        tag, channel = resolve(args, work)
        version = tag.removeprefix('v')
        base = f'{WEB}/{REPO}/releases/download/{quote(tag, safe="")}'
        sums = verify_sums(base, work)
        asset = f'ddg-agents-{version}-linux-{arch}.tar.gz'
        require(asset in sums and 'manifest.json' in sums, 'signed SHA256SUMS is missing the platform archive or manifest')
        if installed:
            if old != version:
                runtime_matches(bindir, True)
                command = [exe, 'update', 'apply', '--channel', channel, '--version', tag,
                           '--expected-manifest-sha256', sums['manifest.json']]
                if args.restart_sessions:
                    command.append('--restart-sessions')
                env = dict(os.environ, DDG_UPDATE_REPO=REPO)
                for key in ('GITHUB_TOKEN', 'GH_TOKEN'):
                    env.pop(key, None)
                require(subprocess.run([*command, '--yes'], env=env).returncode == 0,
                        'verified update not committed; notice unchanged')
                require(cli_version(exe) == version, 'unexpected committed CLI version; notice unchanged')
            # Do not request the archive or create prefix staging until the updater accepts the exact manifest.
            try:
                with tempfile.TemporaryDirectory(prefix='.ddg-stage-', dir=directory(notice.parent, writable=True)) as temp:
                    stage = Path(temp)
                    fetch_archive(base, asset, sums[asset], stage)
                    require(all(regular(bindir / name, executable=True) and sha(bindir / name) == sha(stage / name)
                                for name in BINARIES) and cli_version(exe) == version, 'installed payload differs from the selected release')
                    if not regular(notice) or sha(notice) != sha(stage / NOTICE):
                        mkdirs(notice.parent, [])
                        os.replace(stage / NOTICE, notice)
            except (OSError, ValueError, tarfile.TarError, http.client.HTTPException) as error:
                raise ValueError(f'notice not refreshed: {error}; inspect the installed version, then retry the verified installer for that version') from error
        else:
            with tempfile.TemporaryDirectory(prefix='.ddg-stage-', dir=stage_base) as temp:
                stage = Path(temp)
                fetch_archive(base, asset, sums[asset], stage)
                runtime_matches(bindir, False)
                commit_initial(stage, bindir, notice)
    print(f'DDG {version} installed in {bindir}. To add to PATH in this shell: export PATH={shlex.quote(str(bindir))}:"$PATH"')


os.umask(0o077)
for sig in (signal.SIGALRM, signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    signal.signal(sig, interrupted)
try:
    main()
except (ValueError, OSError, tarfile.TarError, http.client.HTTPException, subprocess.SubprocessError) as error:
    sys.exit(f'install.sh: {error}')
PY
