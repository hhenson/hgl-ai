#!/usr/bin/env python3
"""Build and run the two-UID worktree acceptance in a disposable rootless container."""

from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile


class ReceivedSignal(BaseException):
    def __init__(self, signum):
        self.signum = signum
        super().__init__(signal.Signals(signum).name)


class CleanupError(Exception):
    pass


HANDLED_SIGNALS = (signal.SIGTERM, signal.SIGINT)


@contextmanager
def defer_signals():
    previous = signal.pthread_sigmask(signal.SIG_BLOCK, HANDLED_SIGNALS)
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def exercise(scratch, env, src, sysroot, image, containerfile):
    head = subprocess.check_output(
        ["git", "-C", src, "rev-parse", "HEAD"], text=True
    ).strip()
    print(f"checkout: {head}")
    print(f"scratch: {scratch}", flush=True)
    subprocess.run(
        ["podman", "--cgroup-manager=cgroupfs", "build", "--quiet", "--tag", image,
         "--file", containerfile, scratch],
        env=env,
        check=True,
    )
    container_env = [
        "HOME=/work/home",
        "TMPDIR=/work/tmp",
        "CARGO_HOME=/work/cargo",
        "CARGO_TARGET_DIR=/work/target",
        "CARGO_TERM_COLOR=never",
        "HGL_AI_TASK_DIR=/work/task",
        "HGL_TEST_TWO_UID=1",
        "GIT_CONFIG_GLOBAL=/dev/null",
        "GIT_CONFIG_NOSYSTEM=1",
        "RUSTC=/opt/toolchain/bin/rustc",
        "RUSTDOC=/opt/toolchain/bin/rustdoc",
    ]
    mounts = [
        "--volume", f"{src}:/src:ro",
        "--volume", f"{scratch}:/work:rw",
        "--volume", f"{sysroot}:/opt/toolchain:ro",
    ]
    cargo = "/opt/toolchain/bin/cargo"
    common = ["podman", "--cgroup-manager=cgroupfs", "run", "--rm", *mounts]
    for variable in container_env:
        common.extend(["--env", variable])
    subprocess.run(
        [*common, "--network=host", image, cargo, "fetch",
         "--manifest-path", "/src/Cargo.toml", "--locked"],
        env=env,
        check=True,
    )
    subprocess.run(
        [*common, "--network=none", image, cargo, "test",
         "--manifest-path", "/src/Cargo.toml", "-p", "hgl-ai-build",
         "--locked", "--offline", "--features", "integration-tests",
         "--test", "worktree", "separate_builder_user_fetches_seat_snapshot_read_only",
         "--", "--exact", "--nocapture"],
        env=env,
        check=True,
    )


def cleanup(scratch, env):
    with defer_signals():
        cleanup_confined(scratch, env)


def cleanup_confined(scratch, env):
    if not scratch.exists():
        return
    if not (scratch / "storage").exists():
        shutil.rmtree(scratch)
        return
    for name in ["home", "tmp", "xdg", "run"]:
        (scratch / name).mkdir(exist_ok=True)
    (scratch / "xdg").chmod(0o700)
    storage = scratch / "storage.toml"
    if not storage.exists():
        storage.write_text(
            f'[storage]\ndriver = "overlay"\ngraphroot = "{scratch}/storage"\nrunroot = "{scratch}/run"\n'
        )
    script = """
podman --cgroup-manager=cgroupfs --root "$1/storage" --runroot "$1/run" system reset --force
umount -R "$1/storage" 2>/dev/null
chmod -R u+rwX "$1"
rm -rf "$1"
"""
    command = ["podman", "unshare", "sh", "-c", script, "sh", str(scratch)]
    try:
        result = subprocess.run(command, env=env, capture_output=True)
    except Exception as error:
        raise CleanupError(f"{command}: {error}") from error
    if result.returncode != 0:
        stderr = result.stderr.decode(errors="replace").strip()
        raise CleanupError(
            f"cleanup of {scratch} failed with exit {result.returncode}: {stderr}"
        )
    try:
        shutil.rmtree(scratch)
    except FileNotFoundError:
        pass
    except OSError as error:
        raise CleanupError(f"cleanup of {scratch} failed: {error}") from error


def run_fixture(scratch, env, run):
    try:
        run()
    except BaseException:
        try:
            cleanup(scratch, env)
        except BaseException as error:
            print(f"cleanup failed: {error}", file=sys.stderr)
        raise
    cleanup(scratch, env)
    print(f"cleaned: {scratch}")


def main():
    def receive(signum, _frame):
        raise ReceivedSignal(signum)

    previous = {signum: signal.signal(signum, receive) for signum in HANDLED_SIGNALS}
    scratch = None
    env = {}
    try:
        task = Path(os.environ["HGL_AI_TASK_DIR"]).resolve()
        src = task / "src"
        status = subprocess.run(
            ["git", "-C", src, "status", "--porcelain"], capture_output=True, check=True
        )
        if status.stdout:
            raise SystemExit("commit the complete fixture first; the checkout must be clean")
        for tool in ["podman", "rustc"]:
            if shutil.which(tool) is None:
                raise SystemExit(f"missing isolated-runner prerequisite: {tool}")
        sysroot = Path(
            subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
        )
        (task / "tmp").mkdir(exist_ok=True)
        with defer_signals():
            scratch = Path(tempfile.mkdtemp(prefix="two-uid-", dir=task / "tmp"))
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(scratch / "home"),
            "TMPDIR": str(scratch / "tmp"),
            "XDG_RUNTIME_DIR": str(scratch / "xdg"),
            "CONTAINERS_STORAGE_CONF": str(scratch / "storage.toml"),
        }

        def run():
            scratch.chmod(0o777)
            for name in ["tmp", "task", "target", "cargo", "home", "xdg", "storage", "run"]:
                (scratch / name).mkdir()
            (scratch / "xdg").chmod(0o700)
            (scratch / "storage.toml").write_text(
                f'[storage]\ndriver = "overlay"\ngraphroot = "{scratch}/storage"\nrunroot = "{scratch}/run"\n'
            )
            image = "hgl-two-uid-fixture"
            base = "docker.io/library/ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db"
            containerfile = scratch / "Containerfile"
            containerfile.write_text(
                f"FROM {base}\nRUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential ca-certificates git && rm -rf /var/lib/apt/lists/*\n"
            )
            exercise(scratch, env, src, sysroot, image, containerfile)

        run_fixture(scratch, env, run)
    except BaseException as caught:
        if scratch is not None and scratch.exists():
            try:
                cleanup(scratch, env)
            except BaseException as error:
                print(f"cleanup failed: {error}", file=sys.stderr)
        if isinstance(caught, ReceivedSignal):
            signal.signal(caught.signum, signal.SIG_DFL)
            signal.raise_signal(caught.signum)
        else:
            raise
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


if __name__ == "__main__":
    main()
