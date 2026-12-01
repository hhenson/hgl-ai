"""Run Cargo's default workspace tests in parallel, keeping each harness's log together."""

from concurrent.futures import ThreadPoolExecutor, as_completed
import difflib
import json
import os
import shutil
import subprocess
import sys
import tempfile

CARGO = ["cargo", "test", "--workspace", "--locked"]


def build_tests():
    # Discover exactly the harnesses Cargo builds, with workspace feature unification.
    # The recipe consumes Cargo JSON. CI renders compiler diagnostics as usual.
    machine = "--message-format=json" in sys.argv[1:]
    output = "json" if machine else "json-render-diagnostics"
    selectors = set()
    reused = []
    with subprocess.Popen(
        [*CARGO, "--no-run", f"--message-format={output}"], stdout=subprocess.PIPE
    ) as build:
        for line in build.stdout:
            if machine:
                sys.stdout.buffer.write(line)
            msg = json.loads(line)
            if msg.get("executable") and msg["profile"]["test"]:
                target = msg["target"]
                kind = target["kind"][0]
                if kind in ("bin", "test", "example", "bench"):
                    selector = ("--" + kind, target["name"])
                else:
                    selector = ("--lib",)
                selectors.add(selector)
                if msg["fresh"]:
                    reused.append((msg, selector))
        if build.wait():
            sys.exit(1)
    sys.stdout.flush()
    if "--verify-test-list" in sys.argv and reused:
        # Sample the #664 regression harness first whenever Cargo reused it.
        sample, selector = min(reused, key=lambda item: (
            item[0]["target"]["name"] != "hgl_ai_gh", item[0]["package_id"], item[1]
        ))
        verify_test_list(sample, selector)
    # Start the long integration tests and the library unit tests first.
    first = [("--test", "users_live"), ("--lib",), ("--test", "bridge_cli"), ("--test", "proxy")]
    return [s for s in first if s in selectors] + sorted(selectors.difference(first)) + [("--doc",)]


def verify_test_list(sample, selector):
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
        cold = subprocess.check_output([*cmd, "--", *args], env=env, text=True)
    actual, expected = sorted(warm.splitlines()), sorted(cold.splitlines())
    name = sample["target"]["name"]
    if actual != expected:
        diff = difflib.unified_diff(actual, expected, fromfile="reused", tofile="cold", lineterm="")
        print(*diff, sep="\n", file=sys.stderr)
        sys.exit(f"{name}: reused and cold test lists differ")
    print(f"{name}: verified {len(actual)} test and benchmark names against a cold build", flush=True)


def run(selector, log):
    with open(log, "wb") as out:
        return subprocess.run([*CARGO, *selector], stdout=out, stderr=subprocess.STDOUT).returncode


def main():
    selectors = build_tests()
    # Keep simultaneous libtest harnesses bounded on large builders.
    os.environ.setdefault("RUST_TEST_THREADS", str(min(8, os.cpu_count() or 1)))
    failed = False
    with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(max_workers=4) as pool:
        jobs = {}
        for i, selector in enumerate(selectors):
            log = os.path.join(tmp, str(i))
            jobs[pool.submit(run, selector, log)] = log
        for job in as_completed(jobs):
            with open(jobs[job], "rb") as log:
                shutil.copyfileobj(log, sys.stdout.buffer)
            sys.stdout.flush()
            if job.result():
                failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
