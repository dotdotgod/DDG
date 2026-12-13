"""Static contracts for the repository's block-style GitHub workflows."""

from collections import Counter
from pathlib import Path
import re
import unittest


HERE = Path(__file__).resolve().parent
WORKFLOWS = HERE.parents[1] / '.github/workflows'
PINS = {
    'actions/checkout': ('3d3c42e5aac5ba805825da76410c181273ba90b1', 'v7.0.1'),
    'actions/upload-artifact': ('cf430e030ddbb5b0abf93d22962f4752f3646cd9', 'v7.0.2'),
    'actions/download-artifact': ('9000827ccba6bdab643e8b6fd33ac0654aef8333', 'v8.0.2'),
    'docker/setup-buildx-action': ('f87e5991a6d7451dcb8d9637bfbc97413f497069', 'v4.4.1'),
    'azure/login': ('a641126d1b8aa4d1fa005f4f92df94a3a4c4c906', 'v3.1.0'),
    'actions/cache/restore': ('55cc8345863c7cc4c66a329aec7e433d2d1c52a9', 'v6.1.0'),
    'actions/cache/save': ('55cc8345863c7cc4c66a329aec7e433d2d1c52a9', 'v6.1.0'),
    'docker/build-push-action': ('c3c9e263c25d99ce0380d002d59b67737d91b0dc', 'v7.4.0'),
}
OLD_SHA = re.compile(
    r'11bd71901bbe5b1630ceea73d27597364c9af683|ea165f8d65b6e75b540449e92b4886f43607fa02|'
    r'd3f86a106a0bac45b974a628896c90dbdf5c8093|e468171a9de216ec08956ac3ada2f0791b6bd435|'
    r'a457da9ea143d694b1b9c7c869ebb04ebe844ef5|0057852bfaa89a56745cba8c7296529d2fc39830|'
    r'10e90e3645eae34f1e60eeb005ba3a3d33f178e8|a102174a2b586eec2ea151a69e6fd14404a8ce7c', re.I
)
BOOTSTRAP = './scripts/release/enter-msvc-x64.ps1'
WINDOWS_JOBS = {
    ('ci', 'windows-installer'), ('ci', 'desktop'), ('preview-release', 'windows'),
    ('release', 'windows-build'), ('release', 'windows-sign'),
}
PREPARED = '${{ needs.prepare.outputs.commit }}'
ALLOWLIST = '''INCLUDE EXTERNAL_INCLUDE LIB LIBPATH WindowsSdkDir WindowsSdkBinPath
WindowsSdkVerBinPath WindowsSDKVersion WindowsSDKLibVersion WindowsLibPath UniversalCRTSdkDir
UCRTVersion VCINSTALLDIR VCToolsInstallDir VCToolsRedistDir VCToolsVersion VSCMD_ARG_HOST_ARCH
VSCMD_ARG_TGT_ARCH VSCMD_VER VSINSTALLDIR VisualStudioVersion Platform ExtensionSdkDir DevEnvDir
FrameworkDir FrameworkDir64 FrameworkVersion FrameworkVersion64 NETFXSDKDir COMMANDPROMPTTYPE'''.split()


def fields(block, prefix):
    pairs = [(key, value) for _, key, value in
             re.findall(rf'''^{prefix}(["']?)([\w-]+)\1[ \t]*:[ \t]*(.*)$''', block, re.M)]
    if len(pairs) != len(dict(pairs)):
        raise AssertionError(f'duplicate fields: {pairs}')
    return dict(pairs)


def jobs(source):
    # shortcut: repository block layout only; use a YAML parser if flow-style jobs are adopted.
    block = re.search(r'^jobs:\s*\n((?:[ \t]+[^\n]*\n?|\n|#[^\n]*\n?)*)', source, re.M)
    if not block:
        raise AssertionError('missing top-level block-style jobs')
    parts = re.split(r'^  ([\w-]+):[ \t]*$', block[1], flags=re.M)
    for job, body in zip(parts[1::2], parts[2::2]):
        steps = re.search(r'^    steps:[ \t]*\n((?: {6}[^\n]*\n?|\n)*)', body, re.M)
        yield job, body, re.split(r'^      - ', steps[1], flags=re.M)[1:] if steps else []


def check_uses_layout(test, source, seen_uses):
    # Ignore script bodies before checking for unsupported flow mappings.
    source = re.sub(r'(?m)^ {6}(?:- |  )run:[ \t]*[|>][0-9+-]*[ \t]*(?:#[^\n]*)?\n'
                    r'(?: {9,}[^\n]*(?:\n|\Z)|[ \t]*\n)*', '', source)
    source = re.sub(r'(?m)^ {6}(?:- |  )run:[^\n]*$|^[ \t]*#[^\n]*$', '', source)
    flow = re.search(r'''(?m)^[ \t]*["']?steps["']?[ \t]*:\s*\[|^ {6}- +\{|[{,]\s*["']?uses["']?\s*:''', source)
    test.assertIsNone(flow, 'unsupported flow-style action or step declaration')
    test.assertEqual(seen_uses, re.findall(r'''(?m)^\s*(?:-\s+)?["']?uses["']?\s*:[ \t]*(.*)$''', source))


class WorkflowPins(unittest.TestCase):
    def test_unsupported_flow_uses(self):
        for flow in ('    steps: [{uses: owner/repo@tag}]',
                     '      - {name: example, "uses": "owner/repo@tag"}',
                     "      - {name: example, # next key follows\n          'uses': 'owner/repo@tag'}"):
            with self.subTest(flow=flow), self.assertRaises(AssertionError):
                check_uses_layout(self, flow, [])
        check_uses_layout(self, '          - {platform: linux}\n'
                          '      - run: echo "{uses: text}"\n'
                          '      - run: |-\n          echo "{uses: text}"\n', [])

    def test_workflow_contracts(self):
        found_pins = set()
        bootstraps = Counter()
        checkouts = Counter()
        uploads = Counter()
        downloads = Counter()
        paths = sorted(p for p in WORKFLOWS.iterdir() if p.suffix in ('.yaml', '.yml'))
        self.assertGreaterEqual({p.stem for p in paths}, {'ci', 'preview-release', 'release'})
        for path in paths:
            source = path.read_text(encoding='utf-8')
            with self.subTest(workflow=path.name):
                self.assertNotRegex(source, OLD_SHA)
                self.assertNotIn('ilammy', source.lower())
                self.assertNotRegex(source, r'''(?im)^\s*["']?archive["']?:\s*["']?false\b''')
            seen_uses = []
            for job, body, steps in jobs(source):
                where = path.stem, job
                with self.subTest(workflow=path.name, job=job):
                    checked_out = initialized = False
                    for step in steps:
                        props = fields('        ' + step, '        ')
                        run = props.get('run', '')
                        if re.match(r'^(?:\./)?scripts/release/setup-windows\.ps1\b', run):
                            self.assertTrue(initialized, 'setup-windows must follow MSVC initialization')
                        if 'enter-msvc-x64.ps1' in run:
                            bootstraps[where] += 1
                            self.assertEqual(run, BOOTSTRAP)
                            self.assertEqual(props.get('shell'), 'pwsh')
                            self.assertTrue(checked_out, 'MSVC bootstrap must follow the source checkout')
                            initialized = True
                            if where == ('ci', 'desktop'):
                                self.assertEqual(props.get('if'), "runner.os == 'Windows'")
                            else:
                                self.assertNotIn('if', props)
                                self.assertRegex(body, r'(?m)^    runs-on: windows-[\w-]+$')
                        uses = props.get('uses')
                        if uses is None:
                            continue
                        seen_uses.append(uses)
                        action, _, pin = uses.partition('@')
                        self.assertIn(action, PINS)
                        sha, version = PINS[action]
                        self.assertEqual(pin, f'{sha} # {version}')
                        found_pins.add(action)
                        inputs = fields(step, '          ') if 'with' in props else {}
                        if action == 'actions/checkout':
                            self.assertEqual(inputs.get('persist-credentials'), 'false')
                            self.assertNotIn('repository', inputs)
                            ref = inputs.get('ref')
                            checkout_path = inputs.get('path')
                            checkouts[(*where, checkout_path)] += 1
                            if checkout_path == 'legacy-preview':
                                self.assertEqual(where, ('ci', 'windows-installer'))
                                self.assertEqual(ref, '799d2192ef77435a5543149dc055fe15d6ec5711')
                            else:
                                self.assertIsNone(checkout_path)
                                checked_out = True
                                expected_ref = None if path.stem == 'ci' else PREPARED
                                if job == 'prepare':
                                    expected_ref = '${{ github.sha }}' if path.stem == 'preview-release' else None
                                self.assertEqual(ref, expected_ref)
                        elif action == 'actions/upload-artifact':
                            upload_path = inputs.get('path')
                            if upload_path == '|':
                                upload_path = tuple(re.findall(r'^ {12}(\S.*)$', step, re.M))
                            uploads[(*where, inputs.get('name'), props.get('id'), upload_path)] += 1
                            self.assertEqual(inputs.get('if-no-files-found'), 'error')
                            self.assertIn(inputs.get('compression-level'), ('0', "'0'", '"0"'))
                            if props.get('id'):
                                self.assertIn(f'      artifact: ${{{{ steps.{props["id"]}.outputs.artifact-id }}}}\n', body)
                        elif action == 'actions/download-artifact':
                            self.assertEqual(props.get('with'), '', 'download inputs must be a block mapping')
                            self.assertIn(inputs.get('digest-mismatch'), (None, 'error', "'error'", '"error"'))
                            downloads[(*where, inputs.get('pattern'), inputs.get('artifact-ids'),
                                       inputs.get('path'), inputs.get('merge-multiple'))] += 1
                            for key in ('name', 'repository', 'run-id', 'github-token'):
                                self.assertNotIn(key, inputs)
            with self.subTest(workflow=path.name):
                check_uses_layout(self, source, seen_uses)
        self.assertEqual(found_pins, PINS.keys())
        self.assertEqual(bootstraps, Counter(WINDOWS_JOBS))
        self.assertEqual(checkouts, Counter([
            *(('ci', job, None) for job in ('windows-installer', 'desktop', 'macos-x86_64-cross', 'linux')),
            ('ci', 'windows-installer', 'legacy-preview'),
            *(('preview-release', job, None) for job in ('prepare', 'macos', 'linux', 'windows')),
            *(('release', job, None) for job in ('prepare', 'macos', 'linux', 'windows-build', 'windows-sign',
                                                'collect', 'verify', 'publish')),
        ]))
        temp = '${{ runner.temp }}'
        self.assertEqual(uploads, Counter([
            ('preview-release', 'macos', 'preview-${{ matrix.platform }}', None, ('dist/*.app.zip', 'dist/*.dmg')),
            ('preview-release', 'linux', 'preview-${{ matrix.platform }}', None, 'dist/'),
            ('preview-release', 'windows', 'preview-windows-x86_64', None, 'dist/ddg-agents-*.zip'),
            ('release', 'macos', 'release-${{ matrix.platform }}', None, 'dist/*.app.zip'),
            ('release', 'linux', 'release-${{ matrix.platform }}', None, 'dist/'),
            ('release', 'windows-build', 'windows-unsigned-${{ github.run_attempt }}', 'handoff', f'{temp}/unsigned/'),
            ('release', 'windows-sign', 'signed-windows-${{ github.run_attempt }}', 'signed', f'{temp}/signed/'),
            ('release', 'collect', 'candidate-${{ github.run_attempt }}', 'candidate', f'{temp}/candidate/'),
        ]))
        self.assertEqual(downloads, Counter([
            ('preview-release', 'publish', 'preview-*', None, f'{temp}/release-assets', 'true'),
            ('release', 'collect', 'release-*', None, f'{temp}/inputs', None),
            *(('release', job, None, f'${{{{ needs.{producer}.outputs.artifact }}}}', f'{temp}/{dest}', 'true')
              for job, producer, dest in (
                  ('windows-sign', 'windows-build', 'unsigned'), ('collect', 'windows-sign', 'inputs/windows'),
                  ('verify', 'collect', 'candidate'), ('publish', 'collect', 'candidate'))),
        ]))

    def test_bootstrap_environment_contract(self):
        source = (HERE / 'enter-msvc-x64.ps1').read_text(encoding='utf-8')
        allowlist = re.search(r'^\$allowlist = @\(\n([\s\S]+?)\n\)$', source, re.M)
        self.assertIsNotNone(allowlist)
        self.assertCountEqual([s.lower() for s in re.findall(r"'([^']+)'", allowlist[1])],
                              [s.lower() for s in ALLOWLIST])
        self.assertNotRegex(source, r'(?im)GetEnvironmentVariables\s*\(|(?:dir|ls|gci|Get-ChildItem)\s+env:|[&|]\s*set\b')
        self.assertIn("$names = $allowlist + 'PATH'", source)
        self.assertIn('foreach ($name in @(\'__NAMES__\')) {\n'
                      '    $value = [string][Environment]::GetEnvironmentVariable($name)', source)
        self.assertIn("$child.Replace('__NAMES__', ($names -join", source)
        self.assertIn('/c call "{0}" >nul && echo({1}&& "{2}"', source)
        self.assertIn('$process.ExitCode -ne 0', source)
        self.assertIn('[Array]::IndexOf($lines, $marker)', source)
        self.assertIn("[Console]::WriteLine(':' + [Convert]::ToBase64String($encoding.GetBytes($value)))", source)
        self.assertIn("$value = $encoding.GetString([Convert]::FromBase64String($record.Substring(1)))\n"
                      r"    if ($value -match '[\r\n]')", source)
        self.assertIn(r"if ($prePath -match '[\r\n]')", source)
        self.assertIn('$exports = @(foreach ($name in $allowlist)', source)
        self.assertIn('[Text.UTF8Encoding]::new($false)', source)
        self.assertIn('AppendAllLines($env:GITHUB_ENV, [string[]]$exports, $utf8)', source)
        self.assertRegex(source, r'(?s)runner prepends each GITHUB_PATH line[^\n]*\n'
                                 r'\[Array\]::Reverse\(\$pathDirs\).*?'
                                 r'AppendAllLines\(\$env:GITHUB_PATH, \[string\[\]\]\$pathDirs, \$utf8\)')
        self.assertEqual((HERE / 'setup-windows.ps1').read_text(encoding='utf-8').splitlines()[0],
                         '# Run after scripts/release/enter-msvc-x64.ps1.')

    def test_bootstrap_path_boundary_contract(self):
        source = (HERE / 'enter-msvc-x64.ps1').read_text(encoding='utf-8')
        boundary, _, selection = source.partition('$pathDirs = @(')
        self.assertIn('for ($start = $postDirs.Count - $preDirs.Count; $start -ge 0; $start--)', boundary)
        self.assertIn('$comparer.Equals($preDirs[$i], $postDirs[$start + $i])', boundary)
        self.assertIn('if ($i -eq $preDirs.Count) {\n        $prefixEnd = $start', boundary)
        self.assertIn('if ($prefixEnd -lt 0) {\n    $prefixEnd = $postDirs.Count', boundary)
        self.assertNotRegex(selection, r'\$prefixEnd\s*(?:=|--)')
        self.assertIn('($i -lt $prefixEnd -and $underToolRoot)', selection)
