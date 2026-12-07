import importlib.util
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import unittest
from unittest import mock


SPEC = importlib.util.spec_from_file_location(
    "two_uid_namespace", Path(__file__).with_name("two_uid_namespace.py")
)
fixture = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(fixture)


class FixtureCleanupTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.scratch = Path(self.temp.name) / "two-uid-test"
        self.scratch.mkdir()
        (self.scratch / "storage").mkdir()
        (self.scratch / "run").mkdir()
        self.env = {"CONTAINERS_STORAGE_CONF": str(self.scratch / "storage.toml")}
        self.commands = []

        def run(command, **kwargs):
            self.commands.append(command)
            if command[:4] == ["podman", "unshare", "sh", "-c"]:
                shutil.rmtree(self.scratch)
            return subprocess.CompletedProcess(command, 0, stdout=b"", stderr=b"")

        self.run = mock.patch.object(fixture.subprocess, "run", side_effect=run)
        self.mock_run = self.run.start()
        self.addCleanup(self.run.stop)
        self.addCleanup(self.temp.cleanup)

    def test_normal_exit_uses_explicit_storage_and_removes_all_scratch(self):
        fixture.run_fixture(self.scratch, self.env, lambda: None)

        self.assertFalse(self.scratch.exists())
        self.assertEqual(len(self.commands), 1)
        command = self.commands[0]
        self.assertEqual(command[:4], ["podman", "unshare", "sh", "-c"])
        self.assertEqual(command[5:], ["sh", str(self.scratch)])
        script = command[4]
        self.assertIn('--root "$1/storage"', script)
        self.assertIn('--runroot "$1/run"', script)
        self.assertIn('system reset --force', script)
        self.assertIn('umount -R "$1/storage"', script)
        self.assertIn('chmod -R u+rwX "$1"', script)
        self.assertIn('rm -rf "$1"', script)
        self.assertTrue(all(call.kwargs["env"] is self.env for call in self.mock_run.call_args_list))

    def test_exercise_failure_is_preserved_after_cleanup(self):
        failure = RuntimeError("exercise failed")

        def exercise():
            raise failure

        with self.assertRaises(RuntimeError) as caught:
            fixture.run_fixture(self.scratch, self.env, exercise)
        self.assertIs(caught.exception, failure)
        self.assertFalse(self.scratch.exists())
        self.assertEqual(len(self.commands), 1)

    def test_cleanup_failure_does_not_mask_exercise_failure(self):
        failure = RuntimeError("exercise failed")
        with mock.patch.object(fixture, "cleanup", side_effect=fixture.CleanupError("rm failed")):
            with self.assertRaises(RuntimeError) as caught:
                fixture.run_fixture(
                    self.scratch, self.env, mock.Mock(side_effect=failure)
                )
        self.assertIs(caught.exception, failure)

    def test_sigterm_and_sigint_are_preserved_after_cleanup(self):
        for signum in [signal.SIGTERM, signal.SIGINT]:
            with self.subTest(signum=signum):
                if not self.scratch.exists():
                    self.scratch.mkdir()
                with self.assertRaises(fixture.ReceivedSignal) as caught:
                    fixture.run_fixture(
                        self.scratch,
                        self.env,
                        mock.Mock(side_effect=fixture.ReceivedSignal(signum)),
                    )
                self.assertEqual(caught.exception.signum, signum)
                self.assertFalse(self.scratch.exists())

    def test_cleanup_before_storage_or_home_exists_removes_scratch(self):
        shutil.rmtree(self.scratch / "storage")
        shutil.rmtree(self.scratch / "run")
        fixture.cleanup(self.scratch, self.env)
        self.assertFalse(self.scratch.exists())
        self.mock_run.assert_not_called()

    def test_signal_during_cleanup_is_delivered_after_scratch_is_gone(self):
        with mock.patch.object(
            fixture,
            "cleanup_confined",
            side_effect=lambda _scratch, _env: shutil.rmtree(self.scratch),
        ) as confined:
            with mock.patch.object(
                fixture.signal,
                "pthread_sigmask",
                side_effect=[set(), fixture.ReceivedSignal(signal.SIGINT)],
            ) as mask:
                with self.assertRaises(fixture.ReceivedSignal) as caught:
                    fixture.run_fixture(self.scratch, self.env, lambda: None)
        self.assertEqual(caught.exception.signum, signal.SIGINT)
        confined.assert_called_once()
        self.assertEqual(mask.call_count, 2)
        self.assertFalse(self.scratch.exists())

    def test_main_cleans_early_signal_and_reraises_the_received_signal(self):
        task = Path(self.temp.name) / "task"
        (task / "src").mkdir(parents=True)
        handlers = {}

        def install(signum, handler):
            previous = handlers.get(signum, signal.SIG_DFL)
            handlers[signum] = handler
            return previous

        def interrupt(*_args):
            handlers[signal.SIGTERM](signal.SIGTERM, None)

        with mock.patch.dict(os.environ, {"HGL_AI_TASK_DIR": str(task)}):
            with mock.patch.object(fixture.signal, "signal", side_effect=install):
                with mock.patch.object(fixture.signal, "raise_signal") as raised:
                    with mock.patch.object(fixture, "run_fixture", side_effect=interrupt):
                        with mock.patch.object(fixture.shutil, "which", return_value="/tool"):
                            with mock.patch.object(
                                fixture.subprocess,
                                "check_output",
                                return_value="/toolchain\n",
                            ):
                                fixture.main()
        raised.assert_called_once_with(signal.SIGTERM)
        self.assertEqual(list((task / "tmp").glob("two-uid-*")), [])

    def test_failed_confined_removal_is_an_error(self):
        self.mock_run.side_effect = lambda command, **kwargs: subprocess.CompletedProcess(
            command, 1, stdout=b"", stderr=b"Device or resource busy"
        )
        with self.assertRaisesRegex(fixture.CleanupError, "Device or resource busy"):
            fixture.run_fixture(self.scratch, self.env, lambda: None)
        self.assertTrue(self.scratch.exists())

    def test_cleanup_failure_fails_a_successful_run(self):
        with mock.patch.object(fixture, "cleanup", side_effect=fixture.CleanupError("rm failed")):
            with self.assertRaisesRegex(fixture.CleanupError, "rm failed"):
                fixture.run_fixture(self.scratch, self.env, lambda: None)


if __name__ == "__main__":
    unittest.main()
