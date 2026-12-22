"""Run with python3 scripts/debug/test_dev.py; no Cargo, desktop, or host needed."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest


DEV = Path(__file__).resolve().parents[2] / "dev"
CARGO = '''
import json, os, shutil, signal, sys, time
from pathlib import Path
signal.signal(signal.SIGINT, lambda *_: sys.exit(130))
assert sys.argv[1:7] == ['build', '--locked', '-p', 'ddg-agents-native', '--bin', 'ddg-native']
assert Path.cwd() == Path(os.environ['TEST_REPO'])
with open('events', 'a') as f:
    print(json.dumps(['build']), file=f)
while Path('pause-build').exists():
    time.sleep(0.02)
if Path('fail-build').exists():
    sys.exit(42)
target = Path(os.environ['CARGO_TARGET_DIR']) / 'different-profile'
target.mkdir(parents=True, exist_ok=True)
(target / 'generated.rs').write_text('not a watched source')
app = target / 'ddg-native'
shutil.copy2('fake-app', app)
print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': 'ddg-native', 'kind': ['bin']},
                  'executable': str(app.resolve())}))
'''
APP = '''
import json, os, time
from pathlib import Path
pid = os.getpid()
assert os.getsid(0) == pid  # Terminal Ctrl+C must not be delivered to Native.
control = Path(os.environ['DDG_DEV_CONTROL_DIR'])
request = control / f'{pid}.quit'
assert control.is_absolute() and control.stat().st_mode & 0o777 == 0o700

def event(*args):
    with open('events', 'a') as f:
        print(json.dumps(args), file=f)

event('app', pid, str(control), os.environ.get('DDG_DEV_UI_FILE'))
while not (Path(f'manual-{pid}').exists() or request.exists()):
    time.sleep(0.02)
if request.exists():
    assert request.read_bytes() == b''
    assert sorted(p.name for p in control.glob('*.quit')) == [request.name]
    event('quit', pid)
    if Path('refuse-quit').exists():
        while not Path(f'manual-{pid}').exists():
            time.sleep(0.02)
event('exit', pid)
'''


class DevTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name).resolve()
        self.root = self.base / "repo"
        self.root.mkdir()
        self.link = self.base / "dev"
        self.link.symlink_to("repo/dev")
        shutil.copy2(DEV, self.root / "dev")
        (self.root / "bin").mkdir()
        for name, source in (("bin/cargo", CARGO), ("fake-app", APP)):
            script = self.root / name
            script.write_text(f"#!{sys.executable}\n{source}")
            script.chmod(0o755)
        self.change("native/src/main.rs")
        self.change("events", "")
        self.launcher = None
        self.addCleanup(self.stop)

    def change(self, path, data="edited"):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(data)

    def start(self, *mode, short_timeout=False):
        env = dict(os.environ, PATH=f"{self.root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                   TEST_REPO=str(self.root), CARGO_TARGET_DIR="native/assets/build-cache",
                   DDG_DEV_UI_FILE="stale", DDG_DEV_CONTROL_DIR="stale")
        command = [str(self.link)]
        if short_timeout:
            command = [sys.executable, "-c", "import runpy, sys; "
                       "main = runpy.run_path(sys.argv.pop(1))['main']; "
                       "main.__globals__['QUIT_TIMEOUT'] = 0.4; sys.exit(main())", str(self.link)]
        self.launcher = subprocess.Popen(command + list(mode), cwd=self.base, env=env)

    def events(self, kind):
        return [event for line in (self.root / "events").read_text().splitlines()
                if (event := json.loads(line))[0] == kind]

    def wait_event(self, kind, count=1):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            events = self.events(kind)
            if len(events) >= count:
                return events[count - 1]
            time.sleep(0.02)
        self.fail(f"expected {count} {kind} events; got {(self.root / 'events').read_text()}")

    def stop(self):
        if self.launcher is not None:
            for _, pid, _, _ in self.events("app"):
                self.change(f"manual-{pid}")
            if self.launcher.poll() is None:
                self.launcher.send_signal(signal.SIGINT)
                self.launcher.wait(timeout=20)

    def test_default_keeps_app_on_failed_build_and_rebuilds_late_edits(self):
        self.start()
        _, first, control, ui = self.wait_event("app")
        self.assertEqual(ui, str(self.root / "native/dev-ui.json"))
        self.change("native/dev-ui.json", "{}")
        self.change("native/target/generated.rs")
        time.sleep(0.8)
        self.assertEqual(len(self.events("build")), 1)
        self.change("fail-build")
        self.change("native/src/main.rs", "broken")
        self.wait_event("build", 2)
        time.sleep(0.4)
        self.assertEqual(self.events("quit"), [])
        self.assertEqual(len(self.events("app")), 1)
        (self.root / "fail-build").unlink()
        self.change("pause-build")
        self.change("native/src/main.rs", "fixed")
        self.change("assets/icons/new.svg")
        self.wait_event("build", 3)
        self.assertEqual(self.events("quit"), [])
        self.change("crates/vendor/sample/src/lib.rs")
        self.change("native/cef/shim.mm")
        (self.root / "pause-build").unlink()
        _, second, _, _ = self.wait_event("app", 2)
        _, third, _, _ = self.wait_event("app", 3)
        self.assertEqual(self.events("quit"), [["quit", first], ["quit", second]])
        self.assertEqual(len(self.events("build")), 4)
        self.launcher.send_signal(signal.SIGINT)
        self.assertEqual(self.launcher.wait(timeout=5), 130)
        self.assertEqual(self.events("quit")[-1], ["quit", third])
        self.assertFalse(Path(control).exists())

    def test_watch_unsets_ui_and_refused_quit_does_not_restart(self):
        self.start("watch", short_timeout=True)
        _, pid, control, ui = self.wait_event("app")
        self.assertIsNone(ui)
        self.change("refuse-quit")
        self.change("Cargo.lock")
        self.assertEqual(self.launcher.wait(timeout=5), 1)
        self.assertEqual(len(self.events("build")), 2)
        self.assertEqual(len(self.events("app")), 1)
        self.assertEqual(self.events("quit"), [["quit", pid]])
        self.assertEqual(self.events("exit"), [])
        self.assertFalse(Path(control).exists())
        self.change(f"manual-{pid}")
        self.wait_event("exit")

    def test_manual_quit_cancels_rebuild_without_relaunch(self):
        self.start("watch")
        _, pid, control, _ = self.wait_event("app")
        self.change("pause-build")
        self.change("native/src/main.rs", "build in progress")
        self.wait_event("build", 2)
        self.change(f"manual-{pid}")
        self.assertEqual(self.launcher.wait(timeout=5), 0)
        self.assertEqual(len(self.events("app")), 1)
        self.assertEqual(self.events("quit"), [])
        self.assertFalse(Path(control).exists())

    def test_ui_only_builds_once_and_manual_quit_stops_launcher(self):
        self.start("ui")
        _, pid, control, ui = self.wait_event("app")
        self.assertEqual(ui, str(self.root / "native/dev-ui.json"))
        self.change("native/src/main.rs", "new Rust")
        self.change("native/dev-ui.json", "{}")
        time.sleep(0.8)
        self.change(f"manual-{pid}")
        self.assertEqual(self.launcher.wait(timeout=5), 0)
        self.assertEqual(len(self.events("build")), 1)
        self.assertEqual(len(self.events("app")), 1)
        self.assertEqual(self.events("quit"), [])
        self.assertFalse(Path(control).exists())


if __name__ == "__main__":
    unittest.main()
