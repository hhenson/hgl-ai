"""Run Cargo's default workspace tests in parallel, keeping each harness's log together."""

from concurrent.futures import ThreadPoolExecutor, as_completed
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
                    selectors.add(("--" + kind, target["name"]))
                else:
                    selectors.add(("--lib",))
        if build.wait():
            sys.exit(1)
    sys.stdout.flush()
    # Start the long integration tests and the library unit tests first.
    first = [("--test", "users_live"), ("--lib",), ("--test", "bridge_cli"), ("--test", "proxy")]
    return [s for s in first if s in selectors] + sorted(selectors.difference(first)) + [("--doc",)]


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
