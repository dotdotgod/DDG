import hashlib
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
import warnings
import zipfile

HERE = Path(__file__).parent
V = runpy.run_path(str(HERE / 'verify-installer-release.py'))
F = runpy.run_path(str(HERE / 'test_generate_manifest.py'))['ReleasePlatforms']


class FinalRelease(unittest.TestCase):
    setUp = F.setUp
    archives = F.archives
    installers = F.installers
    generate = F.generate

    @classmethod
    def setUpClass(cls):
        work = tempfile.TemporaryDirectory(prefix='ddg-gpg-', dir='/tmp')
        cls.addClassCleanup(work.cleanup)
        home = Path(work.name)
        cls.gpg = ('gpg', '--no-options', '--homedir', home, '--batch')
        cls.addClassCleanup(subprocess.run, ['gpgconf', '--homedir', home, '--kill', 'all'], check=False)
        cls.run_tool(*cls.gpg, '--passphrase', '', '--quick-generate-key', 'T6 fixture <t6@example.invalid>', 'ed25519', 'cert', '1d')
        cls.primary, = cls.fingerprints()
        cls.run_tool(*cls.gpg, '--passphrase', '', '--quick-add-key', cls.primary, 'ed25519', 'sign', '1d')
        _, cls.signer = cls.fingerprints()
        cls.gpg_public = cls.run_tool(*cls.gpg, '--armor', '--export', cls.primary).decode()

    @staticmethod
    def run_tool(*args):
        return subprocess.check_output(args, stdin=subprocess.DEVNULL, stderr=subprocess.PIPE)

    @classmethod
    def fingerprints(cls):
        return [line.split(':')[9] for line in cls.run_tool(*cls.gpg, '--with-colons', '--list-keys').decode().splitlines()
                if line.startswith('fpr:')]

    def fixture(self, version='1.2.3'):
        self.tag = 'v' + version
        self.archives(version)
        self.installers(version, stable='-' not in version)
        self.ed = self.root / 'ed.pem'
        self.run_tool('openssl', 'genpkey', '-algorithm', 'ED25519', '-out', self.ed)
        pem = self.run_tool('openssl', 'pkey', '-in', self.ed, '-pubout').decode()
        self.policy = dict(ed_id='fixture', ed_pem=pem, gpg_primary=self.primary, gpg_signer=self.signer,
                           gpg_public=self.gpg_public, publisher='CN=T6 fixture', issuer='A' * 64,
                           commit='b' * 40, run_id='42', run_attempt='1')
        _, self.names, self.sidecars = V['layout'](self.tag, True)
        self.script = self.root / 'install.sh'
        self.script.write_text("#!/bin/sh\nexec python3 - <<'PY'\n" + f"PINS = {{'fixture': {pem!r}}}\nPY\n")
        (self.dist / self.sidecars[0]).write_bytes(self.script.read_bytes())
        self.regenerate()
        self.sign_gpg()
        self.receipt_path = self.root / 'windows-verification.json'
        zip_path = self.dist / self.names['windows-x86_64']
        with zipfile.ZipFile(zip_path) as archive:
            hashes = {name: hashlib.sha256(archive.read(name)).hexdigest() for name in V['WINDOWS']}
        self.receipt = dict(schema='ddg-windows-release-v1', tag=self.tag, publisher=self.policy['publisher'],
                            issuer_sha256=self.policy['issuer'], timestamp_policy='verified-rfc3161-sha256',
                            commit=self.policy['commit'], run_id='42', run_attempt='1', sha256=hashes,
                            zip_sha256=V['digest'](zip_path),
                            msi_sha256=V['digest'](self.dist / self.sidecars[1]) if len(self.sidecars) > 1 else None)
        self.write_receipt()
        self.seal = V['seal'](self.verified())

    def regenerate(self):
        self.generate('--require-installers', '--sums-ed25519-key-file', self.ed,
                      '--sums-ed25519-key-id', 'fixture', version=self.tag[1:])

    def sign_gpg(self):
        self.run_tool(*self.gpg, '--yes', '--armor', '--local-user', self.signer + '!', '--detach-sign',
                      '--output', self.dist / 'SHA256SUMS.asc', self.dist / 'SHA256SUMS')

    def write_receipt(self, **changes):
        # This helper models the protected signer, which emits both the receipt and its independent pin.
        self.receipt_path.write_text(json.dumps(self.receipt | changes))
        self.policy['windows_receipt_sha256'] = V['digest'](self.receipt_path)

    def verified(self):
        return V['verify_release'](self.dist, self.receipt_path, self.tag, self.script, self.policy)

    def publish(self, gh):
        real = V['create_draft'].__globals__['command']
        with patch.dict(V['create_draft'].__globals__, command=lambda *args: gh(*args) if args[0] == 'gh' else real(*args)):
            V['create_draft'](self.dist, self.receipt_path, self.tag, self.script, self.policy, self.seal, 'owner/repo')

    def blocked(self, error=None):
        gh = Mock(side_effect=AssertionError('must not reach GitHub'))
        with self.assertRaises((ValueError, subprocess.CalledProcessError)) as failed:
            self.publish(gh)
        gh.assert_not_called()
        if error:
            self.assertIn(error, str(failed.exception))

    def test_stable_exact_allowlist_and_left_private(self):
        self.fixture()
        self.check_draft(False)
        commit = f"commit {self.policy['commit']}".encode()
        gh = Mock(side_effect=[commit, self.tag.encode()])
        with self.assertRaisesRegex(ValueError, 'already exists'):
            self.publish(gh)
        self.assertEqual(gh.call_count, 2)
        gh = Mock(side_effect=[commit, b'', subprocess.CalledProcessError(1, 'gh')])
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish(gh)
        self.assertEqual(gh.call_count, 3)  # No resume/clobber/public transition after failed upload.

    def test_prerelease_exact_allowlist(self):
        self.fixture('1.2.3-beta.1')
        self.check_draft(True)
        (self.dist / 'ddg-agents_1.2.3_amd64.deb').touch()
        self.blocked('extra')

    def check_draft(self, pre):
        annotation = 'd' * 40
        gh = Mock(side_effect=[f'tag {annotation}'.encode(), f"commit {self.policy['commit']}".encode(), b'', b'draft created'])
        self.publish(gh)
        self.assertEqual(gh.call_count, 4)
        self.assertEqual(gh.call_args_list[0].args[2], f'repos/owner/repo/git/ref/tags/{self.tag}')
        self.assertEqual(gh.call_args_list[1].args[2], f'repos/owner/repo/git/tags/{annotation}')
        args = gh.call_args.args
        self.assertEqual(args[:4], ('gh', 'release', 'create', self.tag))
        self.assertIn('--draft', args)
        self.assertIn('--verify-tag', args)
        self.assertEqual('--prerelease' in args, pre)
        allowed = {*self.names.values(), *self.sidecars, 'manifest.json', 'SHA256SUMS', 'SHA256SUMS.sig', 'SHA256SUMS.asc'}
        assets = args[args.index('--') + 1:]
        self.assertEqual(len(assets), len(allowed))
        self.assertEqual(set(assets), {str(self.dist / name) for name in allowed})

    def test_archive_only_not_publishable(self):
        self.tag = 'v1.2.3'
        self.archives()
        self.generate()
        _, _, sidecars, digests = V['verify_bytes'](self.dist, self.tag, installers=False)
        self.assertEqual(sidecars, [])
        self.assertEqual(len(digests), 7)
        self.script = self.receipt_path = self.root / 'absent'
        self.policy, self.seal = {}, ''
        self.blocked('missing')

    def test_archive_only_cli_requires_no_trust_and_cannot_publish(self):
        self.archives()
        self.generate()
        cli = [sys.executable, HERE / 'verify-installer-release.py', self.dist, 'v1.2.3']

        def run(*args):
            return subprocess.run([*cli, *args], env={}, text=True, capture_output=True)

        result = run('--archive-only')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'Archive-only verification passed (no production signature verification or publish authorization).\n')
        for flags, message in [(('--archive-only', '--create-draft'), 'not allowed with'),
                               (('--archive-only', '--receipt', 'untrusted.json'), 'does not take --receipt'),
                               ((), 'full verification requires --receipt')]:
            result = run(*flags)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn(message, result.stderr)
            self.assertEqual(result.stdout, '')
        (self.dist / 'SHA256SUMS').write_bytes(b'not valid')
        result = run('--archive-only')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('incorrect final SHA256SUMS', result.stderr)
        self.assertEqual(result.stdout, '')

    def test_wrong_and_missing_independent_pins(self):
        self.fixture()
        for key, value in [('ed_id', ''), ('ed_id', 'other'), ('ed_pem', ''), ('ed_pem', 'not a key'),
                           ('gpg_public', ''), ('gpg_signer', self.primary), ('gpg_primary', self.signer),
                           ('gpg_public', 'not a key'), ('publisher', ''), ('issuer', '')]:
            with self.subTest(key=key, value=value), patch.dict(self.policy, {key: value}):
                self.blocked()
        other = self.root / 'other.pem'
        self.run_tool('openssl', 'genpkey', '-algorithm', 'ED25519', '-out', other)
        with patch.dict(self.policy, ed_pem=self.run_tool('openssl', 'pkey', '-in', other, '-pubout').decode()):
            self.blocked('differs from independent pin')

    def test_distributed_script_must_have_k1_pins(self):
        self.fixture()
        self.script.write_text("#!/bin/sh\nexec python3 - <<'PY'\nPINS = {}\nPY\n")
        (self.dist / self.sidecars[0]).write_bytes(self.script.read_bytes())
        self.regenerate()
        self.sign_gpg()
        self.blocked('no embedded K1 pins')

    def test_envelopes_and_sums(self):
        self.fixture()
        path = self.dist / 'SHA256SUMS.sig'
        original = path.read_bytes()
        for change in ({'algorithm': 'rsa'}, {'key_id': 'another'}, {'value': 'AQ=='}, {'value': 'A' * 86 + '=='}):
            with self.subTest(change=change):
                path.write_text(json.dumps(json.loads(original) | change))
                self.blocked()
        path.write_bytes(b'{"algorithm":"ed25519",' + original[1:])
        self.blocked('duplicate JSON')
        path.write_bytes(original)
        gpg = self.dist / 'SHA256SUMS.asc'
        original_gpg = gpg.read_bytes()
        gpg.unlink()
        self.blocked('missing')
        gpg.write_bytes(original_gpg + original_gpg)
        self.blocked()
        gpg.write_bytes(original_gpg)
        sums = self.dist / 'SHA256SUMS'
        sums.write_bytes(sums.read_bytes() + sums.read_bytes().splitlines(keepends=True)[0])
        self.blocked('incorrect final SHA256SUMS')

    def test_receipt_requires_protected_signer_byte_pin(self):
        self.fixture()
        with patch.dict(self.policy):
            del self.policy['windows_receipt_sha256']
            with self.assertRaisesRegex(ValueError, 'missing or invalid protected Windows receipt SHA-256'):
                self.verified()
            self.blocked('missing or invalid protected Windows receipt SHA-256')
        with patch.dict(self.policy, windows_receipt_sha256='not-a-sha256'):
            self.blocked('missing or invalid protected Windows receipt SHA-256')
        # Identical parsed fields and otherwise-valid assets/SUMS cannot authorize alternate receipt bytes.
        raw = self.receipt_path.read_bytes()
        self.receipt_path.write_bytes(raw + b'\n')
        self.assertEqual(json.loads(self.receipt_path.read_bytes()), json.loads(raw))
        with self.assertRaisesRegex(ValueError, 'differs from the protected signing job output'):
            self.verified()
        self.blocked('differs from the protected signing job output')
        self.receipt_path.write_bytes(b'not JSON')
        self.blocked('differs from the protected signing job output')  # The pin check precedes JSON parsing.

    def test_receipt_policy_and_byte_binding(self):
        self.fixture()
        for change in ({'publisher': 'CN=Other'}, {'issuer_sha256': '0' * 64}, {'timestamp_policy': None},
                       {'run_attempt': '2'}, {'zip_sha256': '0' * 64}, {'msi_sha256': None},
                       {'sha256': self.receipt['sha256'] | {'ddg.exe': '0' * 64}}):
            with self.subTest(change=change):
                self.write_receipt(**change)
                self.blocked('receipt does not match trusted policy and final bytes')
        self.write_receipt()
        (self.dist / self.sidecars[1]).write_bytes(b'different MSI')
        self.regenerate()
        self.sign_gpg()
        self.blocked('receipt does not match trusted policy and final bytes')

    def test_wrong_manifest_path_or_digest_and_duplicates(self):
        self.fixture()
        manifest = self.dist / 'manifest.json'
        original = manifest.read_bytes()
        sums = self.dist / 'SHA256SUMS'
        original_sums = sums.read_bytes()
        for field, value, message in [('path', '../outside', 'manifest archive/member mismatch'),
                                      ('sha256', '0' * 64, 'manifest archive/member mismatch'),
                                      ('platform', 'linux-x86_64', 'unknown or duplicate platform'),
                                      ('tag', 'v9.9.9', 'invalid v1 manifest metadata'),
                                      ('channel', 'prerelease', 'invalid v1 manifest metadata'),
                                      ('schema_version', True, 'invalid v1 manifest metadata')]:
            with self.subTest(field=field):
                modified = json.loads(original)
                if field in modified:
                    modified[field] = value
                elif field == 'platform':
                    modified['artifacts'][-1]['platform'] = value
                else:
                    modified['artifacts'][0]['binaries']['ddg'][field] = value
                manifest.write_text(json.dumps(modified))
                sums.write_bytes(original_sums.replace(hashlib.sha256(original).hexdigest().encode(), V['digest'](manifest).encode()))
                self.blocked(message)
        manifest.write_bytes(original)
        zip_path = self.dist / self.names['windows-x86_64']
        zip_hash = V['digest'](zip_path).encode()
        with zipfile.ZipFile(zip_path, 'a') as archive, warnings.catch_warnings():
            warnings.simplefilter('ignore', UserWarning)
            archive.writestr('ddg.exe', b'duplicate')
        sums.write_bytes(original_sums.replace(zip_hash, V['digest'](zip_path).encode()))
        self.blocked('duplicate or AppleDouble member')

    def test_seal_and_stale_tag(self):
        self.fixture()
        self.seal = '0' * 64
        self.blocked('approved verifier output')
        self.seal = V['seal'](self.verified())
        gh = Mock(return_value=b'commit ' + b'c' * 40)
        with self.assertRaisesRegex(ValueError, 'remote tag'):
            self.publish(gh)
        gh.assert_called_once()


if __name__ == '__main__':
    unittest.main()
