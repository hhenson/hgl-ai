"""Build and check the selected Podman images on a native Linux runner."""
import argparse
import hashlib
from pathlib import Path
import platform
import re
import subprocess
import tempfile

from artifacts import DEFAULT_LOCK, load, nats, ubuntu_args, url

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
ROLES = ("toolchain", "builder", "seats")


def package_args(packages):
    return " ".join(f"{name}={version}" for name, version in packages.items())


def check_base_sources(target, base, apt_args):
    command = ["podman", "run", "--rm", "--read-only", "--network=none",
               "--platform", target, "--entrypoint", "/bin/sh", "-i"]
    for family in ("ARCHIVE", "PORTS"):
        name = f"APT_{family}_ORIGINS"
        command.extend(["--env", f"{name}={apt_args[name]}"])
    family = subprocess.check_output(
        [*command, base, "-s", "--", "--classify-sources"],
        input=(HERE / "apt-install.sh").read_text(), text=True,
    ).strip()
    print(f"Ubuntu source family for {base}: {family}", flush=True)


def build(role, target, arguments, directory, prefix):
    tag = f"{prefix}-{role}:{target.split('/')[1]}"
    iidfile = directory / role
    command = ["podman", "build", "--layers", "--platform", target,
               "--iidfile", str(iidfile), "--tag", tag,
               "--file", str(HERE / f"Containerfile.{role}"),
               "--ignorefile", str(HERE / "context.ignore")]
    if role != "toolchain":
        command.append("--pull=never")
    for name, value in arguments.items():
        command.extend(["--build-arg", f"{name}={value}"])
    subprocess.run([*command, "."], cwd=ROOT, check=True)
    image = iidfile.read_text().strip().removeprefix("sha256:")
    digest = subprocess.check_output(
        ["podman", "image", "inspect", "--format", "{{.Digest}}", image], text=True
    ).strip()
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise SystemExit(f"missing manifest digest for {role}")
    print(f"{tag} {digest}", flush=True)
    return image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("role", choices=(*ROLES, "all", "check-base-sources"))
    parser.add_argument("--artifact-lock", type=Path, default=DEFAULT_LOCK)
    args = parser.parse_args()
    lock_text, lock, sources = load(args.artifact_lock)
    if not re.fullmatch(r"[^@]+@sha256:[0-9a-f]{64}", lock["base"]):
        parser.error("base must be pinned by digest")
    if not re.fullmatch(r"[0-9]{8}T[0-9]{6}Z", lock["ubuntu_snapshot"]):
        parser.error("ubuntu_snapshot must be a UTC snapshot timestamp")
    machine = platform.machine()
    arch = {"x86_64": "amd64", "aarch64": "arm64"}.get(machine)
    target = f"{platform.system().lower()}/{arch}"
    if target not in lock["platforms"]:
        parser.error(f"unsupported native platform {target}")
    base = sources["base_repository"] + ":" + lock["base"]
    apt_args = ubuntu_args(sources)
    check_base_sources(target, base, apt_args)
    if args.role == "check-base-sources":
        return
    assets = lock["assets"][arch]
    apt_plan = lock["apt_plan"][arch]
    release = nats(lock, sources, f"linux-{arch}")
    toolchain_args = {
        **apt_args,
        "BASE": base,
        "UBUNTU_SNAPSHOT": lock["ubuntu_snapshot"],
        "APT_PACKAGES": package_args(lock["apt"]),
        "APT_PLAN": package_args(apt_plan["tools"]),
        "BUILD_PACKAGES": package_args(lock["build_apt"]),
        "BUILD_APT_PLAN": package_args(apt_plan["build"]),
        "RUST_TOOLCHAINS": " ".join(lock["rust"]),
        "NATS_NAME": release["name"], "NATS_URL": release["url"],
        "NATS_SHA256": release["sha256"],
    }
    print(f"base {toolchain_args['BASE']}\nNATS {release['url']} sha256:{release['sha256']}", flush=True)
    skill = hashlib.sha256((ROOT / "skill/SKILL.md").read_bytes()).hexdigest()
    verifier = (HERE / "verify.py").read_text()
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        toolchain = build("toolchain", target, toolchain_args, directory, sources["local_image_prefix"])
        for role in ROLES:
            if role not in ("toolchain", args.role) and args.role != "all":
                continue
            image = toolchain
            if role != "toolchain":
                arguments = {"TOOLCHAIN": toolchain}
                if role == "seats":
                    if not re.fullmatch(r"[a-fA-F0-9]{128}", assets["agy_sha512"]):
                        parser.error(f"invalid agy SHA-512 for {arch}")
                    arguments.update(
                        CLAUDE=lock["claude"], CODEX=lock["codex"],
                        AGY_URL=url(sources["agy_base"].rstrip("/") + "/" + assets["agy_asset"]),
                        AGY_SHA512=assets["agy_sha512"],
                    )
                    print(f"agy {arguments['AGY_URL']} sha512:{arguments['AGY_SHA512']}", flush=True)
                image = build(role, target, arguments, directory, sources["local_image_prefix"])
            command = ["podman", "run", "--rm", "--read-only", "--network=none",
                       "-i", image, "python3", "-c", verifier, role, skill]
            subprocess.run(command, input=lock_text, text=True, check=True)
            if role == "builder":
                digest = subprocess.check_output(
                    ["podman", "image", "inspect", "--format", "{{.Digest}}", image], text=True
                ).strip()
                test = ["podman", "run", "--rm", "--read-only", "--network=none", "--user=0:0",
                        "--security-opt=no-new-privileges", "--cap-drop=all",
                        "--cap-add=setuid,setgid,kill", "-v", "/etc/hgl-builder", "-v", "/work",
                        "-v", "/var/lib/hgl-builder", "-i", image, "python3", "-", digest]
                with (HERE / "test-builder.py").open() as source:
                    subprocess.run(test, stdin=source, check=True, timeout=300)
            if role == "toolchain":
                # Exercise the same verifier with a stale lock against this image.
                wrong = re.sub(r'^nats = ".*"$', 'nats = "0.0.0"', lock_text, flags=re.M)
                result = subprocess.run(command, input=wrong, text=True, capture_output=True)
                if result.returncode != 1 or "nats-server: expected 'nats-server: v0.0.0'" not in result.stderr:
                    raise SystemExit("image verification did not reject the NATS version mismatch")


if __name__ == "__main__":
    main()
