#!/usr/bin/env python3
"""The Forgejo points of design §12.11 (hgl-ai#827), measured on a scratch forge.

Starts its own Forgejo (the `forgejo` binary, SQLite in WAL as the install profile sets it,
a free loopback port, a scratch directory) and answers four questions, one JSON line each:

  resolved   can a review comment's resolved state be read, and set, by the API?
  counter    can the issue counter be raised by a supported means, and is a number reused
             after a delete?
  openid     does the forge take an OpenID Connect source by discovery URL, and does its
             sign-in page offer it?  (The console side is read from the source: see the doc.)
  rate       how many API writes a second, and how many fail, at 1, 4 and 16 writers.

Each line has `probe`, `result` and `evidence`. `verified`: the point was shown by what ran;
`failed`: it was shown not to hold, or the probe broke (then `evidence` is its error);
`unverified`: part of it was shown and the rest could not be (the evidence says which part).
The last line, `summary`, repeats each probe's result. Nothing here is assumed. Scope: one scratch forge on
this host, loopback, no TLS; it says nothing about the fleet's own forge or its disk.

    python3 -I ci/forge-api-spike.py DIR [--forgejo BIN] [--seconds 5] [--writers 1,4,16]

DIR must not exist. Exit 0 once the probes ran, whatever they found (`--strict`: 1 when one
is `failed`); 3 with no `forgejo` binary. Nothing outside it is written. The pull-request, review and
issue probes call only the API; `resolved` also signs in as a browser would, because the
forge's web page is the only place a conversation is resolved.
"""

import argparse
import base64
import http.cookiejar
import http.server
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

# The address of the disposable forge and of the stub provider this script starts: its own loopback,
# never a deployment host.
LOOPBACK = "127.0.0.1"
PASSWORD = "scratch-Password-0"
ADMIN = "spike"


class Forge:
    def __init__(self, binary, root):
        self.bin = binary
        self.root = os.path.abspath(root)
        self.ini = os.path.join(self.root, "app.ini")
        s = socket.socket()
        s.bind((LOOPBACK, 0))
        self.port = s.getsockname()[1]
        s.close()
        self.url = f"http://{LOOPBACK}:{self.port}"
        self.proc = None
        self.token = None

    def run(self, *args):
        cmd = [self.bin, "--config", self.ini, "--work-path", self.root, *args]
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=300, cwd=self.root)
        if out.returncode != 0:
            raise RuntimeError(f"forgejo {' '.join(args[:3])}: {out.stderr.strip()[-400:]}")
        return out.stdout.strip()

    def secret(self, kind):
        return self.run("generate", "secret", kind)

    def setup(self):
        os.makedirs(self.root)
        open(self.ini, "w").write(
            f"""APP_NAME = spike
RUN_MODE = prod
WORK_PATH = {self.root}
[server]
PROTOCOL = http
HTTP_ADDR = {LOOPBACK}
HTTP_PORT = {self.port}
ROOT_URL = {self.url}/
DISABLE_SSH = true
OFFLINE_MODE = true
LFS_START_SERVER = false
APP_DATA_PATH = {self.root}/data
[database]
DB_TYPE = sqlite3
PATH = {self.root}/data/forge.db
SQLITE_JOURNAL_MODE = WAL
SQLITE_TIMEOUT = 30000
[repository]
ROOT = {self.root}/repos
DEFAULT_BRANCH = main
[security]
INSTALL_LOCK = true
SECRET_KEY = {self.secret("SECRET_KEY")}
INTERNAL_TOKEN = {self.secret("INTERNAL_TOKEN")}
[oauth2]
JWT_SECRET = {self.secret("JWT_SECRET")}
[service]
DISABLE_REGISTRATION = true
ENABLE_NOTIFY_MAIL = false
[mailer]
ENABLED = false
[actions]
ENABLED = false
[quota]
ENABLED = false
[session]
PROVIDER = file
[log]
MODE = console
LEVEL = warn
"""
        )
        self.run("migrate")
        self.run(
            "admin", "user", "create", "--admin", "--username", ADMIN,
            "--email", f"{ADMIN}@users.invalid", "--password", PASSWORD,
            "--must-change-password=false",
        )
        self.token = self.run(
            "admin", "user", "generate-access-token", "--username", ADMIN,
            "--token-name", "spike", "--scopes", "all", "--raw",
        )
        self.proc = subprocess.Popen(
            [self.bin, "--config", self.ini, "--work-path", self.root, "web"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=self.root,
        )
        end = time.monotonic() + 90
        while True:
            try:
                socket.create_connection((LOOPBACK, self.port), timeout=1).close()
                return
            except OSError:
                if time.monotonic() > end or self.proc.poll() is not None:
                    raise RuntimeError("the forge did not start")
                time.sleep(0.25)

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def api(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(
            f"{self.url}/api/v1{path}", data=data, method=method,
            headers={"Authorization": f"token {self.token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                raw = r.read()
                return r.status, (json.loads(raw) if raw else None)
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                return e.code, json.loads(raw)
            except ValueError:
                return e.code, raw.decode("utf-8", "replace")[:200]


def must(reply, *ok):
    status, body = reply
    if status not in ok:
        raise RuntimeError(f"HTTP {status}: {str(body)[:200]}")
    return body


def make_pull(f, repo):
    """A repository with one pull request carrying one inline review comment."""
    must(f.api("POST", "/user/repos", {"name": repo, "auto_init": True, "default_branch": "main"}), 201)
    must(f.api("POST", f"/repos/{ADMIN}/{repo}/branches",
               {"new_branch_name": "topic", "old_branch_name": "main"}), 201)
    must(f.api("POST", f"/repos/{ADMIN}/{repo}/contents/a.txt", {
        "branch": "topic", "message": "a",
        "content": base64.b64encode(b"one\ntwo\n").decode()}), 201)
    pr = must(f.api("POST", f"/repos/{ADMIN}/{repo}/pulls",
                    {"head": "topic", "base": "main", "title": "t"}), 201)
    n = pr["number"]
    review = must(f.api("POST", f"/repos/{ADMIN}/{repo}/pulls/{n}/reviews", {
        "event": "COMMENT", "body": "r", "commit_id": pr["head"]["sha"],
        "comments": [{"path": "a.txt", "body": "inline", "new_position": 1}]}), 200)
    comments = must(f.api("GET", f"/repos/{ADMIN}/{repo}/pulls/{n}/reviews/{review['id']}/comments"), 200)
    return n, review["id"], comments[0]


def probe_resolved(f):
    n, rid, c = make_pull(f, "resolved")
    ev = {"read": "resolver" in c, "resolver_before": c.get("resolver")}
    swagger = json.load(urllib.request.urlopen(f"{f.url}/swagger.v1.json"))
    ev["swagger_paths_naming_resolve"] = [p for p in swagger["paths"] if "resol" in p.lower()]
    base = f"/repos/{ADMIN}/resolved"
    tries = {}
    for method, path, body in [
        ("PATCH", f"{base}/pulls/{n}/reviews/{rid}/comments/{c['id']}", {"resolved": True}),
        ("POST", f"{base}/pulls/comments/{c['id']}/resolve", {}),
        ("POST", f"{base}/pulls/{n}/reviews/{rid}/comments/{c['id']}/resolve", {}),
        ("PATCH", f"{base}/issues/comments/{c['id']}", {"resolved": True}),
    ]:
        status, answer = f.api(method, path, body)
        tries[f"{method} {path}"] = {"status": status, "answer": str(answer)[:100]}
    ev["api_write_attempts"] = tries
    # A write counts only when an attempt succeeded (2xx) and the state is then seen to have
    # changed. A 404 or 405 is no such path; a 422 is a path that rejected this body (the generic
    # comment edit, which has no resolved field): neither is a resolve operation.
    state = must(f.api("GET", f"{base}/pulls/{n}/reviews/{rid}/comments"), 200)[0]
    ev["resolver_after_api_attempts"] = (state.get("resolver") or {}).get("login")
    ev["api_set_shown"] = (any(200 <= t["status"] < 300 for t in tries.values())
                           and ev["resolver_after_api_attempts"] is not None)
    # The web route, signed in as a browser. Forgejo may carry no CSRF token in its pages (this
    # release's login page named none); the request then relies on the Origin it is sent with.
    jar = http.cookiejar.CookieJar()
    op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))

    def csrf(page):
        for pattern in (r'name="_csrf"[^>]*?value="([^"]+)"', r'value="([^"]+)"[^>]*?name="_csrf"',
                        r'name="_csrf"[^>]*?content="([^"]+)"', r'csrfToken["\']?\s*[:=]\s*["\']([^"\']+)'):
            m = re.search(pattern, page)
            if m:
                return m.group(1)
        for cookie in jar:
            if cookie.name in ("_csrf", "csrf_token"):
                return urllib.parse.unquote(cookie.value).split("&")[0]
        return None

    def post(url, fields, page):
        token = csrf(page)
        if token:
            fields = {"_csrf": token, **fields}
        req = urllib.request.Request(
            url, urllib.parse.urlencode(fields).encode(), method="POST",
            headers={"Origin": f.url, "Referer": f.url + "/", "Sec-Fetch-Site": "same-origin"})
        try:
            with op.open(req, timeout=30) as r:
                return r.status, r.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode("utf-8", "replace")

    try:
        page = op.open(f"{f.url}/user/login", timeout=30).read().decode()
        ev["login_page_has_csrf_token"] = csrf(page) is not None
        status, _ = post(f"{f.url}/user/login", {"user_name": ADMIN, "password": PASSWORD}, page)
        home = op.open(f"{f.url}/", timeout=30).read().decode()
        ev["signed_in"] = "/user/logout" in home or "user/logout" in home.lower()
        pull_page = op.open(f"{f.url}/{ADMIN}/resolved/pulls/{n}/files", timeout=30).read().decode()
        status, answer = post(f"{f.url}/{ADMIN}/resolved/issues/resolve_conversation",
                              {"origin": "diff", "action": "Resolve", "comment_id": c["id"]}, pull_page)
        ev["web_resolve_status"] = status
        ev["web_resolve_answer"] = answer[:100]
        after = must(f.api("GET", f"{base}/pulls/{n}/reviews/{rid}/comments"), 200)[0]
        ev["resolver_after_web"] = (after.get("resolver") or {}).get("login")
    except Exception as e:  # the web page is not a stable interface: say what stopped, keep the rest
        ev["web_step_error"] = f"{type(e).__name__}: {str(e)[:300]}"
    # verified: the state was changed by an operation that succeeded and the API then showed it;
    # that is shown for the browser route when `resolver_after_web` names the user, and for the API
    # only when `api_set_shown`. Anything less stays unverified: the field exists, nothing more.
    if ev.get("resolver_after_web") == ADMIN or ev["api_set_shown"]:
        return "verified", ev
    return ("unverified" if ev["read"] else "failed"), ev


def probe_counter(f):
    user = ADMIN
    must(f.api("POST", "/user/repos", {"name": "counter", "auto_init": True}), 201)
    nums = [must(f.api("POST", f"/repos/{user}/counter/issues", {"title": f"i{i}"}), 201)["number"]
            for i in range(3)]
    deleted = must(f.api("DELETE", f"/repos/{user}/counter/issues/{nums[-1]}"), 204)
    after = must(f.api("POST", f"/repos/{user}/counter/issues", {"title": "after"}), 201)["number"]
    ev = {"created": nums, "deleted": nums[-1], "next_after_delete": after,
          "number_reused_after_delete": after == nums[-1]}
    # A dump with a high number, loaded by the supported command (the converter's target).
    # The dump is the converter's shape (docs/forge-import.md): repo.yml, issue.yml and a bare
    # mirror in git/. `restore-repo` makes the repository, so none is made first.
    dump = os.path.join(f.root, "dump")
    os.makedirs(dump)
    env = {"PATH": os.environ.get("PATH", ""), "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull,
           "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@users.invalid",
           "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@users.invalid"}
    work = os.path.join(f.root, "dump-work")
    for args, cwd in ((["init", "-q", "-b", "main", work], None),
                      (["commit", "-q", "--allow-empty", "-m", "first"], work),
                      (["clone", "-q", "--bare", work, os.path.join(dump, "git")], None)):
        subprocess.run(["git", *args], cwd=cwd, env=env, check=True, capture_output=True)
    with open(os.path.join(dump, "repo.yml"), "w") as out:
        out.write(f"name: restored\nowner: {user}\ndescription: ''\nis_private: true\nissues: true\n"
                  "labels: true\nmilestones: true\ncomments: true\npulls: true\nreleases: false\n"
                  "wiki: false\nassets: false\nservice_type: 2\nwebsite: ''\n")
    with open(os.path.join(dump, "issue.yml"), "w") as out:
        out.write("- number: 500\n  foreignindex: 500\n  poster_id: 0\n  poster_name: ghost\n"
                  "  poster_email: ''\n  title: placeholder\n  content: from a dump\n  ref: ''\n  milestone: ''\n"
                  "  state: closed\n  is_locked: false\n  created: 2026-01-01T00:00:00Z\n"
                  "  updated: 2026-01-01T00:00:00Z\n  closed: 2026-01-01T00:00:00Z\n"
                  "  labels: []\n  reactions: []\n  assignees: []\n")
    for name in ("label.yml", "milestone.yml", "pull_request.yml"):
        with open(os.path.join(dump, name), "w") as out:
            out.write("[]\n")
    # The converter marks a finished dump with this file (ci/forge-snapshot-to-dump.py); the
    # restore below shows whether the forge's restore ignores it, as the dump's other files go.
    with open(os.path.join(dump, ".forge-snapshot-to-dump"), "w") as out:
        out.write('{"tool": "forge-snapshot-to-dump"}')
    for d in ("comments", "reviews"):
        os.makedirs(os.path.join(dump, d))
    restore = ["restore-repo", "--repo_dir", dump, "--owner_name", user, "--repo_name", "restored",
               "--units", "issues,labels,milestones,comments,pull_requests"]
    try:
        f.run(*restore)
        ev["restore_repo"] = "ok"
    except RuntimeError as e:
        ev["restore_repo"] = str(e)[-300:]
        try:  # name the flags this release has, so a mismatch is read from the log
            ev["restore_repo_help"] = f.run("restore-repo", "--help")[:600]
        except RuntimeError as h:
            ev["restore_repo_help"] = str(h)[-200:]
    status, body = f.api("POST", f"/repos/{user}/restored/issues", {"title": "next"})
    ev["next_after_restore_of_500"] = body.get("number") if status == 201 else f"HTTP {status}"
    ev["raised_by_restore"] = status == 201 and body["number"] > 500
    ok = (not ev["number_reused_after_delete"]) and ev["raised_by_restore"]
    return ("verified" if ok else "failed"), ev


def probe_openid(f):
    """The forge as a relying party of a provider that only answers its discovery document.

    The forge fetches the discovery URL when the source is added (an unreachable one is refused:
    seen on the first run), so a loopback stub serves one shaped as the console's would be. The
    flow is followed to the redirect to the provider's authorize endpoint and no further: a real
    sign-in needs a provider that issues an id_token, and the console has none.
    """

    class Stub(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            base = f"http://{LOOPBACK}:{self.server.server_port}"
            if self.path == "/console/.well-known/openid-configuration":
                body = json.dumps({
                    "issuer": f"{base}/console", "authorization_endpoint": f"{base}/console/authorize",
                    "token_endpoint": f"{base}/console/token", "jwks_uri": f"{base}/console/keys",
                    "userinfo_endpoint": f"{base}/console/userinfo", "response_types_supported": ["code"],
                    "subject_types_supported": ["public"], "id_token_signing_alg_values_supported": ["RS256"],
                    "scopes_supported": ["openid", "email", "profile"]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
            else:
                body = b"{}"
                self.send_response(404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer((LOOPBACK, 0), Stub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    ev = {}
    try:
        base = f"http://{LOOPBACK}:{server.server_port}/console"
        try:
            f.run("admin", "auth", "add-oauth", "--name", "console", "--provider", "openidConnect",
                  "--key", "spike", "--secret", "spike",
                  "--auto-discover-url", f"{base}/.well-known/openid-configuration")
            ev["source_added"] = True
        except RuntimeError as e:
            ev["source_added"] = False
            ev["add_error"] = str(e)[-250:]
        ev["auth_list"] = f.run("admin", "auth", "list")[:300]
        page = urllib.request.urlopen(f"{f.url}/user/login", timeout=30).read().decode()
        ev["login_page_offers_source"] = "oauth2/console" in page

        class NoRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(self, *args, **kwargs):
                return None

        try:
            urllib.request.build_opener(NoRedirect).open(f"{f.url}/user/oauth2/console", timeout=30)
            ev["redirect_to_provider"] = "no redirect"
        except urllib.error.HTTPError as e:
            location = e.headers.get("Location", "")
            ev["redirect_status"] = e.code
            ev["redirect_to_provider"] = location.startswith(f"{base}/authorize")
            query = urllib.parse.parse_qs(urllib.parse.urlparse(location).query)
            ev["redirect_params"] = sorted(query)  # names only: state, nonce, PKCE and so on
    finally:
        server.shutdown()
    ev["forge_side"] = "verified" if ev.get("redirect_to_provider") is True else "not shown"
    ev["console_side"] = ("absent: the console is a relying party only and has no discovery, authorize, "
                          "token or key endpoint (docs/owner.md; crates/console routes)")
    # No id_token is issued, so no sign-in is completed: the point stays unverified.
    return "unverified", ev


def rate_ok(cases, need_per_second):
    """The verdict: every case had no failed request or worker, every worker wrote at least once
    (an aggregate can hide a worker that never ran), and the rate clears the need a hundredfold."""
    return all(c["errors"] == 0 and not c["failed_workers"] and len(c["writes_per_worker"]) == c["writers"]
               and all(n > 0 for n in c["writes_per_worker"]) and c["per_second"] > 100 * need_per_second
               for c in cases)


def probe_rate(f, seconds, writers, clock=time.monotonic):
    user = ADMIN
    must(f.api("POST", "/user/repos", {"name": "rate", "auto_init": True}), 201)
    issue = must(f.api("POST", f"/repos/{user}/rate/issues", {"title": "t"}), 201)["number"]
    cases = []
    for w in writers:
        lat, codes, failed = [], {}, []
        per_worker = [0] * w
        lock = threading.Lock()
        window = {}

        def open_window():
            # Runs once, when every worker is ready: the interval starts for all of them together.
            window["start"] = clock()
            window["end"] = window["start"] + seconds

        gate = threading.Barrier(w, action=open_window)

        def work(i):
            # A worker that cannot make its request (a lost connection, a timeout) is recorded
            # and fails the case: Thread.join would not carry its exception back. Each worker
            # makes at least one write, whatever the schedule gave the others.
            try:
                gate.wait(timeout=60)
                first = True
                while first or clock() < window["end"]:
                    first = False
                    t0 = clock()
                    status, _ = f.api("POST", f"/repos/{user}/rate/issues/{issue}/comments", {"body": "c" * 400})
                    dt = clock() - t0
                    with lock:
                        lat.append(dt)
                        per_worker[i] += 1
                        codes[status] = codes.get(status, 0) + 1
            except Exception as e:
                with lock:
                    failed.append(f"{type(e).__name__}: {str(e)[:120]}")

        ts = [threading.Thread(target=work, args=(i,)) for i in range(w)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        wall = max(clock() - window.get("start", clock()), 1e-9)
        lat.sort()
        errors = sum(n for s, n in codes.items() if s != 201)
        case = {"writers": w, "writes": len(lat), "writes_per_worker": per_worker,
                "per_second": round(len(lat) / wall, 1), "errors": errors, "failed_workers": failed, "status": codes}
        if lat:
            case["p50_ms"] = round(lat[len(lat) // 2] * 1000, 1)
            case["p99_ms"] = round(lat[min(len(lat) - 1, int(len(lat) * 0.99))] * 1000, 1)
        cases.append(case)
    # The fleet's volume: about 80 pull requests and several hundred comments a day. A case counts
    # only if every worker made a write, no request failed, and the rate clears the need.
    need_per_second = 1000 / 86400
    ok = rate_ok(cases, need_per_second)
    return ("verified" if ok else "failed"), {
        "cases": cases, "fleet_volume_per_second": round(need_per_second, 4),
        "scope": "loopback, scratch SQLite WAL on this host's disk, the API's own writes"}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--forgejo", default=shutil.which("forgejo"))
    ap.add_argument("--seconds", type=float, default=5)
    ap.add_argument("--writers", default="1,4,16")
    ap.add_argument("--strict", action="store_true", help="exit 1 when a probe's result is failed")
    a = ap.parse_args()
    if not a.forgejo:
        print(json.dumps({"probe": "all", "result": "unverified", "evidence": "no forgejo binary"}))
        return 3
    f = Forge(a.forgejo, a.dir)
    f.setup()
    worst = 0
    results = {}
    try:
        for name, fn in [
            ("resolved", lambda: probe_resolved(f)),
            ("counter", lambda: probe_counter(f)),
            ("openid", lambda: probe_openid(f)),
            ("rate", lambda: probe_rate(f, a.seconds, [int(x) for x in a.writers.split(",")])),
        ]:
            try:
                result, ev = fn()
            except Exception as e:  # a probe that breaks is a finding, not a crash
                result, ev = "failed", f"{type(e).__name__}: {e}"
            if result == "failed":
                worst = 1
            results[name] = result
            print(json.dumps({"probe": name, "result": result, "evidence": ev}), flush=True)
        version = f.api("GET", "/version")[1]
    finally:
        f.stop()
    # One last line, so a step that exits 0 still shows each probe's outcome at a glance.
    print(json.dumps({"probe": "summary", "results": results, "forge_version": version}), flush=True)
    # A `failed` probe is a finding the forge gave, not a broken run: only --strict turns it
    # into an exit status. A forge that did not start, or no binary, never gets here.
    return worst if a.strict else 0


if __name__ == "__main__":
    sys.exit(main())
