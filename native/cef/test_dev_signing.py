"""Isolated ./dev signing tests; never invoke security or codesign."""
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch


DEV = runpy.run_path(str(Path(__file__).resolve().parents[2] / "dev"))
IDENTITY = "A" * 40
REAL_RUN = subprocess.run


def clone_fixture(argv, *, real=False, **kwargs):
    if argv[0] == "/bin/cp":
        if real and sys.platform == "darwin":
            REAL_RUN(argv, **kwargs)
        else:
            shutil.copytree(*argv[-2:], symlinks=True)


class DevSigningTests(unittest.TestCase):
    def test_no_signing_without_exact_valid_opt_in(self):
        with patch("sys.platform", "darwin"), patch.object(subprocess, "check_output") as identities:
            self.assertIsNone(DEV["signing_identity"](None))
            with self.assertRaises(ValueError):
                DEV["signing_identity"]("-")
            identities.assert_not_called()
            identities.return_value = f'  1) {"B" * 40} "Other"\n'
            with self.assertRaises(ValueError):
                DEV["signing_identity"](IDENTITY)
            identities.return_value = f'  1) {IDENTITY} "Developer"\n'
            self.assertEqual(DEV["signing_identity"](IDENTITY.lower()), IDENTITY)

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name).resolve()
        self.original = self.base / "ddg-native"
        self.original.write_bytes(b"unsigned")
        self.original.chmod(0o751)
        self.host = self.base / "ddg-host"
        self.host.touch()
        self.terminal = self.base / "ddg-terminal-server"
        self.terminal.touch()
        self.stage = self.base / "ddg-cef"
        self.stage.mkdir()
        (self.stage / "libddg_cef.dylib").write_bytes(b"staged dylib")
        (self.stage / "vendor-link").symlink_to("libddg_cef.dylib")
        self.browser = self.base / "ddg-plugin-browser"
        self.browser.mkdir()
        (self.browser / "service-sdk.mjs").touch()

    def assert_originals(self):
        self.assertEqual(b"unsigned", self.original.read_bytes())
        self.assertEqual(0o751, self.original.stat().st_mode & 0o777)
        self.assertTrue(self.host.is_file())
        self.assertTrue(self.terminal.is_file())
        self.assertEqual(b"staged dylib", (self.stage / "libddg_cef.dylib").read_bytes())
        self.assertTrue((self.stage / "vendor-link").is_symlink())
        self.assertTrue((self.browser / "service-sdk.mjs").is_file())

    def test_keeps_native_basename_and_clones_stages_but_only_signs_native(self):
        with patch.object(subprocess, "run", side_effect=lambda *a, **kw: clone_fixture(*a, real=True, **kw)) as commands:
            first = DEV["signed_copy"](self.original, IDENTITY)
            second = DEV["signed_copy"](self.original, IDENTITY)
        self.assertNotEqual(first.parent, second.parent)
        identifier = "com.dotdotgod.ddg.native.debug"
        calls = [call.args[0] for call in commands.call_args_list]
        self.assertEqual(len(calls), 8)
        for index, copy in enumerate((first, second)):
            self.assertEqual(copy.name, "ddg-native")
            self.assertEqual(copy.parent.parent, self.original.parent)
            self.assertEqual(0o700, copy.parent.stat().st_mode & 0o777)
            cef = copy.parent / self.stage.name
            browser = copy.parent / self.browser.name
            self.assertFalse(cef.is_symlink())
            self.assertFalse(browser.is_symlink())
            self.assertEqual((cef / "vendor-link").readlink(), Path("libddg_cef.dylib"))
            self.assertTrue((browser / "service-sdk.mjs").is_file())
            self.assertEqual(calls[4 * index], ["/bin/cp", "-cRP", self.stage, cef])
            self.assertEqual(calls[4 * index + 1], ["/bin/cp", "-cRP", self.browser, browser])
            self.assertFalse(copy.is_symlink())
            self.assertEqual(0o700, copy.stat().st_mode & 0o777)
            self.assertEqual(b"unsigned", copy.read_bytes())
            self.assertEqual(calls[4 * index + 2], ["/usr/bin/codesign", "--force", "--timestamp=none",
                                                  "--sign", IDENTITY, "--identifier", identifier, copy])
            self.assertEqual(calls[4 * index + 3], ["/usr/bin/codesign", "--verify", "--strict",
                                                  "--test-requirement",
                                                  f'=identifier "{identifier}" and certificate leaf = H"{IDENTITY}"', copy])
        self.assert_originals()

    def test_rejects_symlinked_executable_or_output_directory(self):
        alias = self.base / "alias"
        with patch.object(subprocess, "run") as codesign:
            alias.symlink_to(self.original)
            with self.assertRaises(OSError):
                DEV["signed_copy"](alias, IDENTITY)
            alias.unlink()
            alias.symlink_to(self.base, target_is_directory=True)
            with self.assertRaises(ValueError):
                DEV["signed_copy"](alias / self.original.name, IDENTITY)
            codesign.assert_not_called()
        self.assertFalse(list(self.base.glob(".ddg-native-dev-*")))
        self.assert_originals()

    def test_rejects_symlinked_stage_root_and_removes_candidate(self):
        real_stage = self.stage.with_name("real-cef")
        self.stage.rename(real_stage)
        self.stage.symlink_to(real_stage, target_is_directory=True)
        with patch.object(subprocess, "run") as commands:
            with self.assertRaises(ValueError):
                DEV["signed_copy"](self.original, IDENTITY)
            commands.assert_not_called()
        self.assertFalse(list(self.base.glob(".ddg-native-dev-*")))
        self.assertTrue((real_stage / "libddg_cef.dylib").is_file())

    def test_launch_only_after_verification_and_remove_candidate_on_exit_or_failure(self):
        run = DEV["run"]
        for fail_at, overrides in ((None, {}), (None, {"DDG_AGENTS_HOST_BIN": "/explicit/host",
                                                     "DDG_TERMINAL_SERVER_BIN": ""}),
                                   ("-cRP", {}), ("--force", {}), ("--verify", {}), ("host-verify", {})):
            with self.subTest(fail_at=fail_at, overrides=overrides):
                calls = []
                signed = self.base / f".ddg-host-dev-{IDENTITY}" / "ddg-host"
                signed.unlink(missing_ok=True)

                def command(argv, **kwargs):
                    clone_fixture(argv, **kwargs)
                    calls.append(argv[1])
                    if argv[1] == "--force" and argv[-1].name == "ddg-host":
                        self.assertEqual(argv[-2], "com.dotdotgod.ddg.host.debug")
                    if argv[1] == fail_at or (fail_at == "host-verify" and calls.count("--verify") == 2):
                        raise subprocess.CalledProcessError(1, argv[0])

                def launch(argv, **kwargs):
                    self.assertEqual(calls, ["-cRP", "-cRP"] + ["--force", "--verify"] * (1 if overrides else 2))
                    target, = argv
                    self.assertNotEqual(target, self.original)
                    self.assertEqual(target.name, self.original.name)
                    self.assertTrue(target.is_file())
                    env = kwargs["env"]
                    self.assertNotIn("DDG_DEV_SIGN_IDENTITY", env)
                    signed = self.base / f".ddg-host-dev-{IDENTITY}" / "ddg-host"
                    self.assertEqual(signed.is_file(), not overrides)
                    for key, original in (("DDG_AGENTS_HOST_BIN", signed),
                                          ("DDG_TERMINAL_SERVER_BIN", self.terminal)):
                        self.assertEqual(env[key], overrides.get(key, str(original)))
                    return Mock(poll=Mock(return_value=0), returncode=0)

                with patch.dict(os.environ, dict(overrides, DDG_DEV_SIGN_IDENTITY=IDENTITY), clear=True), patch.dict(
                    run.__globals__, build=Mock(return_value=self.original),
                    signing_identity=Mock(return_value=IDENTITY),
                ), patch.object(subprocess, "run", side_effect=command), patch.object(
                    subprocess, "Popen", side_effect=launch
                ) as popen:
                    self.assertEqual(1 if fail_at else 0, run("ui", self.base))
                    self.assertEqual(popen.call_count, 0 if fail_at else 1)
                self.assertEqual(signed.is_file(), not (fail_at or overrides))
                self.assertFalse(list(self.base.glob(".ddg-native-dev-*")))
                self.assert_originals()

    def test_refused_quit_leaves_the_running_signed_copy(self):
        run = DEV["run"]
        namespace = run.__globals__
        app = Mock(poll=Mock(return_value=None))
        with patch.dict(namespace, stopping=0, build=Mock(return_value=self.original),
                        signing_identity=Mock(return_value=IDENTITY), stop_app=Mock(return_value=None)), \
             patch.object(subprocess, "run", side_effect=clone_fixture), \
             patch.object(subprocess, "Popen", return_value=app) as popen, \
             patch.object(namespace["time"], "sleep", side_effect=lambda _: namespace.update(stopping=130)):
            self.assertEqual(130, run("ui", self.base))
            copy, = popen.call_args.args[0]
            self.assertTrue(copy.is_file())
            self.assertNotEqual(copy, self.original)
            namespace["stop_app"].assert_called_once_with(app, self.base)
        self.assert_originals()


if __name__ == "__main__":
    unittest.main()
