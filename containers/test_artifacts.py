"""Offline fixtures for the CI selector, Podman build arguments and Linux uv recipe."""
import hashlib
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


class ArtifactTest(unittest.TestCase):
    def test_role_image_sources_recipe_compatibility(self):
        recipe = tomllib.loads((HERE.parent / "recipes/hgl-ai.toml").read_text())
        sources = next(step for step in recipe["step"] if step["name"] == "role-image-sources")
        for declared, supported, wrapped, expected in (
            (False, False, False, "skipped: no role-image-sources check in this checkout\n"),
            (True, True, True, "python wrapper\nchecked pinned image\n"),
            (False, True, False, "checked pinned image\n"),
            (True, False, False, ""),
        ):
            with (self.subTest(declared=declared, supported=supported, wrapped=wrapped),
                  tempfile.TemporaryDirectory() as tmp):
                root = Path(tmp)
                (root / "recipes").mkdir()
                name = "role-image-sources" if declared else "role-image-context"
                (root / "recipes/hgl-ai.toml").write_text(f'[[step]]\nname = "{name}"\n')
                (root / "containers").mkdir()
                roles = ("all", "check-base-sources") if supported else ("all",)
                (root / "containers/build.py").write_text(
                    "import argparse\n"
                    "parser = argparse.ArgumentParser()\n"
                    f"parser.add_argument('role', choices={roles!r})\n"
                    "parser.parse_args()\n"
                    "print('checked pinned image')\n"
                )
                if wrapped:
                    (root / "ci").mkdir()
                    (root / "ci/with-python.sh").write_text('echo "python wrapper"\nexec python3 "$@"\n')
                result = subprocess.run(["sh", "-c", sources["run"]], cwd=root, text=True, capture_output=True)
                self.assertEqual(result.stdout, expected)
                if declared and not supported:
                    self.assertEqual(result.returncode, 2)
                    self.assertIn("invalid choice: 'check-base-sources'", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)

    def test_ci_and_image_build_select_the_same_mirrored_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lock = root / "lock.toml"
            orig = (HERE / "versions.toml").read_text()
            lock.write_text(orig.replace("../examples/artifact-sources.toml", "sources.toml"))
            (root / "sources.toml").write_text("""
nats_url = "https://releases.example/another-owner/{version}/{asset}"
base_repository = "base.example/project/os"
agy_base = "https://clis.example/vendor"
local_image_prefix = "images.example/staging/role"
[ubuntu]
snapshot = "https://snap.example/dates"
archive_origins = ["original.example/archive"]
ports_origins = ["original.example/ports"]
archive_mirrors = ["https://apt.example/archive"]
ports_mirrors = ["https://apt.example/ports"]
""")
            pins = tomllib.loads(orig)
            for platform, digest in pins["nats_sha256"].items():
                selected = subprocess.check_output(
                    [sys.executable, HERE / "artifacts.py", platform, "--artifact-lock", lock], text=True)
                release = dict(line.split("=", 1) for line in selected.splitlines())
                name = f"nats-server-v{pins['nats']}-{platform}"
                self.assertEqual(release, dict(name=name, sha256=digest,
                    url=f"https://releases.example/another-owner/{pins['nats']}/{name}.tar.gz"))

            commands = []

            def podman(cmd, **kwargs):
                if cmd[:2] == ["podman", "build"]:
                    Path(cmd[cmd.index("--iidfile") + 1]).write_text("image-id")
                    commands.append(cmd)
                if kwargs.get("capture_output"):
                    return subprocess.CompletedProcess(cmd, 1, stderr="nats-server: expected 'nats-server: v0.0.0'")
                return subprocess.CompletedProcess(cmd, 0)

            def podman_output(cmd, **kwargs):
                if cmd[:2] == ["podman", "run"]:
                    commands.append(cmd)
                    self.assertEqual(kwargs["input"], (HERE / "apt-install.sh").read_text())
                    return "archive\n"
                return "sha256:" + "a" * 64

            with (patch.object(sys, "argv", ["build.py", "seats", "--artifact-lock", str(lock)]),
                  patch.object(sys, "path", [str(HERE), *sys.path]),
                  patch("platform.machine", return_value="x86_64"),
                  patch("platform.system", return_value="Linux"),
                  patch("subprocess.run", side_effect=podman),
                  patch("subprocess.check_output", side_effect=podman_output)):
                runpy.run_path(str(HERE / "build.py"), run_name="__main__")
            check, tools, seats = commands
            base = "base.example/project/os:" + pins["base"]
            self.assertEqual(check[-4:], [base, "-s", "--", "--classify-sources"])
            self.assertIn("--network=none", check)
            self.assertIn("APT_ARCHIVE_ORIGINS=original.example/archive", check)
            self.assertIn("APT_PORTS_ORIGINS=original.example/ports", check)
            self.assertIn("BASE=" + base, tools)
            self.assertIn("images.example/staging/role-toolchain:amd64", tools)
            self.assertIn("APT_ARCHIVE_MIRRORS=https://apt.example/archive", tools)
            self.assertIn("NATS_SHA256=" + pins["nats_sha256"]["linux-amd64"], tools)
            self.assertIn(f"NATS_URL=https://releases.example/another-owner/{pins['nats']}/"
                          f"nats-server-v{pins['nats']}-linux-amd64.tar.gz", tools)
            self.assertIn("AGY_URL=https://clis.example/vendor/" + pins["assets"]["amd64"]["agy_asset"], seats)
            self.assertIn("AGY_SHA512=" + pins["assets"]["amd64"]["agy_sha512"], seats)

    def test_uv_recipe_checks_selected_archive_before_running_it(self):
        recipe = tomllib.loads((HERE.parent / "recipes/hgraph.toml").read_text())
        deps = next(step for step in recipe["step"] if step["name"] == "deps")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "archive.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                script = b"#!/bin/sh\nexit 73\n"
                info = tarfile.TarInfo("tool/uv")
                info.size, info.mode = len(script), 0o755
                tar.addfile(info, io.BytesIO(script))
            for name, script in {
                "flock": "exit 0",
                "uname": 'echo "$ARCH"',
                "curl": 'while [ "$1" != -o ]; do shift; done; shift; dest=$1; shift; '
                        '[ "$1" = -- ] && [ "$2" = "$EXPECTED_URL" ] || exit 42; cp "$ARCHIVE" "$dest"',
            }.items():
                path = root / name
                path.write_text("#!/bin/sh\n" + script + "\n")
                path.chmod(0o755)
            for arch in ("aarch64", "x86_64"):
                url = f"https://tools.example/other-team/{arch}.tgz"
                env = os.environ | deps["env"] | {
                    "XDG_CACHE_HOME": str(root / "cache"), "PATH": str(root) + ":" + os.environ["PATH"],
                    "ARCHIVE": str(archive), "ARCH": arch, "EXPECTED_URL": url, f"UV_{arch.upper()}_URL": url,
                }
                for matches in (False, True):
                    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                    env[f"UV_{arch.upper()}_SHA256"] = digest if matches else "0" * 64
                    result = subprocess.run(["sh", "-c", deps["run"]], env=env, capture_output=True, text=True)
                    if matches:
                        self.assertEqual(result.returncode, 73, result.stderr)
                    else:
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("FAILED", result.stdout + result.stderr)
