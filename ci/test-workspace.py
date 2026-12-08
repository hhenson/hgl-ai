"""Run Cargo's default workspace tests in parallel, keeping each harness's log together."""

from concurrent.futures import ThreadPoolExecutor, as_completed
import difflib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

CARGO = ["cargo", "test", "--workspace", "--locked"]


def cargo_config_env(root):
    """Return `[env]` overrides from `<root>/.cargo/config(.toml)` as Cargo applies them."""
    for name in ("config.toml", "config"):
        path = Path(root) / ".cargo" / name
        if path.is_file():
            with path.open("rb") as f:
                data = tomllib.load(f)
            return data.get("env", {}) if isinstance(data, dict) else {}
    return {}


def apply_cargo_env(env, entries, root):
    for key, spec in entries.items():
        if isinstance(spec, str):
            env.setdefault(key, spec)
        elif isinstance(spec, dict) and "value" in spec:
            value = str(spec["value"])
            if spec.get("relative"):
                value = os.path.normpath(os.path.join(root, value))
            if spec.get("force") or key not in env:
                env[key] = value


def harness_label(target, manifest_dir):
    rel_src = os.path.relpath(target["src_path"], manifest_dir)
    kind = target["kind"][0]
    if kind in ("test", "example", "bench"):
        return rel_src
    return f"unittests {rel_src}"


def build_tests(argv=None, cwd=None):
    # Discover exactly the harnesses Cargo builds, with workspace feature unification.
    # The recipe consumes Cargo JSON. CI renders compiler diagnostics as usual.
    argv = sys.argv[1:] if argv is None else argv
    cwd = os.getcwd() if cwd is None else cwd
    root = os.path.realpath(cwd)
    machine = "--message-format=json" in argv
    output = "json" if machine else "json-render-diagnostics"
    harnesses = []
    seen_exes = set()
    package_bins = {}
    reused = []
    has_doctests = False
    with subprocess.Popen(
        [*CARGO, "--no-run", f"--message-format={output}"],
        stdout=subprocess.PIPE,
        cwd=cwd,
    ) as build:
        for line in build.stdout:
            if machine:
                sys.stdout.buffer.write(line)
            msg = json.loads(line)
            if msg.get("reason") != "compiler-artifact":
                continue
            target = msg["target"]
            manifest_path = msg.get("manifest_path", "")
            if target.get("doctest") and manifest_path:
                try:
                    if os.path.commonpath([root, os.path.realpath(manifest_path)]) == root:
                        has_doctests = True
                except ValueError:
                    pass
            exe = msg.get("executable")
            if not exe:
                continue
            if not msg["profile"]["test"]:
                if "bin" in target["kind"]:
                    package_bins.setdefault(msg["package_id"], {})[target["name"]] = exe
                continue
            kind = target["kind"][0]
            if kind in ("bin", "test", "example", "bench"):
                selector = ("--" + kind, target["name"])
            else:
                selector = ("--lib",)
            if msg["fresh"]:
                reused.append((msg, selector))
            if exe not in seen_exes:
                seen_exes.add(exe)
                harnesses.append((msg, selector))
        if build.wait():
            sys.exit(1)
    sys.stdout.flush()
    if "--verify-test-list" in argv and reused:
        # Sample the #664 regression harness first whenever Cargo reused it.
        sample, selector = min(reused, key=lambda item: (
            item[0]["target"]["name"] != "hgl_ai_gh", item[0]["package_id"], item[1]
        ))
        verify_test_list(sample, selector, cwd=cwd)
    # Start the long integration tests and library unit tests first.
    first = [
        ("test", "users_live"),
        ("lib", "hgl_ai_roles"),
        ("lib", "hgl_ai_bridge"),
        ("test", "bridge_cli"),
        ("test", "proxy"),
        ("test", "recipes"),
        ("test", "build_cli"),
    ]
    rank = {key: i for i, key in enumerate(first)}

    def order(item):
        msg, _ = item
        target = msg["target"]
        kind = target["kind"][0]
        name = target["name"]
        key = (kind, name)
        if key in rank:
            return (0, rank[key], msg["package_id"], name, msg["executable"])
        if kind not in ("bin", "test", "example", "bench"):
            return (1, 0, msg["package_id"], name, msg["executable"])
        return (2, 0, kind, name, msg["package_id"], msg["executable"])

    harnesses.sort(key=order)
    return harnesses, package_bins, has_doctests


def verify_test_list(sample, selector, cwd=None):
    # Compare the actual workspace executable with a clean build of the same
    # package and features. Cargo's JSON manifest path alone can refer to the
    # current checkout even when the executable came from an older one.
    args = ["--list", "--format", "terse"]
    warm = subprocess.check_output([sample["executable"], *args], text=True)
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(
            os.environ,
            CARGO_TARGET_DIR=os.path.join(tmp, "target"),
            CARGO_BUILD_BUILD_DIR=os.path.join(tmp, "intermediates"),
        )
        cmd = ["cargo", "test", "--locked", "-p", sample["package_id"], *selector, "--no-default-features"]
        if sample["features"]:
            cmd.extend(["--features", ",".join(sample["features"])])
        cold = subprocess.check_output([*cmd, "--", *args], cwd=cwd, env=env, text=True)
    actual, expected = sorted(warm.splitlines()), sorted(cold.splitlines())
    name = sample["target"]["name"]
    if actual != expected:
        diff = difflib.unified_diff(actual, expected, fromfile="reused", tofile="cold", lineterm="")
        print(*diff, sep="\n", file=sys.stderr)
        sys.exit(f"{name}: reused and cold test lists differ")
    print(f"{name}: verified {len(actual)} test and benchmark names against a cold build", flush=True)


def ensure_target_tmpdir(cwd):
    build_dir = (
        os.environ.get("CARGO_BUILD_BUILD_DIR")
        or os.environ.get("CARGO_TARGET_DIR")
        or "target"
    )
    os.makedirs(os.path.join(cwd, build_dir, "tmp"), exist_ok=True)


def harness_env(msg, package_bins, base_env):
    env = dict(base_env)
    manifest_path = msg["manifest_path"]
    manifest_dir = os.path.dirname(manifest_path)
    env.setdefault("CARGO", shutil.which("cargo") or "cargo")
    env["CARGO_MANIFEST_DIR"] = manifest_dir
    env["CARGO_MANIFEST_PATH"] = manifest_path
    for bin_name, bin_exe in package_bins.get(msg["package_id"], {}).items():
        env[f"CARGO_BIN_EXE_{bin_name}"] = bin_exe
    return env


def run_harness(msg, package_bins, base_env, log):
    exe = msg["executable"]
    manifest_dir = os.path.dirname(msg["manifest_path"])
    label = harness_label(msg["target"], manifest_dir)
    env = harness_env(msg, package_bins, base_env)
    with open(log, "wb") as out:
        out.write(f"     Running {label} ({exe})\n".encode())
        out.flush()
        result = subprocess.run(
            [exe], cwd=manifest_dir, env=env, stdout=out, stderr=subprocess.STDOUT
        )
        if result.returncode < 0:
            out.write(
                f"error: process didn't exit successfully: `{exe}` (signal: {-result.returncode})\n".encode()
            )
        elif result.returncode != 0:
            target = msg["target"]
            kind = target["kind"][0]
            sel = f"--{kind} {target['name']}" if kind in ("bin", "test", "example", "bench") else "--lib"
            out.write(f"error: test failed, to rerun pass `{sel}`\n".encode())
        return result.returncode


def run_doctests(log, cwd, env):
    with open(log, "wb") as out:
        return subprocess.run(
            [*CARGO, "--doc"], cwd=cwd, env=env, stdout=out, stderr=subprocess.STDOUT
        ).returncode


def main(argv=None, cwd=None):
    cwd = os.getcwd() if cwd is None else cwd
    harnesses, package_bins, has_doctests = build_tests(argv=argv, cwd=cwd)
    ensure_target_tmpdir(cwd)
    # Keep simultaneous libtest harnesses bounded on large builders.
    base_env = dict(os.environ)
    base_env.setdefault("RUST_TEST_THREADS", str(min(8, os.cpu_count() or 1)))
    apply_cargo_env(base_env, cargo_config_env(cwd), cwd)
    failed = False
    with tempfile.TemporaryDirectory() as tmp:
        # Run pre-built test executables directly so no sibling `cargo test`
        # invocation re-uplifts (`unlink` + clone/copy) shared binaries such as
        # `target/debug/hgl-ai` while another harness spawns them (hgl-ai#1335).
        with ThreadPoolExecutor(max_workers=4) as pool:
            jobs = {}
            for i, (msg, _) in enumerate(harnesses):
                log = os.path.join(tmp, str(i))
                jobs[pool.submit(run_harness, msg, package_bins, base_env, log)] = log
            for job in as_completed(jobs):
                with open(jobs[job], "rb") as log:
                    shutil.copyfileobj(log, sys.stdout.buffer)
                sys.stdout.flush()
                if job.result():
                    failed = True
        if has_doctests:
            doc_log = os.path.join(tmp, "doc")
            doc_rc = run_doctests(doc_log, cwd, base_env)
            with open(doc_log, "rb") as log:
                shutil.copyfileobj(log, sys.stdout.buffer)
            sys.stdout.flush()
            if doc_rc:
                failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
