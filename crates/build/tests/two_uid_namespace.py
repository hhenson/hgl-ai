#!/usr/bin/env python3
"""Build and run the two-UID worktree acceptance in a disposable rootless container."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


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


def main():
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
    scratch = Path(tempfile.mkdtemp(prefix="two-uid-", dir=task / "tmp"))
    scratch.chmod(0o777)
    for name in ["tmp", "task", "target", "cargo", "home", "xdg", "storage", "run"]:
        (scratch / name).mkdir()
    (scratch / "xdg").chmod(0o700)
    storage = scratch / "storage.toml"
    storage.write_text(
        f'[storage]\ndriver = "overlay"\ngraphroot = "{scratch}/storage"\nrunroot = "{scratch}/run"\n'
    )
    image = "hgl-two-uid-fixture"
    base = "docker.io/library/ubuntu:26.04@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db"
    containerfile = scratch / "Containerfile"
    containerfile.write_text(
        f"FROM {base}\nRUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential ca-certificates git && rm -rf /var/lib/apt/lists/*\n"
    )
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(scratch / "home"),
        "TMPDIR": str(scratch / "tmp"),
        "XDG_RUNTIME_DIR": str(scratch / "xdg"),
        "CONTAINERS_STORAGE_CONF": str(storage),
    }
    try:
        exercise(scratch, env, src, sysroot, image, containerfile)
    finally:
        reset = subprocess.run(
            ["podman", "--cgroup-manager=cgroupfs", "system", "reset", "--force"],
            env=env,
            capture_output=True,
        )
        if reset.returncode != 0:
            print(reset.stderr.decode(errors="replace"), file=sys.stderr)
        subprocess.run(
            ["podman", "unshare", "rm", "-rf", str(scratch / "storage"), str(scratch / "run")],
            env=env,
            capture_output=True,
        )
        shutil.rmtree(scratch)
        print(f"cleaned: {scratch}")


if __name__ == "__main__":
    main()
