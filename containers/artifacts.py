"""Resolve pinned image and CI downloads from the selected version lock."""
import argparse
from pathlib import Path
import re
import tomllib
from urllib.parse import urlsplit


DEFAULT_LOCK = Path(__file__).with_name("versions.toml")


def load(lock_path):
    text = lock_path.read_text()
    lock = tomllib.loads(text)
    with (lock_path.parent / lock["artifact_sources"]).open("rb") as source:
        sources = tomllib.load(source)
    return text, lock, sources


def url(value, schemes=("https",)):
    parsed = urlsplit(value)
    if (parsed.scheme not in schemes or not parsed.hostname or parsed.username is not None
            or not re.fullmatch(r"[!-~]+", value) or any(c in value for c in "{}")):
        raise ValueError("invalid artifact URL")
    return value


def nats(lock, sources, platform):
    version = lock["nats"]
    if not re.fullmatch(r"[a-zA-Z0-9.+-]+", version):
        raise ValueError("invalid NATS version")
    name = f"nats-server-v{version}-{platform}"
    checksum = lock["nats_sha256"][platform]
    if not re.fullmatch(r"[0-9a-fA-F]{64}", checksum):
        raise ValueError(f"invalid NATS SHA-256 for {platform}")
    location = sources["nats_url"].replace("{version}", version).replace("{asset}", name + ".tar.gz")
    return dict(name=name, url=url(location), sha256=checksum.lower())


def ubuntu_args(sources):
    ubuntu = sources["ubuntu"]
    args = {"APT_SNAPSHOT_BASE": url(ubuntu["snapshot"])}
    for family in ("archive", "ports"):
        origins = ubuntu[f"{family}_origins"]
        mirrors = ubuntu[f"{family}_mirrors"]
        if not origins or not mirrors:
            raise ValueError(f"missing Ubuntu {family} origins or mirrors")
        for origin in origins:
            url("https://" + origin)
        args[f"APT_{family.upper()}_ORIGINS"] = " ".join(origins)
        args[f"APT_{family.upper()}_MIRRORS"] = " ".join(url(m, ("https", "http")) for m in mirrors)
    return args


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Print the pinned NATS asset for CI.")
    parser.add_argument("platform", choices=("linux-amd64", "linux-arm64", "darwin-amd64", "darwin-arm64"))
    parser.add_argument("--artifact-lock", type=Path, default=DEFAULT_LOCK)
    args = parser.parse_args()
    _, lock, sources = load(args.artifact_lock)
    for key, value in nats(lock, sources, args.platform).items():
        print(f"{key}={value}")
