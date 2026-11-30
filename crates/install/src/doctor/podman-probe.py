"""Exit status only. Never read or report token contents."""
import os
from pathlib import Path
import sys

credential = Path("/etc/hgl-builder/hub.cred")
if len(sys.argv) == 1:
    if os.geteuid() != 0 or credential.stat().st_mode & 0o777 != 0o600:
        sys.exit(1)
    with credential.open("rb"):
        pass
    process_env = Path("/proc/1/environ").read_bytes().split(b"\0")
    keys = {item.partition(b"=")[0].decode(errors="replace") for item in process_env}
    if keys & {"GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN",
               "OPENAI_API_KEY", "CODEX_ACCESS_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN",
               "GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS", "SSH_AUTH_SOCK"}:
        sys.exit(1)
else:
    if os.geteuid() != 1000 or os.getegid() != 1000 or os.getgroups():
        sys.exit(1)
    try:
        credential.open("rb").close()
    except PermissionError:
        pass
    else:
        sys.exit(1)

homes = [Path.home(), Path("/var/lib/hgl-ai")]
for directory in homes:
    for token in [".config/gh/hosts.yml", ".git-credentials", ".netrc", ".codex/auth.json",
                  ".claude/.credentials.json", ".gemini/oauth_creds.json",
                  ".config/agy", ".config/gcloud/application_default_credentials.json"]:
        try:
            if (directory / token).exists():
                sys.exit(1)
        except PermissionError:
            continue
for sock in ["/var/run/docker.sock", "/run/podman/podman.sock", "/run/docker.sock"]:
    if Path(sock).exists():
        sys.exit(1)
