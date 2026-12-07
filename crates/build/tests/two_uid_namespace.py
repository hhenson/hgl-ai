#!/usr/bin/env python3
"""Build and run the two-UID worktree acceptance in a disposable user namespace."""

import ctypes
import os
from pathlib import Path
import pwd
import shutil
import signal
import subprocess
import sys
import tempfile


def subordinate(path, user):
    for line in Path(path).read_text().splitlines():
        fields = line.split(":")
        if len(fields) == 3 and fields[0] == user and int(fields[2]) >= 2:
            return int(fields[1])
    raise SystemExit(f"missing two subordinate IDs for {user} in {path}")


def main():
    task = Path(os.environ["HGL_AI_TASK_DIR"]).resolve()
    src = task / "src"
    if subprocess.run(["git", "-C", src, "status", "--porcelain"], capture_output=True).stdout:
        raise SystemExit("commit the complete fixture first; the checkout must be clean")
    for tool in ["cargo", "git", "newuidmap", "newgidmap"]:
        if shutil.which(tool) is None:
            raise SystemExit(f"missing isolated-runner prerequisite: {tool}")
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    cargo = sysroot / "bin/cargo"
    user = pwd.getpwuid(os.getuid()).pw_name
    uid_map = [0, os.getuid(), 1, 1000, subordinate("/etc/subuid", user), 2]
    gid_map = [0, os.getgid(), 1, 1000, subordinate("/etc/subgid", user), 2]
    scratch = Path(tempfile.mkdtemp(prefix="two-uid-", dir=task / "tmp"))
    for name in ["tmp", "task", "target", "cargo", "home"]:
        (scratch / name).mkdir()
    print(f"checkout: {subprocess.check_output(['git', '-C', src, 'rev-parse', 'HEAD'], text=True).strip()}")
    print(f"namespace maps: uid 0 -> {uid_map[1]}, uid 1000/1001 -> {uid_map[4]}/{uid_map[4] + 1}")
    print(f"scratch: {scratch}")

    ready_r, ready_w = os.pipe()
    go_r, go_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(ready_r)
        os.close(go_w)
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.unshare(0x10000000) != 0:
            code = ctypes.get_errno()
            os.write(ready_w, b"E" + str(code).encode())
            os._exit(1)
        os.write(ready_w, b"R")
        if os.read(go_r, 1) != b"G":
            os._exit(1)
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(scratch / "home"),
            "TMPDIR": str(scratch / "tmp"),
            "CARGO_HOME": str(scratch / "cargo"),
            "CARGO_TARGET_DIR": str(scratch / "target"),
            "CARGO_TERM_COLOR": "never",
            "HGL_AI_TASK_DIR": str(scratch / "task"),
            "HGL_TEST_TWO_UID": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "RUSTC": str(sysroot / "bin/rustc"),
            "RUSTDOC": str(sysroot / "bin/rustdoc"),
        }
        args = [
            str(cargo), "test", "--manifest-path", str(src / "Cargo.toml"),
            "-p", "hgl-ai-build", "--locked", "--features", "integration-tests",
            "--test", "worktree", "separate_builder_user_fetches_seat_snapshot_read_only",
            "--", "--exact", "--nocapture",
        ]
        os.execve(str(cargo), args, env)

    os.close(ready_w)
    os.close(go_r)
    ready = os.read(ready_r, 16)
    if ready != b"R":
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        raise SystemExit(f"could not create the user namespace: {ready!r}")
    try:
        subprocess.run(["newuidmap", str(pid), *map(str, uid_map)], check=True)
        subprocess.run(["newgidmap", str(pid), *map(str, gid_map)], check=True)
    except subprocess.CalledProcessError:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        raise
    os.write(go_w, b"G")
    _, status = os.waitpid(pid, 0)
    code = os.waitstatus_to_exitcode(status)
    if code != 0:
        raise SystemExit(code)


if __name__ == "__main__":
    main()
