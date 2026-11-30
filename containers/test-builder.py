"""Exercise both builder lanes on the same commits inside an isolated image test.

The image test has only loopback, three fresh role volumes, and a disposable
JetStream. The native executor is the reference for each verdict.
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

digest = sys.argv[1]
credential = Path("/etc/hgl-builder/hub.cred")


def run(*args, **kw):
    return subprocess.check_output(args, text=True, timeout=90, **kw).strip()


def serve(stack, *args):
    child = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)

    def stop():
        child.terminate()
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
    stack.callback(stop)
    return child


def wait_for(fn):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if fn():
            return
        time.sleep(0.1)
    raise RuntimeError("fixture did not become ready")


with tempfile.TemporaryDirectory(dir="/var/lib/hgl-builder") as scratch, ExitStack() as processes:
    root = Path(scratch)
    os.umask(0o077)
    credential.write_text(secrets.token_hex(32))
    nats_config = root / "nats.conf"
    nats_config.write_text(f'authorization {{ token: "{credential.read_text()}" }}\n')
    nats = serve(processes, "nats-server", "-js", "-a", "127.0.0.1", "-p", "-1",
                 "-c", nats_config, "-sd", root / "store", "--ports_file_dir", root)
    ports = root / f"nats-server_{nats.pid}.ports"
    wait_for(ports.exists)
    hub = json.loads(ports.read_text())["nats"][0]

    origin = root / "demo"
    run("git", "init", "-q", "-b", "main", origin)
    serve(processes, "git", "daemon", "--listen=127.0.0.1", "--export-all", f"--base-path={root}", root)
    configs = {}
    for label in ["native", "container"]:
        config = root / f"{label}.toml"
        config.write_text(f'''host = "{label}"
[hub]
url = "{hub}"
token_file = "{credential}"
[paths]
work_root = "/var/lib/hgl-builder/{label}/work"
data_dir = "/var/lib/hgl-builder/{label}/data"
[github]
owner = "example"
repos = ["demo"]
wrapper = "demo"
branch_prefix = "test/"
clone_url = "git://127.0.0.1/{{repo}}"
[builder]
credential = "{credential}"
toolchains = ["git"]
''' + (f'image_digest = "{digest}"\n' if label == "container" else ""))
        configs[label] = config
    cli = ["hgl-ai", "--config", configs["native"]]
    run(*cli, "init")
    recipe = root / "demo.toml"
    recipe.write_text('''repo = "demo"
[[step]]
name = "check"
run = "sh check.sh"
time = "30s"
memcap_gb = 1
[[step]]
name = "boundary"
run = """test "$(id -u)" = 1000 && test "$(id -G)" = 1000 &&
    test -z "${HGL_AI_CONFIG-}${GH_TOKEN-}" &&
    ! head -c 1 /etc/hgl-builder/hub.cred >/dev/null 2>&1"""
time = "30s"
memcap_gb = 1
''')
    run(*cli, "build", "recipe", "import", recipe)
    builders = {label: serve(processes, "hgl-ai", "--config", cfg, "builder", "run")
                for label, cfg in configs.items()}

    def ready():
        assert all(p.poll() is None for p in builders.values())
        records = [json.loads(line) for line in run(*cli, "--json", "builder", "list").splitlines()]
        return (any(r["label"] == "native" and r["executor"] == "local" for r in records)
                and any(r["label"] == "container" and r["executor"] == "container"
                        and r["image_digest"] == digest for r in records))
    wait_for(ready)

    def build(label, step, status):
        result = subprocess.run([*cli, "--json", "build", "run", "demo", "--platform", "linux",
                                 "--builder", label, "--steps", step, "--dir", origin,
                                 "--head", head, "--timeout", "60s"],
                                stdout=subprocess.PIPE, text=True, timeout=75)
        summary = json.loads(result.stdout)
        assert result.returncode == (0 if status == "pass" else 1), summary["status"]
        assert (summary["host"], summary["head"], summary["status"]) == (label, head, status)
        assert [(s["name"], s["status"]) for s in summary["steps"]] == [(step, status)]
        return summary["recipe_rev"]

    for code, expected in [(0, "pass"), (1, "fail")]:
        (origin / "check.sh").write_text(f"exit {code}\n")
        run("git", "-C", origin, "add", "check.sh")
        run("git", "-C", origin, "-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid",
            "commit", "-qm", expected)
        head = run("git", "-C", origin, "rev-parse", "HEAD")
        assert build("native", "check", expected) == build("container", "check", expected)
        build("container", "boundary", "pass")
        print(f"native/container: {head} {expected}; step credential denied", flush=True)
