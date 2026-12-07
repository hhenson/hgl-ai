"""Regression and unit tests for ci/test-workspace.py (hgl-ai#1335)."""

import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

SCRIPT = Path(__file__).with_name("test-workspace.py")
SPEC = importlib.util.spec_from_file_location("test_workspace", SCRIPT)
runner = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = runner
SPEC.loader.exec_module(runner)


class TestWorkspaceUnitTest(unittest.TestCase):
    def test_cargo_config_env_applies_force_and_relative_rules(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "config.toml").write_text(
                '[env]\n'
                'PLAIN = "from-config"\n'
                'RUST_MIN_STACK = { value = "2097152", force = true }\n'
                'REL = { value = "sub/dir", relative = true }\n'
            )
            env = {"PLAIN": "existing", "RUST_MIN_STACK": "1024"}
            runner.apply_cargo_env(env, runner.cargo_config_env(root), str(root))
            self.assertEqual(env["PLAIN"], "existing")
            self.assertEqual(env["RUST_MIN_STACK"], "2097152")
            self.assertEqual(env["REL"], os.path.normpath(os.path.join(tmp, "sub/dir")))

    def test_ensure_target_tmpdir_recreates_missing_tmp_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            inter = Path(tmp) / "intermediates"
            with mock.patch.dict(os.environ, {"CARGO_BUILD_BUILD_DIR": str(inter)}):
                runner.ensure_target_tmpdir(tmp)
            self.assertTrue((inter / "tmp").is_dir())

    def test_harnesses_run_directly_and_doctests_wait_for_completion(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            crate = root / "crates" / "demo"
            (crate / "src").mkdir(parents=True)
            (crate / "tests").mkdir(parents=True)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "config.toml").write_text(
                '[env]\nRUST_MIN_STACK = { value = "2097152", force = true }\n'
            )
            manifest = str(crate / "Cargo.toml")
            bin_exe = str(root / "target" / "debug" / "demo")
            t1_exe = str(root / "intermediates" / "debug" / "deps" / "t1-1111")
            t2_exe = str(root / "intermediates" / "debug" / "deps" / "t2-2222")
            lib_exe = str(root / "intermediates" / "debug" / "deps" / "demo-3333")
            pkg_id = f"path+file://{crate}#demo@0.1.0"

            artifacts = [
                {
                    "reason": "compiler-artifact",
                    "package_id": pkg_id,
                    "manifest_path": manifest,
                    "target": {
                        "kind": ["bin"],
                        "name": "demo",
                        "src_path": str(crate / "src" / "main.rs"),
                        "doctest": False,
                    },
                    "profile": {"test": False},
                    "features": [],
                    "executable": bin_exe,
                    "fresh": True,
                },
                {
                    "reason": "compiler-artifact",
                    "package_id": pkg_id,
                    "manifest_path": manifest,
                    "target": {
                        "kind": ["lib"],
                        "name": "demo",
                        "src_path": str(crate / "src" / "lib.rs"),
                        "doctest": True,
                    },
                    "profile": {"test": True},
                    "features": [],
                    "executable": lib_exe,
                    "fresh": False,
                },
                {
                    "reason": "compiler-artifact",
                    "package_id": pkg_id,
                    "manifest_path": manifest,
                    "target": {
                        "kind": ["test"],
                        "name": "t1",
                        "src_path": str(crate / "tests" / "t1.rs"),
                        "doctest": False,
                    },
                    "profile": {"test": True},
                    "features": [],
                    "executable": t1_exe,
                    "fresh": False,
                },
                {
                    "reason": "compiler-artifact",
                    "package_id": pkg_id,
                    "manifest_path": manifest,
                    "target": {
                        "kind": ["test"],
                        "name": "t2",
                        "src_path": str(crate / "tests" / "t2.rs"),
                        "doctest": False,
                    },
                    "profile": {"test": True},
                    "features": [],
                    "executable": t2_exe,
                    "fresh": False,
                },
            ]
            payload = "".join(json.dumps(a) + "\n" for a in artifacts).encode()

            class FakePopen:
                def __init__(self, cmd, stdout=None, cwd=None):
                    self.cmd = cmd
                    self.stdout = io.BytesIO(payload)

                def __enter__(self):
                    return self

                def __exit__(self, *exc):
                    return False

                def wait(self):
                    return 0

            calls = []
            active_harnesses = 0
            lock = threading.Lock()
            doctest_saw_active = False

            def fake_run(cmd, cwd=None, env=None, stdout=None, stderr=None):
                nonlocal active_harnesses, doctest_saw_active
                is_cargo = cmd[0] == "cargo"
                with lock:
                    calls.append((list(cmd), cwd, dict(env or {})))
                    if is_cargo:
                        if active_harnesses > 0:
                            doctest_saw_active = True
                    else:
                        active_harnesses += 1
                try:
                    if is_cargo:
                        stdout.write(b"   Doc-tests demo\ntest result: ok. 1 passed; 0 failed\n")
                    else:
                        stdout.write(b"test sample ... ok\ntest result: ok. 1 passed; 0 failed\n")
                    return subprocess.CompletedProcess(cmd, 0)
                finally:
                    if not is_cargo:
                        with lock:
                            active_harnesses -= 1

            captured = io.BytesIO()
            fake_stdout = mock.MagicMock()
            fake_stdout.buffer = captured

            with (
                mock.patch.object(runner.subprocess, "Popen", FakePopen),
                mock.patch.object(runner.subprocess, "run", side_effect=fake_run),
                mock.patch.object(runner.sys, "stdout", fake_stdout),
            ):
                rc = runner.main(argv=[], cwd=str(root))

            self.assertEqual(rc, 0)
            self.assertFalse(doctest_saw_active)
            cargo_calls = [c for c in calls if c[0][0] == "cargo"]
            self.assertEqual(len(cargo_calls), 1)
            self.assertEqual(cargo_calls[0][0], [*runner.CARGO, "--doc"])
            # Doc-tests must run only after every compiled test binary.
            self.assertEqual(calls[-1][0], [*runner.CARGO, "--doc"])

            direct_calls = {c[0][0]: c for c in calls[:-1]}
            self.assertEqual(set(direct_calls), {lib_exe, t1_exe, t2_exe})
            for exe, (_, call_cwd, call_env) in direct_calls.items():
                self.assertEqual(call_cwd, str(crate))
                self.assertEqual(call_env["CARGO_MANIFEST_DIR"], str(crate))
                self.assertEqual(call_env["CARGO_MANIFEST_PATH"], manifest)
                self.assertEqual(call_env["CARGO_BIN_EXE_demo"], bin_exe)
                self.assertEqual(call_env["RUST_MIN_STACK"], "2097152")

            text = captured.getvalue().decode()
            self.assertIn(f"Running unittests src/lib.rs ({lib_exe})", text)
            self.assertIn(f"Running tests/t1.rs ({t1_exe})", text)
            self.assertIn(f"Running tests/t2.rs ({t2_exe})", text)
            self.assertIn("Doc-tests demo", text)


class TestWorkspaceCargoRegressionTest(unittest.TestCase):
    def test_parallel_harnesses_never_unlink_or_replace_shared_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "ws"
            (root / ".cargo").mkdir(parents=True)
            (root / "src").mkdir(parents=True)
            (root / "tests").mkdir(parents=True)
            (root / ".cargo" / "config.toml").write_text(
                '[env]\n'
                'RUST_MIN_STACK = { value = "2097152", force = true }\n'
                'FIXTURE_FORCED = { value = "from-config", force = true }\n'
            )
            (root / "Cargo.toml").write_text(
                '[package]\n'
                'name = "demo"\n'
                'version = "0.1.0"\n'
                'edition = "2021"\n'
            )
            (root / "src" / "lib.rs").write_text(
                "/// ```\n"
                "/// assert_eq!(demo::value(), 42);\n"
                "/// ```\n"
                "pub fn value() -> u32 { 42 }\n"
                "#[test]\n"
                "fn lib_sees_config_env() {\n"
                '    assert_eq!(std::env::var("FIXTURE_FORCED").unwrap(), "from-config");\n'
                '    assert_eq!(std::env::var("RUST_MIN_STACK").unwrap(), "2097152");\n'
                "}\n"
            )
            (root / "src" / "main.rs").write_text('fn main() { println!("ok"); }\n')
            for name in ("spawner", "peer_a", "peer_b", "peer_c"):
                (root / "tests" / f"{name}.rs").write_text(
                    "use std::os::unix::fs::MetadataExt;\n"
                    "use std::path::Path;\n"
                    "use std::process::Command;\n"
                    "#[test]\n"
                    f"fn {name}_spawns_shared_binary() {{\n"
                    '    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));\n'
                    "    assert!(tmp.is_dir());\n"
                    '    assert_eq!(std::env::var("FIXTURE_FORCED").unwrap(), "from-config");\n'
                    '    let bin = env!("CARGO_BIN_EXE_demo");\n'
                    "    let first_ino = std::fs::metadata(bin).unwrap().ino();\n"
                    "    for _ in 0..16 {\n"
                    "        let ino = std::fs::metadata(bin).unwrap().ino();\n"
                    "        assert_eq!(ino, first_ino, \"shared binary inode changed mid-test\");\n"
                    "        let out = Command::new(bin).output().unwrap();\n"
                    "        assert!(out.status.success());\n"
                    '        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");\n'
                    "    }\n"
                    f'    std::fs::write(tmp.join("{name}.ino"), first_ino.to_string()).unwrap();\n'
                    "}\n"
                )

            target = Path(tmp) / "target"
            inter = Path(tmp) / "intermediates"
            env = dict(
                os.environ,
                CARGO_TARGET_DIR=str(target),
                CARGO_BUILD_BUILD_DIR=str(inter),
                CARGO_TERM_COLOR="never",
                FIXTURE_FORCED="caller-value",
            )
            subprocess.run(
                ["cargo", "generate-lockfile", "--offline"],
                cwd=root,
                env=env,
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            # Pre-build once so the runner exercises a warm run (`--verify-test-list`).
            subprocess.run(
                ["cargo", "test", "--workspace", "--locked", "--no-run"],
                cwd=root,
                env=env,
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

            proc = subprocess.run(
                [sys.executable, str(SCRIPT), "--message-format=json", "--verify-test-list"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )

            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            bin_path = target / "debug" / "demo"
            ino_after = os.stat(bin_path).st_ino
            observed = {
                name: int((inter / "tmp" / f"{name}.ino").read_text().strip())
                for name in ("spawner", "peer_a", "peer_b", "peer_c")
            }
            self.assertEqual(
                set(observed.values()),
                {ino_after},
                f"shared binary was replaced across harnesses: observed={observed}, final={ino_after}",
            )
            self.assertIn("Running tests/spawner.rs (", proc.stdout)
            self.assertIn("Running unittests src/lib.rs (", proc.stdout)
            self.assertIn("Doc-tests demo", proc.stdout)
            self.assertIn("verified ", proc.stdout)


if __name__ == "__main__":
    unittest.main()
