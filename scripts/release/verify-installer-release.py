#!/usr/bin/env python3
"""Verify final release bytes, then (only in the protected publisher) create a draft."""
import argparse
import ast
import base64
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import zipfile

PRODUCER = runpy.run_path(str(Path(__file__).with_name('generate-manifest.py')))
PLATFORMS = PRODUCER['PLATFORMS']
NOTICE = 'THIRD_PARTY_NOTICES.txt'
WINDOWS = tuple(f'{name}.exe' for name in PRODUCER['DESKTOP']) + (NOTICE,)
ED25519_SPKI = bytes.fromhex('302a300506032b6570032100')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f'duplicate JSON key: {key}')
        result[key] = value
    return result


def read_json(data):
    return json.loads(data, object_pairs_hook=unique)


def regular(path):
    require(path.is_file() and not path.is_symlink(), f'expected regular file: {path.name}')
    return path


def digest(path):
    with regular(path).open('rb') as stream:
        return PRODUCER['sha256'](stream)


def layout(tag, installers):
    version = PRODUCER['TAG'].fullmatch(tag)
    require(tag.startswith('v') and version and not version[3] and
            all(int(n) < 2**64 for n in version[1].split('.')), 'invalid release tag')
    version = tag[1:]
    channel = 'prerelease' if '-' in version else 'stable'
    archives = {platform: f'ddg-agents-{version}-{platform}.{spec[0]}' for platform, spec in PLATFORMS.items()}
    sidecars = []
    if installers:
        sidecars.append(f'ddg-agents-{version}-install.sh')
        if channel == 'stable':
            sidecars += [f'ddg-agents-{version}-windows-x86_64.msi',
                         f'ddg-agents_{version}_amd64.deb', f'ddg-agents_{version}_arm64.deb']
    return channel, archives, sidecars


def verify_bytes(dist, tag, *, installers):
    channel, archives, sidecars = layout(tag, installers)
    checksummed = [*archives.values(), 'manifest.json', *sidecars]
    names = [*checksummed, 'SHA256SUMS']
    if installers:
        names += ['SHA256SUMS.sig', 'SHA256SUMS.asc']
    if (dist / 'manifest.json.sig').exists():
        names.append('manifest.json.sig')  # Existing Rust policy verifies this in the release verifier job.
    require(set(names) == {p.name for p in dist.iterdir()}, 'missing or extra final release assets')
    digests = {name: digest(dist / name) for name in names}
    expected_sums = ''.join(f'{digests[name]}  {name}\n' for name in checksummed).encode('ascii')
    require((dist / 'SHA256SUMS').read_bytes() == expected_sums, 'incorrect final SHA256SUMS bytes')

    manifest = read_json((dist / 'manifest.json').read_bytes())
    fixed = {'schema_version': 1, 'tag': tag, 'version': tag[1:], 'channel': channel,
             'protocol_version': 1, 'holder_protocol_version': 1, 'min_compatible_schema': 1}
    require(isinstance(manifest, dict) and manifest.keys() == fixed.keys() |
            {'published_at', 'holder_restart_required', 'release_notes_summary', 'artifacts'}, 'not the v1 manifest schema')
    require(all(type(manifest[k]) is type(value) and manifest[k] == value for k, value in fixed.items()) and
            type(manifest['holder_restart_required']) is bool and isinstance(manifest['release_notes_summary'], str) and
            isinstance(manifest['published_at'], str) and
            re.fullmatch(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ', manifest['published_at']), 'invalid v1 manifest metadata')
    datetime.fromisoformat(manifest['published_at'])
    entries = manifest['artifacts']
    require(isinstance(entries, list) and len(entries) == len(archives), 'incorrect manifest platform set')
    seen = set()
    for entry in entries:
        require(isinstance(entry, dict), 'invalid manifest artifact')
        platform = entry.get('platform')
        require(isinstance(platform, str) and platform in archives and platform not in seen, 'unknown or duplicate platform')
        seen.add(platform)
        _, prefix, extension, binaries = PLATFORMS[platform]
        actual = PRODUCER['inspect_archive'](dist / archives[platform], platform, prefix, extension, binaries)
        require(type(entry.get('size')) is int and entry == actual, f'manifest archive/member mismatch: {platform}')
    return channel, archives, sidecars, digests


def command(*args):
    return subprocess.check_output(args, stdin=subprocess.DEVNULL, stderr=subprocess.PIPE)


def ed25519_der(path):
    der = command('openssl', 'pkey', '-pubin', '-in', path, '-pubout', '-outform', 'DER')
    require(len(der) == 44 and der.startswith(ED25519_SPKI), 'expected an Ed25519 SPKI pin')
    return der


def embedded_pins(script):
    payload = script.split("<<'PY'\n", 1)[1].removesuffix('\nPY\n')
    values = [ast.literal_eval(node.value) for node in ast.parse(payload).body
              if isinstance(node, ast.Assign) and any(isinstance(t, ast.Name) and t.id == 'PINS' for t in node.targets)]
    require(len(values) == 1 and isinstance(values[0], dict) and values[0], 'installer has no embedded K1 pins')
    return values[0]


def verify_embedded_pin(script, key_id, pem, work):
    pins = embedded_pins(script)
    require(key_id and pem and key_id in pins, 'missing independent or embedded installer key ID')
    pin, embedded = work / 'pin.pem', work / 'embedded.pem'
    pin.write_text(pem)
    embedded.write_text(pins[key_id])
    require(ed25519_der(pin) == ed25519_der(embedded), 'installer embedded key differs from independent pin')
    return pin


def verify_signatures(dist, script, policy, work):
    key_id, pem = policy['ed_id'], policy['ed_pem']
    pin = verify_embedded_pin(script, key_id, pem, work)
    envelope = read_json((dist / 'SHA256SUMS.sig').read_bytes())
    require(isinstance(envelope, dict) and envelope.keys() == {'algorithm', 'key_id', 'value'} and
            envelope['algorithm'] == 'ed25519' and envelope['key_id'] == key_id and
            isinstance(envelope['value'], str), 'invalid installer Ed25519 envelope')
    raw = base64.b64decode(envelope['value'], validate=True)
    require(len(raw) == 64 and base64.b64encode(raw).decode() == envelope['value'], 'invalid Ed25519 signature encoding')
    signature = work / 'signature'
    signature.write_bytes(raw)
    command('openssl', 'pkeyutl', '-verify', '-rawin', '-pubin', '-inkey', pin,
            '-in', dist / 'SHA256SUMS', '-sigfile', signature)

    primary, signer = policy['gpg_primary'], policy['gpg_signer']
    public_key = policy['gpg_public'].strip()
    require(all(re.fullmatch(r'[0-9A-F]{40}|[0-9A-F]{64}', fp) for fp in (primary, signer)) and
            public_key.startswith('-----BEGIN PGP PUBLIC KEY BLOCK-----\n') and
            public_key.endswith('\n-----END PGP PUBLIC KEY BLOCK-----'), 'missing independent GPG public key or fingerprints')
    keyring = work / 'pgp'
    keyring.mkdir(mode=0o700)
    public = work / 'pgp-public.asc'
    public.write_text(public_key + '\n')
    gpg = ('gpg', '--no-options', '--homedir', keyring, '--batch', '--no-autostart', '--no-auto-key-retrieve')
    command(*gpg, '--import', public)
    status = command(*gpg, '--status-fd=1', '--verify', dist / 'SHA256SUMS.asc', dist / 'SHA256SUMS')
    valid = [line.split() for line in status.decode('utf-8').splitlines() if line.startswith('[GNUPG:] VALIDSIG ')]
    require(len(valid) == 1 and len(valid[0]) == 12 and valid[0][2] == signer and valid[0][11] == primary,
            'wrong GPG signing or primary fingerprint')
    require(sum(line.startswith(b'[GNUPG:] NEWSIG') for line in status.splitlines()) == 1 and not any(
        line.split()[1] in {b'EXPKEYSIG', b'EXPSIG', b'REVKEYSIG', b'BADSIG', b'ERRSIG'}
        for line in status.splitlines() if line.startswith(b'[GNUPG:] ')), 'unacceptable GPG signature status')


def verify_windows(dist, receipt_path, policy, tag, archives, sidecars, digests):
    archive = archives['windows-x86_64']
    msi = next((name for name in sidecars if name.endswith('.msi')), None)
    require(policy['publisher'].strip() and re.fullmatch('[0-9A-F]{64}', policy['issuer']),
            'missing independently pinned Windows signing identity')
    pin = policy.get('windows_receipt_sha256', '')
    require(re.fullmatch(r'[0-9a-fA-F]{64}', pin), 'missing or invalid protected Windows receipt SHA-256')
    raw_receipt = regular(receipt_path).read_bytes()
    require(hashlib.sha256(raw_receipt).hexdigest() == pin.lower(), 'Windows receipt SHA-256 differs from the protected signing job output')
    receipt = read_json(raw_receipt)
    with zipfile.ZipFile(dist / archive) as zipped:
        require(sorted(zipped.namelist()) == sorted(WINDOWS), 'unexpected or duplicate Windows ZIP member')
        hashes = {}
        for name in WINDOWS:
            with zipped.open(name) as stream:
                hashes[name] = PRODUCER['sha256'](stream)
    expected = {'schema': 'ddg-windows-release-v1', 'tag': tag, 'commit': policy['commit'],
                'run_id': policy['run_id'], 'run_attempt': policy['run_attempt'],
                'publisher': policy['publisher'], 'issuer_sha256': policy['issuer'],
                'timestamp_policy': 'verified-rfc3161-sha256', 'sha256': hashes,
                'zip_sha256': digests[archive], 'msi_sha256': digests[msi] if msi else None}
    require(receipt == expected, 'Windows Authenticode/cabinet receipt does not match trusted policy and final bytes')


def verify_release(dist, receipt, tag, script_path, policy):
    _, archives, sidecars, digests = verify_bytes(dist, tag, installers=True)
    script = script_path.read_bytes()
    require((dist / sidecars[0]).read_bytes() == script, 'installer differs from reviewed checkout')
    verify_windows(dist, receipt, policy, tag, archives, sidecars, digests)
    with tempfile.TemporaryDirectory(prefix='ddg-release-verify-') as directory:
        verify_signatures(dist, script.decode('utf-8'), policy, Path(directory))
    return digests


def seal(digests):
    return hashlib.sha256(json.dumps(digests, sort_keys=True).encode()).hexdigest()


def create_draft(dist, receipt, tag, script, policy, verified_seal, repo):
    # The write-capable job repeats verification and requires the read-only verifier's seal (including Rust policy).
    digests = verify_release(dist, receipt, tag, script, policy)
    require(seal(digests) == verified_seal, 'final bytes differ from the approved verifier output')
    require(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo), 'invalid GitHub repository')
    commit = policy['commit']
    require(re.fullmatch('[0-9a-f]{40}', commit), 'invalid checkout commit')
    # Read refs/tags explicitly, never a same-named branch or a commit-ish shorthand.
    object_query = '.object.type + " " + .object.sha'
    ref = f'repos/{repo}/git/ref/tags/{tag}'
    visited = set()
    while True:
        remote = command('gh', 'api', ref, '--jq', object_query).decode().strip()
        if remote == f'commit {commit}':
            break
        annotated = re.fullmatch(r'tag ([0-9a-f]{40})', remote)
        require(annotated and annotated[1] not in visited, 'remote tag does not resolve to the reviewed commit')
        visited.add(annotated[1])
        ref = f'repos/{repo}/git/tags/{annotated[1]}'
    releases = command('gh', 'api', '--paginate', f'repos/{repo}/releases?per_page=100', '--jq', '.[].tag_name')
    require(tag.encode() not in releases.splitlines(), 'a release already exists for this tag')
    # K3 is separate: a partial upload can only leave a private draft. No clobber, resume, or public transition.
    args = ['gh', 'release', 'create', tag, '--repo', repo, '--draft', '--verify-tag', '--target', commit, '--generate-notes']
    if layout(tag, True)[0] == 'prerelease':
        args.append('--prerelease')
    command(*args, '--', *(str(dist / name) for name in digests))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('dist', type=Path)
    parser.add_argument('tag')
    parser.add_argument('--receipt', type=Path, help='Windows verification receipt (required in full mode)')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--create-draft', action='store_true')
    mode.add_argument('--archive-only', action='store_true', help='legacy read-only checks; no signature verification or publish authorization')
    args = parser.parse_args()
    if args.archive_only:
        if args.receipt is not None:
            parser.error('--archive-only does not take --receipt')
        verify_bytes(args.dist, args.tag, installers=False)
        print('Archive-only verification passed (no production signature verification or publish authorization).')
        return
    if args.receipt is None:
        parser.error('full verification requires --receipt')
    names = dict(ed_id='INSTALLER_ED25519_KEY_ID', ed_pem='INSTALLER_ED25519_PUBLIC_KEY',
                 gpg_public='INSTALLER_GPG_PUBLIC_KEY', gpg_primary='INSTALLER_GPG_FINGERPRINT',
                 gpg_signer='INSTALLER_GPG_SIGNING_FINGERPRINT', publisher='WINDOWS_PUBLISHER_SUBJECT',
                 issuer='WINDOWS_ISSUER_SHA256', commit='RELEASE_COMMIT', run_id='GITHUB_RUN_ID', run_attempt='GITHUB_RUN_ATTEMPT')
    policy = {key: os.environ[var] for key, var in names.items()}
    policy['windows_receipt_sha256'] = os.environ.get('WINDOWS_RECEIPT_SHA256', '')
    script = Path(__file__).with_name('install.sh')
    if args.create_draft:
        create_draft(args.dist, args.receipt, args.tag, script, policy,
                     os.environ['VERIFIED_ASSET_SEAL'], os.environ['GITHUB_REPOSITORY'])
    else:
        print(seal(verify_release(args.dist, args.receipt, args.tag, script, policy)))


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, KeyError, IndexError, TypeError, SyntaxError, subprocess.CalledProcessError) as error:
        raise SystemExit(f'release verification/publication failed: {error}') from None
