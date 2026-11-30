"""Check a finished image as its role user, with the lock on stdin."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def expect(name, actual, expected):
    if actual != expected:
        raise SystemExit(f"{name}: expected {expected!r}, got {actual!r}")


lock = tomllib.load(sys.stdin.buffer)
role, skill_sha256 = sys.argv[1:]
if os.getuid() == 0:
    raise SystemExit("expected the image to run as a non-root user")
expect("working directory", Path.cwd(), Path("/work"))
expect("role home", Path(os.environ["HOME"]), Path("/var/lib/hgl-ai"))

expect("nats-server", output("nats-server", "-v"), "nats-server: v" + lock["nats"])
expect("hgl-ai", output("hgl-ai", "--version"), "hgl-ai " + lock["hgl_ai"])
installed = dict(line.split("\t") for line in output(
    "dpkg-query", "-W", "-f", "${Package}\t${Version}\n", *lock["apt"]
).splitlines())
expect("Ubuntu packages", installed, lock["apt"])
expect("default rustc", output("rustc", "--version").split()[1], lock["rust"][0])
for pin in lock["rust"]:
    expect("rustc", output("rustc", "+" + pin, "--version").split()[1], pin)
    for component in ["rustfmt", "clippy"]:
        output("cargo", "+" + pin, component.replace("rustfmt", "fmt"), "--version")

if role == "seats":
    expect("claude", output("claude", "--version"), lock["claude"] + " (Claude Code)")
    expect("codex", output("codex", "--version"), "codex-cli " + lock["codex"])
    expect("agy", output("agy", "--version"), lock["agy"])
    expect("Claude auto-update", os.environ["DISABLE_AUTOUPDATER"], "1")
    expect("agy auto-update", os.environ["AGY_CLI_DISABLE_AUTO_UPDATE"], "true")
    claude = json.loads(Path("/etc/claude-code/managed-settings.json").read_text())
    expect("Claude sandbox", claude["sandbox"]["enabled"], False)
    codex = tomllib.loads(Path("/etc/codex/config.toml").read_text())
    expect("Codex defaults", codex, {"check_for_update_on_startup": False})
    for directory in [".claude/skills", ".codex/skills", ".gemini/config/skills"]:
        skill = Path.home() / directory / "hgl-ai/SKILL.md"
        expect("skill", hashlib.sha256(skill.read_bytes()).hexdigest(), skill_sha256)
else:
    for cli in ["claude", "codex", "agy"]:
        expect(cli, shutil.which(cli), None)
