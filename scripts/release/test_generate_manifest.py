import base64
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile


HEADLESS = ['ddg', 'ddg-agents-host', 'ddg-terminal-server']
DESKTOP = [*HEADLESS, 'ddg-agents-native']
MACOS = 'DDG Agents.app/Contents/'
FORMATS = {'darwin-arm64': 'app.zip', 'darwin-x86_64': 'app.zip',
           'linux-x86_64': 'tar.gz', 'linux-aarch64': 'tar.gz', 'windows-x86_64': 'zip'}
SIGNATURES = ('manifest.json.sig', 'SHA256SUMS.sig', 'SHA256SUMS.asc')


class ReleasePlatforms(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dist = self.root / 'dist'
        self.dist.mkdir()
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(('INSTALLER_ED25519_', 'RELEASE_ED25519_'))}
        self.env.update(TMPDIR=tmp.name, TEMP=tmp.name, TMP=tmp.name)

    def generate(self, *args, version='1.2.3', error=None):
        result = subprocess.run(
            [sys.executable, Path(__file__).with_name('generate-manifest.py'),
             '--artifacts-dir', self.dist, '--tag', f'v{version}', '--require-all', *args],
            capture_output=True, text=True, env=self.env,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)

    def archives(self, version='1.2.3', omit=None):
        names = []
        for platform, format_ in FORMATS.items():
            if platform == omit:
                continue
            name = f'ddg-agents-{version}-{platform}.{format_}'
            names.append(name)
            if format_ == 'tar.gz':
                with tarfile.open(self.dist / name, 'w:gz') as archive:
                    for item in [*HEADLESS, 'THIRD_PARTY_NOTICES.txt']:
                        member = tarfile.TarInfo(item)
                        member.size = 1
                        archive.addfile(member, io.BytesIO(b'x'))
            else:
                mac = platform.startswith('darwin-')
                with zipfile.ZipFile(self.dist / name, 'w') as archive:
                    for item in DESKTOP:
                        archive.writestr(MACOS + 'MacOS/' + item if mac else item + '.exe', b'x')
                    archive.writestr((MACOS + 'Resources/' if mac else '') + 'THIRD_PARTY_NOTICES.txt', b'x')
        return names

    def installers(self, version='1.2.3', stable=True):
        names = [f'ddg-agents-{version}-install.sh']
        if stable:
            names += [f'ddg-agents-{version}-windows-x86_64.msi',
                      f'ddg-agents_{version}_amd64.deb', f'ddg-agents_{version}_arm64.deb']
        for name in names:
            (self.dist / name).write_bytes(name.encode())
        return names

    def assert_sums(self, archives, installers=()):
        expected = (*archives, 'manifest.json', *installers)
        raw = (self.dist / 'SHA256SUMS').read_bytes()
        self.assertEqual(raw, b''.join(
            f'{hashlib.sha256((self.dist / name).read_bytes()).hexdigest()}  {name}\n'.encode('ascii')
            for name in expected
        ))
        manifest = json.loads((self.dist / 'manifest.json').read_bytes())
        self.assertEqual(manifest['schema_version'], 1)
        self.assertEqual([a['name'] for a in manifest['artifacts']], archives)
        return manifest

    def keypair(self, name):
        private, public = self.root / f'{name}.pem', self.root / f'{name}.pub.pem'
        subprocess.run(['openssl', 'genpkey', '-algorithm', 'ED25519', '-out', private],
                       check=True, capture_output=True, env=self.env)
        subprocess.run(['openssl', 'pkey', '-in', private, '-pubout', '-out', public],
                       check=True, capture_output=True, env=self.env)
        return private, public

    def check_signature(self, name, key_id, public, wrong_public):
        envelope = json.loads((self.dist / f'{name}.sig').read_bytes())
        self.assertEqual(set(envelope), {'algorithm', 'key_id', 'value'})
        self.assertEqual((envelope['algorithm'], envelope['key_id']), ('ed25519', key_id))
        sig = self.root / 'signature'
        sig.write_bytes(base64.b64decode(envelope['value'], validate=True))
        self.assertEqual(sig.stat().st_size, 64)
        payload = self.dist / name
        modified = self.root / 'modified'
        modified.write_bytes(payload.read_bytes() + b'\n')
        for key, content, valid in [(public, payload, True), (wrong_public, payload, False),
                                    (public, modified, False)]:
            verified = subprocess.run(
                ['openssl', 'pkeyutl', '-verify', '-rawin', '-pubin', '-inkey', key,
                 '-in', content, '-sigfile', sig], capture_output=True, env=self.env,
            )
            self.assertEqual(verified.returncode == 0, valid, verified.stderr)

    def test_require_all_includes_intel_desktop(self):
        self.archives(omit='darwin-x86_64')
        self.generate(error='ddg-agents-1.2.3-darwin-x86_64.app.zip')
        self.assertFalse((self.dist / 'manifest.json').exists())
        archives = self.archives()
        self.generate()
        manifest = self.assert_sums(archives)
        intel = manifest['artifacts'][1]
        self.assertEqual(intel['name'], 'ddg-agents-1.2.3-darwin-x86_64.app.zip')
        self.assertEqual({k: v['path'] for k, v in intel['binaries'].items()},
                         {name: MACOS + 'MacOS/' + name for name in DESKTOP})
        self.installers()
        self.generate()
        self.assert_sums(archives)

    def test_stable_file_keys_and_unsigned_rerun(self):
        archives, installers = self.archives(), self.installers()
        manifest_key, manifest_public = self.keypair('manifest')
        sums_key, sums_public = self.keypair('sums')
        (self.dist / 'unrelated.tmp').write_bytes(b'not a release asset')
        (self.dist / 'SHA256SUMS.asc').write_bytes(b'stale')
        self.generate('--require-installers', '--ed25519-key-file', manifest_key,
                      '--ed25519-key-id', 'manifest-test', '--sums-ed25519-key-file', sums_key,
                      '--sums-ed25519-key-id', 'installer-test')
        self.assertEqual(self.assert_sums(archives, installers)['channel'], 'stable')
        self.check_signature('manifest.json', 'manifest-test', manifest_public, sums_public)
        self.check_signature('SHA256SUMS', 'installer-test', sums_public, manifest_public)
        self.assertFalse((self.dist / 'SHA256SUMS.asc').exists())
        (self.dist / 'SHA256SUMS.asc').write_bytes(b'stale')
        self.generate('--require-installers')
        self.assert_sums(archives, installers)
        for name in SIGNATURES:
            self.assertFalse((self.dist / name).exists(), name)

    def test_openssl_keys_are_outside_artifacts_during_signing(self):
        self.archives()
        manifest_key, _ = self.keypair('manifest')
        sums_key, _ = self.keypair('sums')
        release_key, _ = self.keypair('release-env')
        self.env['RELEASE_ED25519_PRIVATE_KEY'] = release_key.read_text()
        script = Path(__file__).with_name('generate-manifest.py')
        command = [str(script), '--artifacts-dir', str(self.dist), '--tag', 'v1.2.3',
                   '--ed25519-key-file', str(manifest_key), '--sums-ed25519-key-file', str(sums_key)]
        check_output = subprocess.check_output
        keys = set()

        def check_key_path(argv, **kwargs):
            flag = '-in' if argv[1] == 'pkey' else '-inkey'
            key = Path(argv[argv.index(flag) + 1]).resolve()
            self.assertTrue(key.is_file())
            self.assertFalse(key.is_relative_to(self.dist.resolve()), key)
            keys.add(key)
            return check_output(argv, **kwargs)

        with (patch('sys.argv', command), patch('os.environ', self.env),
              patch('tempfile.tempdir', str(self.root)), patch('subprocess.check_output', check_key_path)):
            runpy.run_path(str(script), run_name='__main__')
        self.assertEqual(len(keys), 3)  # Both signers and the inactive manifest env key used for comparison.
        self.assertFalse(any(key.exists() for key in keys))
        with (patch('sys.argv', command), patch('os.environ', self.env),
              patch('tempfile.tempdir', str(self.dist)),
              self.assertRaisesRegex(SystemExit, 'signing temp directory must be outside the artifact tree')):
            runpy.run_path(str(script), run_name='__main__')

    def test_prerelease_env_key_and_channel_conflict(self):
        version = '1.2.3-rc.1'
        archives, installers = self.archives(version), self.installers(version, stable=False)
        manifest_key, manifest_public = self.keypair('manifest')
        sums_key, sums_public = self.keypair('sums')
        self.env.update(INSTALLER_ED25519_PRIVATE_KEY=sums_key.read_text(),
                        INSTALLER_ED25519_KEY_ID='installer-env',
                        RELEASE_ED25519_PRIVATE_KEY=manifest_key.read_text(),
                        RELEASE_ED25519_KEY_ID='manifest-env')
        self.generate('--require-installers', '--sums-ed25519-key-env', version=version)
        self.assertEqual(self.assert_sums(archives, installers)['channel'], 'prerelease')
        self.check_signature('SHA256SUMS', 'installer-env', sums_public, manifest_public)
        self.assertFalse((self.dist / 'manifest.json.sig').exists())  # Phase 1 ignores manifest env for signing.
        self.installers(version)
        self.generate('--require-installers', version=version, error='unexpected installer')
        self.assertFalse((self.dist / 'SHA256SUMS.sig').exists())
        self.generate(version=version)
        self.assert_sums(archives)
        self.assertFalse((self.dist / 'SHA256SUMS.sig').exists())  # Installer env requires explicit opt-in.

    def test_missing_and_conflicting_installer(self):
        self.archives()
        installers = self.installers()
        missing = self.dist / installers[-1]
        missing.unlink()
        self.generate('--require-installers', error=missing.name)
        missing.mkdir()
        self.generate('--require-installers', error=f'missing regular installer file: {missing.name}')
        missing.rmdir()
        missing.write_bytes(b'restored')
        conflict = self.dist / 'ddg-agents-v1.2.3-install.sh'
        conflict.write_bytes(b'different script')
        self.generate('--require-installers', error='unexpected installer')
        self.assertFalse((self.dist / 'manifest.json').exists())

    def test_missing_and_reused_sums_keys(self):
        self.archives()
        self.installers()
        key, _ = self.keypair('shared')
        self.generate('--require-installers', '--sums-ed25519-key-env', error='INSTALLER_ED25519_PRIVATE_KEY')
        self.env['INSTALLER_ED25519_PRIVATE_KEY'] = key.read_text()
        self.generate('--require-installers', '--sums-ed25519-key-env', error='INSTALLER_ED25519_KEY_ID')
        self.env.update(INSTALLER_ED25519_KEY_ID='installer-env',
                        RELEASE_ED25519_PRIVATE_KEY=key.read_text(), RELEASE_ED25519_KEY_ID='manifest-env')
        self.generate('--require-installers', '--sums-ed25519-key-env', error='independent')
        self.generate('--require-installers', '--sums-ed25519-key-env', '--sums-ed25519-key-file', key,
                      error='not allowed with argument')
        del self.env['RELEASE_ED25519_PRIVATE_KEY']
        self.generate('--require-installers', '--ed25519-key-file', key, '--ed25519-key-id', 'manifest-test',
                      '--sums-ed25519-key-file', key, '--sums-ed25519-key-id', 'different-id', error='independent')
        key.write_bytes(b'not a PEM key')
        self.generate('--require-installers', '--sums-ed25519-key-file', key, error='Ed25519 PEM private key')
        self.assertFalse((self.dist / 'SHA256SUMS').exists())
        for name in SIGNATURES:
            self.assertFalse((self.dist / name).exists(), name)
