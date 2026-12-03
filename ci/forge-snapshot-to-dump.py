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

OUT_DIR is built in a private work area beside it (`.NAME.fsd`, named for this exact output) and
swapped in only when complete: a failed run leaves an earlier dump as it was, and a run killed
mid-swap is put right by the next one (see docs/forge-import.md for the contract). OUT_DIR is
replaced only if it holds the mark this tool writes last (`.forge-snapshot-to-dump`), and never if
it overlaps the snapshot or its mirror in either direction. A dump made before the mark existed is
removed by hand first. The exporter's primary listings must all be there, and reviews.jsonl must
have a row for every pull request in pulls.json, or nothing is changed.

Taken from the operator's converter of 2026-12-03 (wip/operator-forge-import-tooling, 2e11d089),
the one that loaded the forge; changed only to check its arguments and inputs, and to name the
orphan comments' issue numbers."""
import datetime as dt, fcntl, json, os, shutil, subprocess, sys

try:
    import yaml
except ImportError:
    sys.exit("forge-snapshot-to-dump: PyYAML is needed (python3 -m pip install pyyaml)")

if len(sys.argv) != 5:
    sys.exit(__doc__.split("Usage: ")[1].split("\n")[0])
SRC, OUT, OWNER, REPO = sys.argv[1:5]

MARK = ".forge-snapshot-to-dump"  # present in a dump this tool finished; its content is checked
MARK_TOOL = "forge-snapshot-to-dump"
WORK_SUFFIX = ".fsd"  # the private work area of the output NAME is `.NAME.fsd`, beside it


def refuse(why):
    sys.exit(f"forge-snapshot-to-dump: {why}")


def marked(path):
    """True when `path` is a real directory holding this tool's mark."""
    mark = os.path.join(path, MARK)
    try:
        if os.path.islink(path) or os.path.islink(mark):
            return False
        with open(mark) as f:
            return json.load(f).get("tool") == MARK_TOOL
    except (OSError, ValueError, AttributeError):
        return False


def check_output():
    """Where the dump goes, decided before anything is created or removed.

    The output must be a new path, or the finished dump of an earlier run (it holds the mark this
    tool writes last); it must not be, hold or sit inside the snapshot or its mirror, in either
    direction, through links (the paths are resolved, so the snapshot need not exist yet).
    Returns the resolved path.
    """
    parent = os.path.realpath(os.path.dirname(os.path.abspath(OUT)) or ".")
    if not os.path.isdir(parent):
        refuse(f"the directory {parent} for {OUT} does not exist")
    if os.path.islink(OUT):
        refuse(f"{OUT} is a link; not replacing it")
    out = os.path.join(parent, os.path.basename(os.path.abspath(OUT)))
    base = os.path.basename(out)
    if base in ("", ".", ".."):
        refuse(f"{OUT} does not name a directory")
    if base.startswith(".") and base.endswith(WORK_SUFFIX):
        refuse(f"{OUT} has the name of a work area of this tool")
    for name, other in (("the snapshot", os.path.realpath(SRC)), ("its mirror", os.path.realpath(os.path.join(SRC, "git")))):
        if out == other or out.startswith(other + os.sep) or other.startswith(out + os.sep):
            refuse(f"{OUT} overlaps {name}; nothing was changed")
    if os.path.isdir(out) and not os.path.islink(out) and not os.listdir(out):
        return out  # an empty directory holds nothing to lose
    if os.path.lexists(out) and not marked(out):
        refuse(f"{OUT} exists and is not a finished dump of this tool (no {MARK}); not replacing it")
    return out


def work_area(out):
    parent, base = os.path.split(out)
    return os.path.join(parent, "." + base + WORK_SUFFIX)


WORK_ENTRIES = {"lock", "owner", "staging", "previous", "discard"}


def check_work(out):
    """The private work area of `out` is this tool's, for this output, and clear of the snapshot.

    Decided before anything in it is created, claimed, restored or removed. It must not be a link;
    its resolved path must not be, hold or sit inside the snapshot or its mirror (so a snapshot
    kept under `staging/` is never cleaned away); and an existing one must hold only the entries
    this tool makes, with an `owner` record naming this output (an area a killed run left with only
    its `lock` is claimed). Returns its path.
    """
    work = work_area(out)
    if os.path.islink(work):
        refuse(f"{work} is a link; not using it as a work area")
    if os.path.realpath(work) != work:
        refuse(f"{work} does not resolve to itself; not using it as a work area")
    for name, other in (("the snapshot", os.path.realpath(SRC)), ("its mirror", os.path.realpath(os.path.join(SRC, "git")))):
        if work == other or work.startswith(other + os.sep) or other.startswith(work + os.sep):
            refuse(f"the work area {work} overlaps {name}; nothing was changed")
    if os.path.lexists(work):
        if not os.path.isdir(work):
            refuse(f"{work} exists and is not a directory")
        entries = set(os.listdir(work))
        if entries - WORK_ENTRIES:
            refuse(f"{work} holds {sorted(entries - WORK_ENTRIES)[0]!r}, which this tool does not make; not using it")
        if entries - {"lock"}:
            try:
                with open(os.path.join(work, "owner")) as f:
                    owner = json.load(f)
                ok = owner.get("tool") == MARK_TOOL and owner.get("output") == out
            except (OSError, ValueError, AttributeError):
                ok = False
            if not ok:
                refuse(f"{work} is not this tool's work area for {OUT} (no matching owner record); not using it")
    return work


def discard_dir(work):
    """Delete the set-aside copy of a dump that a swap has replaced.

    It is renamed to `discard` first, in one step, before any of it is deleted: a mark inside it
    goes while the directory is emptied, so `previous` could no longer be told from a stranger's
    directory, but `discard` is only ever made from a verified `previous`, in a work area that is
    this tool's, and a later run deletes what remains of it.
    """
    path = os.path.join(work, "discard")
    if os.path.islink(path):
        os.unlink(path)
    elif os.path.lexists(path):
        shutil.rmtree(path)


def lock_and_recover(out):
    """One conversion of an output at a time, and the state an interrupted one left, put right.

    Everything a conversion sets aside lives in one private directory named for the exact output
    (`.NAME.fsd`, holding `lock`, `staging/` and `previous/`): no other path is ever matched, so a
    sibling output, even one named like `NAME.staging-x`, is never touched. Publication renames
    the old dump to `previous/` and the new one into place; a kill between the two leaves no dump
    at `out` and the last complete one in `previous/`. The contract: a reader that finds no dump
    but a marked `.NAME.fsd/previous` is looking at an interrupted swap, and the next run of this
    tool (any run, even one that then refuses or fails, and before it looks at the snapshot) puts
    that dump back first. Returns the lock's descriptor, to be kept open.
    """
    work = check_work(out)  # ownership and disjointness first: nothing below runs on a doubtful area
    os.makedirs(work, mode=0o700, exist_ok=True)
    fd = os.open(os.path.join(work, "lock"), os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        refuse(f"another conversion into {OUT} is running")
    check_work(out)  # again, now that the lock is held: what stands there is what is used
    if not os.path.lexists(os.path.join(work, "owner")):
        with open(os.path.join(work, "owner"), "w") as f:
            json.dump({"tool": MARK_TOOL, "output": out}, f)
    previous, staging = os.path.join(work, "previous"), os.path.join(work, "staging")
    discard_dir(work)  # the remains of a finished dump whose deletion a run was cut off in
    if os.path.lexists(previous):
        if os.path.islink(previous) or not marked(previous):
            refuse(f"{previous} is not a finished dump of this tool; not discarding it")
        if not os.path.lexists(out) or (os.path.isdir(out) and not os.path.islink(out) and not os.listdir(out)):
            if os.path.lexists(out):
                os.rmdir(out)  # empty: nothing to lose
            os.rename(previous, out)
            print(f"forge-snapshot-to-dump: put back the dump at {OUT} that an interrupted run had set aside", file=sys.stderr)
        elif marked(out):
            os.rename(previous, os.path.join(work, "discard"))  # left over after a swap that finished
            discard_dir(work)
    if os.path.lexists(staging):
        if os.path.islink(staging):
            os.unlink(staging)
        else:
            shutil.rmtree(staging, ignore_errors=True)
    return fd


OUT_REAL = check_output()
LOCK = lock_and_recover(OUT_REAL)  # checks the work area first (ownership, disjoint from the snapshot)
WORK = work_area(OUT_REAL)
if not os.path.isdir(os.path.join(SRC, "git")):
    refuse(f"{SRC} has no git/ mirror: not a snapshot directory")


class TS(str):
    pass


yaml.SafeDumper.add_representer(TS, lambda d, v: d.represent_scalar("tag:yaml.org,2002:timestamp", str(v)))


def ts(s):
    if not s:
        return None
    return TS(dt.datetime.fromisoformat(s.replace("Z", "+00:00")).astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))


def load(name, default, required=False):
    """A snapshot file. A primary listing (`required`) the exporter always writes, even for an
    empty repository, must be there: a missing one is an incomplete snapshot, not an empty list,
    and refusing happens before any output is touched. Supplements stay optional."""
    p = os.path.join(SRC, name)
    if not os.path.exists(p):
        if required:
            refuse(f"{SRC} has no {name}, which the exporter always writes: an incomplete snapshot; nothing was changed")
        return default
    try:
        with open(p) as f:
            if name.endswith(".jsonl"):
                return [json.loads(line) for line in f if line.strip()]
            return json.load(f)
    except ValueError as e:
        refuse(f"{name} is not valid JSON ({str(e)[:80]}); nothing was changed")


issues_rest = load("issues.json", [], True) + load("missing-issues.json", [])
pulls_rest = load("pulls.json", [], True)
gql = load("missing-issues-gql.json", [])
comments_rest = load("issue-comments.json", [], True) + load("missing-issue-comments.json", [])
review_comments = load("review-comments.json", [], True)
reviews_gql = load("reviews.jsonl", [], True)
# The exporter writes reviews.jsonl one row per visible pull request and stops at a failed page, so
# a stream that does not cover the primary listing is an interrupted export, not a repository with
# no reviews. With no pull request listed, an empty stream is right. Hidden pull requests (the
# GraphQL supplement) are not in the listing and need no row.
_covered = {r.get("number") for r in reviews_gql}
_lacking = sorted(p["number"] for p in pulls_rest if p["number"] not in _covered)
if _lacking:
    refuse(f"reviews.jsonl has no row for {len(_lacking)} of the {len(pulls_rest)} pull requests in pulls.json "
           f"(#{', #'.join(map(str, _lacking[:8]))}{', ...' if len(_lacking) > 8 else ''}): an interrupted export; nothing was changed")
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
short = []  # what is not consistent in the reviews' inputs, row by row: nothing is written if any
seen_rows = set()
claimed = {}  # review id -> the pull request whose row holds it: one parent per id across the dump
pending_ids = set()  # reviews not submitted yet: genuinely not imported
for r in reviews_gql:
    n = r["number"]
    if n in seen_rows:
        short.append(f"#{n} (two rows)")
    seen_rows.add(n)
    bulk = r["reviews"]["nodes"]
    nodes = bulk
    if n in full_reviews:  # more than the bulk query's 100
        nodes = [{"databaseId": x["id"], "author": {"login": (x.get("user") or {}).get("login")}, "state": x["state"],
                  "body": x.get("body"), "submittedAt": x.get("submitted_at"), "commit": {"oid": x.get("commit_id")}} for x in full_reviews[n]]
    # The bulk query takes the first 100 reviews of a pull request and declares the total. What is
    # written must be that set: every review has an id and appears once in its row and in the whole
    # dump, the full list (taken for a pull request of more than 100) holds every review the bulk
    # page had, and the distinct ids are exactly the declared total. Anything else is an incomplete
    # or inconsistent export, and must not replace a dump that has the reviews.
    declared = (r.get("reviews") or {}).get("totalCount")
    rids = [v.get("databaseId") for v in nodes]
    bids = [v.get("databaseId") for v in bulk]  # the bulk page on its own, before the full list replaces it
    ok = False
    if None in bids:
        short.append(f"#{n} (a review without an id on the bulk page)")
    elif len(set(bids)) != len(bids):
        # Checked before anything is indexed by id: a repeated id would let a later row overwrite the
        # submission evidence of an earlier one before the full list is compared with it.
        twice = sorted({i for i in bids if bids.count(i) > 1})[0]
        short.append(f"#{n} (review id {twice} appears more than once on the bulk page)")
    elif None in rids:
        short.append(f"#{n} (a review without an id)")
    elif len(set(rids)) != len(rids):
        again = sorted({i for i in rids if rids.count(i) > 1})[0]
        short.append(f"#{n} (review id {again} appears more than once)")
    elif n in full_reviews and not {v.get("databaseId") for v in bulk} <= set(rids):
        gone = len({v.get("databaseId") for v in bulk} - set(rids))
        short.append(f"#{n} (the full list lacks {gone} review(s) of the bulk page)")
    elif not isinstance(declared, int):
        short.append(f"#{n} (no totalCount)")
    elif len(rids) < declared:
        short.append(f"#{n} ({len(rids)} of {declared})")
    elif len(rids) > declared:
        short.append(f"#{n} ({len(rids)} reviews against a declared {declared}; take the snapshot again)")
    else:
        ok = True
    if ok and n in full_reviews:
        # Two sources describe the same reviews: they must agree on each one's state and on whether and
        # when it was submitted. A full list that calls a submitted review pending (or drops its time)
        # would silently drop the review and its inline comments.
        by_id = {v["databaseId"]: v for v in bulk}
        for v in nodes:
            b = by_id.get(v["databaseId"])
            if b is None:
                continue
            same = b.get("state") == v.get("state") and bool(b.get("submittedAt")) == bool(v.get("submittedAt"))
            if same and b.get("submittedAt"):
                try:
                    same = ts(b["submittedAt"]) == ts(v["submittedAt"])
                except ValueError:
                    same = False
            if not same:
                short.append(f"#{n} (review {v['databaseId']}: the bulk page says {b.get('state')} "
                             f"{'submitted' if b.get('submittedAt') else 'not submitted'}, the full list says {v.get('state')} "
                             f"{'submitted' if v.get('submittedAt') else 'not submitted'})")
                ok = False
    if not ok:
        continue
    for i in rids:
        if claimed.setdefault(i, n) != n:
            short.append(f"#{n} (review id {i} is also in #{claimed[i]})")
    for v in nodes:
        state = v.get("state")
        if state == "PENDING":
            if v.get("submittedAt"):
                short.append(f"#{n} (review {v['databaseId']} is PENDING but has a submission time)")
                continue
            pending_ids.add(v["databaseId"])  # not submitted: not part of the pull request's history
            continue
        if state not in STATE:
            short.append(f"#{n} (review {v['databaseId']} has the state {str(state)[:20]!r})")
            continue
        if not v.get("submittedAt"):
            short.append(f"#{n} (review {v['databaseId']} is {state} but has no submission time)")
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
                                          "state": STATE[state], "comments": rcs})

# Every inline comment names its review (and the pull request) in the primary listing: each must belong
# to a review that is written, to a pull request the snapshot lacks (reported as dropped), or to a review
# not yet submitted. One that names a review no row has, or another pull request's, is an inconsistent
# export; without this a comment whose review was lost would vanish with it.
pending_comments = 0
absent_comments = {}  # pull request number -> inline comments of a pull request the snapshot lacks
for rc in review_comments:
    rev = rc.get("pull_request_review_id")
    tail = (rc.get("pull_request_url") or "").rstrip("/").rsplit("/", 1)[-1]
    url_pr = int(tail) if tail.isdigit() else None
    parent = claimed.get(rev)
    if url_pr is not None and url_pr not in pulls and parent is None:
        absent_comments[url_pr] = absent_comments.get(url_pr, 0) + 1
    elif url_pr is not None and url_pr not in pulls and parent == url_pr:
        pass  # a review of a pull request the snapshot lacks: reported with its group below
    elif rev is None:
        short.append(f"inline comment {rc.get('id')} has no review id")
    elif parent is None:
        short.append(f"inline comment {rc.get('id')} names review {rev}, which no row has")
    elif url_pr is not None and url_pr != parent:
        short.append(f"inline comment {rc.get('id')} names review {rev} of #{parent} but pull request #{url_pr}")
    elif rev in pending_ids:
        pending_comments += 1

if short:
    refuse(f"the reviews are incomplete or inconsistent in {len(short)} place(s): "
           f"{'; '.join(short[:8])}{'; ...' if len(short) > 8 else ''}; see reviews-pr-N-full.json. Nothing was changed")

# ---- write: into the staging directory of OUT's private work area, published only when complete
STAGE = os.path.join(WORK, "staging")
os.makedirs(STAGE)


def dump(path, obj):
    with open(os.path.join(STAGE, path), "w") as f:
        yaml.safe_dump(obj, f, sort_keys=False, allow_unicode=True, width=1 << 20)


def publish():
    """Replace OUT by STAGE, keeping the previous dump until the replacement is in place."""
    check_output()  # again: what stands there now is what is replaced
    check_work(OUT_REAL)
    backup = None
    if os.path.isdir(OUT_REAL) and not os.path.islink(OUT_REAL) and not os.listdir(OUT_REAL):
        os.rmdir(OUT_REAL)  # an empty directory holds nothing to keep
    elif os.path.lexists(OUT_REAL):
        backup = os.path.join(WORK, "previous")
        if os.path.lexists(backup):
            refuse(f"{backup} already exists; not discarding it")  # recovery clears a finished one under the lock
        os.rename(OUT_REAL, backup)
    try:
        os.rename(STAGE, OUT_REAL)
    except BaseException:  # an interrupt too: put the old dump back (a kill is recovered by the next run)
        if backup:
            os.rename(backup, OUT_REAL)
        raise
    if backup:
        os.rename(backup, os.path.join(WORK, "discard"))  # recorded as being deleted: a cut-off run can finish it
        discard_dir(WORK)


try:
    os.makedirs(os.path.join(STAGE, "comments"))
    os.makedirs(os.path.join(STAGE, "reviews"))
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
    # Only what is written is counted; reviews of a pull request the snapshot lacks are dropped and
    # named, so the totals are the dump's.
    written_reviews = written_review_comments = 0
    dropped = {}
    for n, rs in reviews.items():
        if n in pulls:
            dump(f"reviews/{n}.yml", sorted(rs, key=lambda r: r["created_at"] or ""))
            written_reviews += len(rs)
            written_review_comments += sum(len(r["comments"]) for r in rs)
        else:
            dropped[n] = [len(rs), sum(len(r["comments"]) for r in rs)]
    shutil.copytree(os.path.join(SRC, "git"), os.path.join(STAGE, "git"), symlinks=True)
    # Forgejo stores each PR's patch; generate it from the mirror (base...head), empty when a commit is missing.
    os.makedirs(os.path.join(STAGE, "patches"))
    gitdir = os.path.join(STAGE, "git")
    nopatch = 0
    for n, pr in pulls.items():
        head, base = pr["head"]["sha"], pr["base"]["sha"] or pr["base"]["ref"]
        r = subprocess.run(["git", "--git-dir", gitdir, "diff", "--binary", f"{base}...{head}"], capture_output=True)
        if r.returncode != 0:
            nopatch += 1
        with open(os.path.join(STAGE, "patches", f"{n}.patch"), "wb") as f:
            f.write(r.stdout if r.returncode == 0 else b"")
        pr["patch_url"] = f"patches/{n}.patch"
    dump("pull_request.yml", [pulls[k] for k in sorted(pulls)])
    # The mark of ownership, written last: a directory without it is never replaced.
    with open(os.path.join(STAGE, MARK), "w") as f:
        json.dump({"tool": MARK_TOOL, "repo": REPO, "owner": OWNER}, f)
    publish()
except BaseException:
    shutil.rmtree(STAGE, ignore_errors=True)
    raise
print(json.dumps({"repo": REPO, "issues": len(issues), "pulls": len(pulls), "comments": len(comments) - orphans,
                  "orphan_comments": orphans, "orphan_issue_numbers": sorted(orphan_issues),
                  "reviews": written_reviews, "review_comments": written_review_comments,
                  "dropped_review_groups": {str(n): {"reviews": v[0], "review_comments": v[1]} for n, v in sorted(dropped.items())},
                  "pending_reviews": len(pending_ids), "pending_inline_comments": pending_comments,
                  "dropped_inline_comments": {str(n): c for n, c in sorted(absent_comments.items())},
                  "labels": len(labels), "milestones": len(milestones), "prs_without_patch": nopatch}))
