#!/usr/bin/env python3
"""Convert one repository of the slice 0 GitHub snapshot (hgl-ai#824) into Forgejo's repository dump format
(`forgejo dump-repo` / `forgejo restore-repo`): issue.yml, pull_request.yml, comments/<n>.yml, reviews/<n>.yml,
label.yml, milestone.yml, repo.yml and git/ (the mirror). It includes the issues GitHub's listings hide (fetched one
by one in the snapshot), keeps GitHub's numbers, authors' names and times.
Offline: it reads only the snapshot directory and the mirror in it, never GitHub. Needs PyYAML.
Prints one JSON line of counts; check the dump with ci/forge-dump-check.py. Load it with
`forgejo restore-repo --repo_dir OUT_DIR --owner_name OWNER --repo_name REPO
--units issues,labels,milestones,comments,pull_requests` (docs/forge-import.md).

Usage: forge-snapshot-to-dump.py SNAPSHOT_REPO_DIR OUT_DIR OWNER REPO

Taken from the operator's converter of 2026-12-03 (wip/operator-forge-import-tooling, 2e11d089),
the one that loaded the forge; changed only to check its arguments and inputs, and to name the
orphan comments' issue numbers."""
import datetime as dt, json, os, shutil, subprocess, sys

try:
    import yaml
except ImportError:
    sys.exit("forge-snapshot-to-dump: PyYAML is needed (python3 -m pip install pyyaml)")

if len(sys.argv) != 5:
    sys.exit(__doc__.split("Usage: ")[1].split("\n")[0])
SRC, OUT, OWNER, REPO = sys.argv[1:5]
if not os.path.isdir(os.path.join(SRC, "git")):
    sys.exit(f"forge-snapshot-to-dump: {SRC} has no git/ mirror: not a snapshot directory")


class TS(str):
    pass


yaml.SafeDumper.add_representer(TS, lambda d, v: d.represent_scalar("tag:yaml.org,2002:timestamp", str(v)))


def ts(s):
    if not s:
        return None
    return TS(dt.datetime.fromisoformat(s.replace("Z", "+00:00")).astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))


def load(name, default):
    p = os.path.join(SRC, name)
    if not os.path.exists(p):
        return default
    with open(p) as f:
        if name.endswith(".jsonl"):
            return [json.loads(line) for line in f if line.strip()]
        return json.load(f)


issues_rest = load("issues.json", []) + load("missing-issues.json", [])
pulls_rest = load("pulls.json", [])
gql = load("missing-issues-gql.json", [])
comments_rest = load("issue-comments.json", []) + load("missing-issue-comments.json", [])
review_comments = load("review-comments.json", [])
reviews_gql = load("reviews.jsonl", [])
full_reviews = {}
for fn in os.listdir(SRC):
    if fn.startswith("reviews-pr-") and fn.endswith("-full.json"):
        full_reviews[int(fn.split("-")[2])] = load(fn, [])

ids = {}  # login -> GitHub user id, from every REST record
for rec in issues_rest + pulls_rest + comments_rest + review_comments + sum(full_reviews.values(), []):
    u = rec.get("user") or {}
    if u.get("login"):
        ids[u["login"]] = u.get("id", 0)
ids.setdefault("hhenson-hgl-bot", 361992428)


def who(login):
    login = login or "ghost"
    return ids.get(login, 0), login


labels, milestones = {}, {}


def lab(ls):
    out = []
    for l in ls or []:
        d = {"name": l["name"], "color": (l.get("color") or "cccccc"), "description": l.get("description") or "", "exclusive": False}
        labels[l["name"]] = d
        out.append(d)
    return out


def ms(m):
    if not m:
        return ""
    milestones[m["title"]] = {"title": m["title"], "description": m.get("description") or "", "deadline": ts(m.get("due_on")),
                              "created": ts(m.get("created_at")), "updated": ts(m.get("updated_at")),
                              "closed": ts(m.get("closed_at")), "state": m.get("state", "open")}
    return m["title"]


# ---- issues (not PRs)
issues = {}
for i in issues_rest:
    if i.get("pull_request"):
        continue
    pid, pname = who((i.get("user") or {}).get("login"))
    issues[i["number"]] = {"number": i["number"], "poster_id": pid, "poster_name": pname, "poster_email": "",
                           "title": i["title"], "content": i.get("body") or "", "ref": "", "milestone": ms(i.get("milestone")),
                           "state": i["state"], "is_locked": bool(i.get("locked")), "created": ts(i["created_at"]),
                           "updated": ts(i.get("updated_at") or i["created_at"]), "closed": ts(i.get("closed_at")),
                           "labels": lab(i.get("labels")), "reactions": [], "assignees": [], "foreignindex": i["number"]}

# ---- pull requests
pulls = {}
for p in pulls_rest:
    pid, pname = who((p.get("user") or {}).get("login"))
    merged = bool(p.get("merged_at"))
    pulls[p["number"]] = {"number": p["number"], "title": p["title"], "poster_name": pname, "poster_id": pid, "poster_email": "",
                          "content": p.get("body") or "", "milestone": ms(p.get("milestone")), "state": p["state"],
                          "created": ts(p["created_at"]), "updated": ts(p.get("updated_at") or p["created_at"]),
                          "closed": ts(p.get("closed_at")), "labels": lab(p.get("labels")), "patch_url": "", "merged": merged,
                          "merged_time": ts(p.get("merged_at")), "merge_commit_sha": (p.get("merge_commit_sha") or "") if merged else "",
                          "head": {"clone_url": "", "ref": p["head"]["ref"], "sha": p["head"]["sha"], "repo_name": REPO, "owner_name": OWNER},
                          "base": {"clone_url": "", "ref": p["base"]["ref"], "sha": p["base"]["sha"], "repo_name": REPO, "owner_name": OWNER},
                          "assignees": [], "is_locked": bool(p.get("locked")), "reactions": [], "flow": 0,
                          "foreignindex": p["number"], "ensured_safe": True, "is_draft": bool(p.get("draft"))}

extra_comments = []
for g in gql:  # hidden records fetched one by one (GraphQL shape)
    n = g["number"]
    pid, pname = who((g.get("author") or {}).get("login"))
    for c in (g.get("comments") or {}).get("nodes") or []:
        extra_comments.append((n, c))
    if g["__typename"] == "Issue" and n not in issues:
        issues[n] = {"number": n, "poster_id": pid, "poster_name": pname, "poster_email": "", "title": g["title"],
                     "content": g.get("body") or "", "ref": "", "milestone": "", "state": g["state"].lower(), "is_locked": False,
                     "created": ts(g["createdAt"]), "updated": ts(g.get("closedAt") or g["createdAt"]), "closed": ts(g.get("closedAt")),
                     "labels": lab([{"name": l["name"]} for l in (g.get("labels") or {}).get("nodes") or []]),
                     "reactions": [], "assignees": [], "foreignindex": n}
    elif g["__typename"] == "PullRequest" and n not in pulls:
        merged = bool(g.get("mergedAt"))
        pulls[n] = {"number": n, "title": g["title"], "poster_name": pname, "poster_id": pid, "poster_email": "",
                    "content": g.get("body") or "", "milestone": "", "state": "closed" if g["state"] != "OPEN" else "open",
                    "created": ts(g["createdAt"]), "updated": ts(g.get("closedAt") or g["createdAt"]), "closed": ts(g.get("closedAt")),
                    "labels": [], "patch_url": "", "merged": merged, "merged_time": ts(g.get("mergedAt")), "merge_commit_sha": "",
                    "head": {"clone_url": "", "ref": g.get("headRefName") or "", "sha": g.get("headRefOid") or "", "repo_name": REPO, "owner_name": OWNER},
                    "base": {"clone_url": "", "ref": g.get("baseRefName") or "main", "sha": "", "repo_name": REPO, "owner_name": OWNER},
                    "assignees": [], "is_locked": False, "reactions": [], "flow": 0, "foreignindex": n, "ensured_safe": True, "is_draft": False}

# ---- conversation comments, deduplicated by GitHub id
comments = {}
for c in comments_rest:
    n = int(c["issue_url"].rsplit("/", 1)[1])
    pid, pname = who((c.get("user") or {}).get("login"))
    comments[c["id"]] = {"issue_index": n, "index": c["id"], "comment_type": "", "poster_id": pid, "poster_name": pname,
                         "poster_email": "", "created": ts(c["created_at"]), "updated": ts(c.get("updated_at") or c["created_at"]),
                         "content": c.get("body") or "", "reactions": []}
for n, c in extra_comments:
    if c.get("databaseId") in comments or not c.get("databaseId"):
        continue
    pid, pname = who((c.get("author") or {}).get("login"))
    comments[c["databaseId"]] = {"issue_index": n, "index": c["databaseId"], "comment_type": "", "poster_id": pid,
                                 "poster_name": pname, "poster_email": "", "created": ts(c["createdAt"]), "updated": ts(c["createdAt"]),
                                 "content": c.get("body") or "", "reactions": []}

# ---- reviews and their inline comments
by_review = {}
for rc in review_comments:
    by_review.setdefault(rc.get("pull_request_review_id"), []).append(rc)
STATE = {"APPROVED": "APPROVED", "CHANGES_REQUESTED": "CHANGES_REQUESTED", "COMMENTED": "COMMENTED", "DISMISSED": "COMMENTED"}
reviews = {}
for r in reviews_gql:
    n = r["number"]
    nodes = r["reviews"]["nodes"]
    if n in full_reviews:  # more than the bulk query's 100
        nodes = [{"databaseId": x["id"], "author": {"login": (x.get("user") or {}).get("login")}, "state": x["state"],
                  "body": x.get("body"), "submittedAt": x.get("submitted_at"), "commit": {"oid": x.get("commit_id")}} for x in full_reviews[n]]
    for v in nodes:
        if v.get("state") not in STATE or not v.get("submittedAt"):
            continue
        rid, rname = who((v.get("author") or {}).get("login"))
        rcs = []
        for rc in by_review.get(v["databaseId"], []):
            cid, cname = who((rc.get("user") or {}).get("login"))
            rcs.append({"id": rc["id"], "in_reply_to": rc.get("in_reply_to_id") or 0, "content": rc.get("body") or "",
                        "tree_path": rc.get("path") or "", "diff_hunk": rc.get("diff_hunk") or "",
                        "position": rc.get("position") or rc.get("original_position") or 0,
                        "line": rc.get("line") or rc.get("original_line") or 0,
                        "commit_id": rc.get("commit_id") or rc.get("original_commit_id") or "", "poster_id": cid,
                        "reactions": [], "created_at": ts(rc["created_at"]), "updated_at": ts(rc.get("updated_at") or rc["created_at"])})
        reviews.setdefault(n, []).append({"id": v["databaseId"], "issue_index": n, "reviewer_id": rid, "reviewer_name": rname,
                                          "official": False, "commit_id": (v.get("commit") or {}).get("oid") or "",
                                          "content": v.get("body") or "", "created_at": ts(v["submittedAt"]),
                                          "state": STATE[v["state"]], "comments": rcs})

# ---- write
if os.path.exists(OUT):
    # A run is repeatable: it replaces the dump an earlier run made, and nothing else. Anything
    # that is not such a dump, or holds or is the snapshot, is left alone.
    out, src = os.path.realpath(OUT), os.path.realpath(SRC)
    if not os.path.isfile(os.path.join(OUT, "repo.yml")) and os.listdir(OUT):
        sys.exit(f"forge-snapshot-to-dump: {OUT} exists and is not a dump this tool made (no repo.yml); not replacing it")
    if src == out or src.startswith(out + os.sep):
        sys.exit(f"forge-snapshot-to-dump: {OUT} is or holds the snapshot; not replacing it")
    shutil.rmtree(OUT)
os.makedirs(os.path.join(OUT, "comments"))
os.makedirs(os.path.join(OUT, "reviews"))


def dump(path, obj):
    with open(os.path.join(OUT, path), "w") as f:
        yaml.safe_dump(obj, f, sort_keys=False, allow_unicode=True, width=1 << 20)


dump("repo.yml", {"assets": False, "clone_addr": f"https://github.com/{OWNER}/{REPO}", "comments": True, "description": "",
                  "is_private": True, "issues": True, "labels": True, "milestones": True, "name": REPO,
                  "original_url": f"https://github.com/{OWNER}/{REPO}", "owner": OWNER, "pulls": True, "releases": False,
                  "service_type": 2, "website": "", "wiki": False})
dump("label.yml", sorted(labels.values(), key=lambda l: l["name"]))
dump("milestone.yml", list(milestones.values()))
dump("issue.yml", [issues[k] for k in sorted(issues)])
dump("pull_request.yml", [pulls[k] for k in sorted(pulls)])
per = {}
for c in comments.values():
    per.setdefault(c["issue_index"], []).append(c)
known = set(issues) | set(pulls)
orphans = 0
orphan_issues = []
for n, cs in per.items():
    if n not in known:
        orphans += len(cs)
        orphan_issues.append(n)
        continue
    dump(f"comments/{n}.yml", sorted(cs, key=lambda c: (c["created"] or "", c["index"])))
for n, rs in reviews.items():
    if n in pulls:
        dump(f"reviews/{n}.yml", sorted(rs, key=lambda r: r["created_at"] or ""))
shutil.copytree(os.path.join(SRC, "git"), os.path.join(OUT, "git"), symlinks=True)
# Forgejo stores each PR's patch; generate it from the mirror (base...head), empty when a commit is missing.
os.makedirs(os.path.join(OUT, "patches"))
gitdir = os.path.join(OUT, "git")
nopatch = 0
for n, pr in pulls.items():
    head, base = pr["head"]["sha"], pr["base"]["sha"] or pr["base"]["ref"]
    r = subprocess.run(["git", "--git-dir", gitdir, "diff", "--binary", f"{base}...{head}"], capture_output=True)
    if r.returncode != 0:
        nopatch += 1
    with open(os.path.join(OUT, "patches", f"{n}.patch"), "wb") as f:
        f.write(r.stdout if r.returncode == 0 else b"")
    pr["patch_url"] = f"patches/{n}.patch"
dump("pull_request.yml", [pulls[k] for k in sorted(pulls)])
print(json.dumps({"repo": REPO, "issues": len(issues), "pulls": len(pulls), "comments": len(comments) - orphans,
                  "orphan_comments": orphans, "orphan_issue_numbers": sorted(orphan_issues), "reviews": sum(len(v) for v in reviews.values()),
                  "review_comments": sum(len(r["comments"]) for v in reviews.values() for r in v),
                  "labels": len(labels), "milestones": len(milestones), "prs_without_patch": nopatch}))
