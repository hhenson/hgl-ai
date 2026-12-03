"""The snapshot converter on a synthetic snapshot (fixtures, not the real archive).

A tiny snapshot in the shape of slice 0's (hgl-ai#824): REST listings, GraphQL records of the
issues the listings hide, reviews by GraphQL, and a git mirror. The converter makes the dump;
the dump check reads it back. Needs PyYAML and git: a builder without PyYAML fails this test
rather than skipping it, so a green run always means the converter ran.

    python3 -I -B -m unittest discover -s ci -p test_forge_snapshot_to_dump.py
"""

import contextlib
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("check", os.path.join(HERE, "forge-dump-check.py"))
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

GIT_ENV = {
    "PATH": os.environ.get("PATH", ""),
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_SYSTEM": os.devnull,
    "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@users.invalid",
    "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@users.invalid",
}


def git(*args, cwd=None):
    out = subprocess.run(["git", *args], cwd=cwd, env=GIT_ENV, capture_output=True, text=True)
    assert out.returncode == 0, out.stderr
    return out.stdout.strip()


def user(login, uid):
    return {"login": login, "id": uid}


BULLETS = "Findings:\n- id: 5\n- note: not an entry\n\nA second paragraph.\n"


def snapshot(root):
    """Write a snapshot of repository `r` under root and return (dir, base sha, head sha)."""
    work = os.path.join(root, "work")
    os.makedirs(work)
    git("init", "-q", "-b", "main", cwd=work)
    with open(os.path.join(work, "a.txt"), "w") as f:
        f.write("one\n")
    git("add", "a.txt", cwd=work)
    git("commit", "-q", "-m", "a", cwd=work)
    base = git("rev-parse", "HEAD", cwd=work)
    git("checkout", "-q", "-b", "topic", cwd=work)
    with open(os.path.join(work, "a.txt"), "a") as f:
        f.write("two\n")
    git("commit", "-q", "-am", "b", cwd=work)
    head = git("rev-parse", "HEAD", cwd=work)
    src = os.path.join(root, "snap")
    os.makedirs(src)
    git("clone", "-q", "--mirror", work, os.path.join(src, "git"))

    def put(name, value):
        with open(os.path.join(src, name), "w") as f:
            if name.endswith(".jsonl"):
                f.write("".join(json.dumps(v) + "\n" for v in value))
            else:
                json.dump(value, f)

    t = "2026-11-01T10:00:00Z"
    issue = lambda n, **kw: {"number": n, "title": f"issue {n}", "body": BULLETS, "state": "closed",
                             "locked": False, "created_at": t, "updated_at": t, "closed_at": t,
                             "user": user("alice", 7), "labels": [{"name": "ready", "color": "00ff00"}],
                             "milestone": None, **kw}
    put("issues.json", [issue(1), issue(2, pull_request={"url": "x"}), issue(3, state="open", closed_at=None)])
    put("pulls.json", [{"number": 2, "title": "a change", "body": BULLETS, "state": "closed", "created_at": t,
                        "updated_at": t, "closed_at": t, "merged_at": t, "merge_commit_sha": head,
                        "user": user("alice", 7), "labels": [], "milestone": None, "locked": False,
                        "draft": False, "head": {"ref": "topic", "sha": head}, "base": {"ref": "main", "sha": base}}])
    gql_comment = {"databaseId": 900, "author": {"login": "bob"}, "body": "hidden", "createdAt": t}
    put("missing-issues-gql.json", [
        {"__typename": "Issue", "number": 4, "title": "hidden", "body": "b", "state": "CLOSED", "createdAt": t,
         "closedAt": t, "author": {"login": "bob"}, "labels": {"nodes": [{"name": "blocked"}]},
         "comments": {"totalCount": 2, "nodes": [gql_comment, {**gql_comment, "databaseId": 10}]}},
        {"__typename": "PullRequest", "number": 6, "title": "hidden pr", "body": "b", "state": "MERGED",
         "createdAt": t, "closedAt": t, "mergedAt": t, "author": {"login": "bob"}, "headRefName": "topic",
         "headRefOid": head, "baseRefName": "main", "comments": {"totalCount": 0, "nodes": []}}])

    def comment(cid, n, body):
        return {"id": cid, "issue_url": f"https://api.example/repos/o/r/issues/{n}", "user": user("alice", 7),
                "body": body, "created_at": t, "updated_at": t}

    # Comment 12 belongs to issue 9, which the snapshot does not have: an orphan.
    put("issue-comments.json", [comment(10, 1, "one"), comment(11, 1, BULLETS), comment(12, 9, "orphan")])
    rc = lambda cid, body: {"id": cid, "pull_request_review_id": 50, "user": user("carol", 8), "body": body,
                            "path": "a.txt", "diff_hunk": "@@ -1 +1,2 @@\n-    gone\n- id: 4\n+two",
                            "pull_request_url": "https://api.example/repos/o/r/pulls/2",
                            "position": 1, "line": 2, "commit_id": head, "created_at": t, "updated_at": t}
    put("review-comments.json", [rc(100, BULLETS), rc(101, "x: y\n  - z\n")])
    review = lambda rid, state: {"databaseId": rid, "author": {"login": "carol"}, "state": state, "body": BULLETS,
                                 "submittedAt": t, "commit": {"oid": head}}
    put("reviews.jsonl", [{"number": 2, "reviews": {"totalCount": 2,
                                                    "nodes": [review(50, "COMMENTED"), review(51, "APPROVED")]}}])
    return src


def check_main(argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = check.main(argv)
    return code, json.loads(out.getvalue())


class Converter(unittest.TestCase):
    def convert(self, root):
        src = snapshot(root)
        out = os.path.join(root, "dump")
        run = subprocess.run([sys.executable, os.path.join(HERE, "forge-snapshot-to-dump.py"), src, out,
                              "owner", "r"], capture_output=True, text=True, env={**os.environ, **GIT_ENV})
        self.assertEqual(run.returncode, 0, run.stderr)
        return out, json.loads(run.stdout.strip().splitlines()[-1])

    def test_numbers_counts_and_the_orphan_survive_and_the_check_agrees(self):
        with tempfile.TemporaryDirectory() as root:
            out, summary = self.convert(root)
            self.assertEqual((summary["issues"], summary["pulls"]), (3, 2))
            # 10 is on #1 and listed again for hidden #4 by GraphQL: one comment, not two.
            self.assertEqual(summary["comments"], 3)
            self.assertEqual((summary["orphan_comments"], summary["orphan_issue_numbers"]), (1, [9]))
            self.assertEqual((summary["reviews"], summary["review_comments"]), (2, 2))
            exp = os.path.join(root, "expect.json")
            with open(exp, "w") as f:
                json.dump({"issues": 3, "pull_requests": 2, "comments": 3, "reviews": 2,
                           "review_comments": 2, "max_number": 6, "missing_numbers": 1,
                           "orphan_comments": 0, "_gap": "comment 12 is on issue 9, not in the snapshot"}, f)
            code, result = check_main([out, "--expect", exp])
            self.assertEqual(code, 0, result)
            self.assertEqual(result["missing_numbers"], [5])
            self.assertEqual(check.review_files(out), {"2.yml": [2, 2]})

    def test_a_wrong_expectation_fails_and_the_patch_comes_from_the_mirror(self):
        with tempfile.TemporaryDirectory() as root:
            out, summary = self.convert(root)
            self.assertEqual(summary["prs_without_patch"], 0)
            with open(os.path.join(out, "patches", "2.patch")) as f:
                self.assertIn("+two", f.read())
            exp = os.path.join(root, "expect.json")
            with open(exp, "w") as f:
                json.dump({"comments": 4}, f)
            code, result = check_main([out, "--expect", exp])
            self.assertEqual(code, 1)
            self.assertIn("comments: the dump has 3, expected 4", result["problems"])

    def run_converter(self, src, out):
        return subprocess.run([sys.executable, os.path.join(HERE, "forge-snapshot-to-dump.py"), src, out,
                               "owner", "r"], capture_output=True, text=True, env={**os.environ, **GIT_ENV})

    def test_a_directory_that_merely_has_a_repo_yml_is_not_replaced(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            keep = os.path.join(root, "someone-elses-project")
            os.makedirs(keep)
            for name in ("repo.yml", "mine.txt"):
                with open(os.path.join(keep, name), "w") as f:
                    f.write("not a dump of this tool")
            run = self.run_converter(src, keep)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("not a finished dump of this tool", run.stderr)
            self.assertEqual(sorted(os.listdir(keep)), ["mine.txt", "repo.yml"])

    def test_an_output_that_overlaps_the_snapshot_or_its_mirror_changes_nothing(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            link = os.path.join(root, "link")
            os.symlink(src, link)
            before = sorted(os.listdir(src))
            for out in (root,                                  # holds the snapshot
                        src,                                    # is the snapshot
                        os.path.join(src, "new-inside"),        # a new path inside the snapshot
                        os.path.join(src, "git"),               # is the mirror
                        os.path.join(src, "git", "new-inside"), # inside the mirror
                        link):                                  # a link to the snapshot
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, out)
                self.assertTrue(os.path.isdir(os.path.join(src, "git")), out)
                self.assertEqual(sorted(os.listdir(src)), before, out)
            self.assertFalse(os.path.exists(os.path.join(src, "new-inside")))

    def test_a_second_run_replaces_the_first_and_leaves_nothing_beside_it(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            for _ in range(2):
                run = self.run_converter(src, out)
                self.assertEqual(run.returncode, 0, run.stderr)
            self.assertTrue(os.path.isfile(os.path.join(out, ".forge-snapshot-to-dump")))
            self.assertEqual(sorted(n for n in os.listdir(root) if n.startswith("dump")), ["dump"])

    def test_a_failed_run_keeps_the_last_complete_dump(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            with open(os.path.join(out, "issue.yml")) as f:
                first = f.read()
            head = os.path.join(src, "git", "HEAD")
            os.chmod(head, 0)  # the mirror copy fails part way
            try:
                run = self.run_converter(src, out)
            finally:
                os.chmod(head, 0o644)
            self.assertNotEqual(run.returncode, 0)
            with open(os.path.join(out, "issue.yml")) as f:
                self.assertEqual(f.read(), first)
            self.assertTrue(os.path.isfile(os.path.join(out, "git", "HEAD")))
            self.assertTrue(os.path.isfile(os.path.join(out, "patches", "2.patch")))
            self.assertEqual(sorted(n for n in os.listdir(root) if n.startswith("dump")), ["dump"])
            code, result = check_main([out])
            self.assertEqual(code, 0, result)

    def test_reviews_of_a_pull_request_the_snapshot_lacks_are_reported_not_counted(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            t = "2026-11-01T10:00:00Z"
            with open(os.path.join(src, "reviews.jsonl"), "a") as f:
                node = lambda rid, state: {"databaseId": rid, "author": {"login": "carol"}, "state": state,
                                           "body": "b", "submittedAt": t, "commit": {"oid": "0" * 40}}
                f.write(json.dumps({"number": 99, "reviews": {"totalCount": 2, "nodes": [
                    node(70, "COMMENTED"), node(71, "APPROVED")]}}) + "\n")
            with open(os.path.join(src, "review-comments.json")) as f:
                rcs = json.load(f)
            rcs.append({**rcs[0], "id": 102, "pull_request_review_id": 70,
                        "pull_request_url": "https://api.example/repos/o/r/pulls/99"})
            with open(os.path.join(src, "review-comments.json"), "w") as f:
                json.dump(rcs, f)
            out = os.path.join(root, "dump")
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual((summary["reviews"], summary["review_comments"]), (2, 2))
            self.assertEqual(summary["dropped_review_groups"], {"99": {"reviews": 2, "review_comments": 1}})
            self.assertFalse(os.path.exists(os.path.join(out, "reviews", "99.yml")))
            code, result = check_main([out])
            self.assertEqual((result["counts"]["reviews"], result["counts"]["review_comments"]), (2, 2))

    def siblings(self, root):
        return sorted(n for n in os.listdir(root) if n.startswith("dump"))

    def test_an_incomplete_or_malformed_snapshot_does_not_replace_a_complete_dump(self):
        for gone in ("issues.json", "pulls.json", "issue-comments.json", "review-comments.json", "reviews.jsonl"):
            with tempfile.TemporaryDirectory() as root:
                src = snapshot(root)
                out = os.path.join(root, "dump")
                self.assertEqual(self.run_converter(src, out).returncode, 0)
                with open(os.path.join(out, "issue.yml")) as f:
                    first = f.read()
                os.rename(os.path.join(src, gone), os.path.join(root, "moved-aside"))
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, gone)
                self.assertIn(f"no {gone}", run.stderr)
                with open(os.path.join(out, "issue.yml")) as f:
                    self.assertEqual(f.read(), first, gone)
                self.assertEqual(self.siblings(root), ["dump"], gone)
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            with open(os.path.join(src, "issues.json"), "r+") as f:
                text = f.read()
                f.seek(0)
                f.truncate()
                f.write(text[: len(text) // 2])  # cut part way
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("issues.json is not valid JSON", run.stderr)
            self.assertEqual(self.siblings(root), ["dump"])

    def test_an_optional_supplement_may_be_absent(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            # The fixture has no missing-issues.json or missing-issue-comments.json already; the
            # GraphQL supplement of hidden issues is taken away too.
            os.remove(os.path.join(src, "missing-issues-gql.json"))
            run = self.run_converter(src, os.path.join(root, "dump"))
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(json.loads(run.stdout.strip().splitlines()[-1])["issues"], 2)

    def interrupt_swap(self, root, name="dump"):
        """Leave the state a kill between the two renames leaves: no dump at the path, the last
        complete one set aside in the output's private work area, a half-built staging directory."""
        work = os.path.join(root, f".{name}.fsd")
        os.makedirs(work, exist_ok=True)
        with open(os.path.join(work, "owner"), "w") as f:
            json.dump({"tool": "forge-snapshot-to-dump", "output": os.path.join(os.path.realpath(root), name)}, f)
        os.rename(os.path.join(root, name), os.path.join(work, "previous"))
        os.makedirs(os.path.join(work, "staging", "comments"))
        return work

    def test_an_interrupted_swap_is_put_right_by_the_next_run(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            with open(os.path.join(out, "issue.yml")) as f:
                first = f.read()
            work = self.interrupt_swap(root)
            # A run that then fails (an incomplete snapshot) still puts the dump back first.
            os.rename(os.path.join(src, "issues.json"), os.path.join(root, "moved-aside"))
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("put back the dump", run.stderr)
            with open(os.path.join(out, "issue.yml")) as f:
                self.assertEqual(f.read(), first)
            self.assertFalse(os.path.exists(os.path.join(work, "previous")))
            self.assertFalse(os.path.exists(os.path.join(work, "staging")))
            # And a run that succeeds leaves no leftover of the interruption.
            os.rename(os.path.join(root, "moved-aside"), os.path.join(src, "issues.json"))
            self.interrupt_swap(root)
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            self.assertEqual(sorted(os.listdir(work)), ["lock", "owner"])
            code, result = check_main([out])
            self.assertEqual(code, 0, result)

    def test_the_interrupted_dump_is_put_back_even_when_the_source_mirror_is_unavailable(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            with open(os.path.join(out, "issue.yml")) as f:
                first = f.read()
            self.interrupt_swap(root)
            shutil.rmtree(os.path.join(src, "git"))
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("not a snapshot directory", run.stderr)
            with open(os.path.join(out, "issue.yml")) as f:
                self.assertEqual(f.read(), first)
            # No snapshot directory at all: the dump is still put back.
            self.interrupt_swap(root)
            run = self.run_converter(os.path.join(root, "no-such-snapshot"), out)
            self.assertNotEqual(run.returncode, 0)
            self.assertTrue(os.path.isfile(os.path.join(out, "issue.yml")))

    def test_recovery_never_touches_another_output_even_one_named_like_a_leftover(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            names = ("alpha", "alpha.staging-api", "alpha.previous-1", "alpha.fsd")
            for name in names:
                self.assertEqual(self.run_converter(src, os.path.join(root, name)).returncode, 0, name)
            before = {n: self.tree(os.path.join(root, n)) for n in names}
            # alpha is interrupted and then converted again; the others are published dumps of
            # their own, with the same generic mark.
            self.interrupt_swap(root, "alpha")
            self.assertEqual(self.run_converter(src, os.path.join(root, "alpha")).returncode, 0)
            for name in names:
                self.assertEqual(self.tree(os.path.join(root, name)), before[name], name)
            # And an output with the name of a work area is refused.
            run = self.run_converter(src, os.path.join(root, ".alpha.fsd"))
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("work area", run.stderr)

    def tree(self, path):
        found = {}
        for dirpath, _, files in os.walk(path):
            for name in files:
                full = os.path.join(dirpath, name)
                with open(full, "rb") as f:
                    found[os.path.relpath(full, path)] = f.read()
        return found

    def test_two_conversions_into_one_output_are_refused(self):
        import fcntl
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            os.makedirs(os.path.join(root, ".dump.fsd"))
            fd = os.open(os.path.join(root, ".dump.fsd", "lock"), os.O_CREAT | os.O_RDWR)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                run = self.run_converter(src, out)
            finally:
                os.close(fd)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("another conversion", run.stderr)
            self.assertFalse(os.path.exists(out))

    def test_two_outputs_do_not_contend(self):
        import fcntl
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            os.makedirs(os.path.join(root, ".dump.fsd"))
            fd = os.open(os.path.join(root, ".dump.fsd", "lock"), os.O_CREAT | os.O_RDWR)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                run = self.run_converter(src, os.path.join(root, "other"))
            finally:
                os.close(fd)
            self.assertEqual(run.returncode, 0, run.stderr)

    def test_an_emptied_review_stream_does_not_replace_a_dump_that_has_reviews(self):
        # The exporter creates reviews.jsonl before its first request and stops at a failed page:
        # an empty stream beside a listed pull request is an interrupted export.
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            before = self.tree(out)
            with open(os.path.join(src, "reviews.jsonl"), "w"):
                pass
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("reviews.jsonl has no row for 1 of the 1 pull requests", run.stderr)
            self.assertEqual(self.tree(out), before)
            # A stream that stops part way is refused the same: PR #2 is listed, its row is missing.
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps({"number": 77, "reviews": {"totalCount": 0, "nodes": []}}) + "\n")
            self.assertNotEqual(self.run_converter(src, out).returncode, 0)
            self.assertEqual(self.tree(out), before)

    def test_a_snapshot_with_no_pull_requests_may_have_an_empty_review_stream(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            for name, value in (("pulls.json", "[]"), ("review-comments.json", "[]"), ("reviews.jsonl", "")):
                with open(os.path.join(src, name), "w") as f:
                    f.write(value)
            out = os.path.join(root, "dump")
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual((summary["reviews"], summary["review_comments"]), (0, 0))
            code, result = check_main([out])
            self.assertEqual(code, 0, result)

    def test_a_pull_request_with_no_reviews_needs_only_its_row(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps({"number": 2, "reviews": {"totalCount": 0, "nodes": []}}) + "\n")
            with open(os.path.join(src, "review-comments.json"), "w") as f:
                f.write("[]")
            run = self.run_converter(src, os.path.join(root, "dump"))
            self.assertEqual(run.returncode, 0, run.stderr)

    def many_reviews(self, src, total, nodes, full=None):
        """Pull request #2 with `nodes` reviews in its row, declaring `total`, and optionally the
        full list (REST shape) the exporter's second pass takes for a pull request of more than 100."""
        t = "2026-11-01T10:00:00Z"
        row = {"number": 2, "reviews": {"totalCount": total, "nodes": [
            {"databaseId": 1000 + i, "author": {"login": "carol"}, "state": "COMMENTED", "body": f"r{i}",
             "submittedAt": t, "commit": {"oid": "0" * 40}} for i in range(nodes)]}}
        with open(os.path.join(src, "reviews.jsonl"), "w") as f:
            f.write(json.dumps(row) + "\n")
        with open(os.path.join(src, "review-comments.json"), "w") as f:
            f.write("[]")
        path = os.path.join(src, "reviews-pr-2-full.json")
        if os.path.exists(path):
            os.remove(path)
        if full is not None:
            with open(path, "w") as f:
                json.dump([{"id": 1000 + i, "user": {"login": "carol"}, "state": "COMMENTED", "body": f"r{i}",
                            "submitted_at": t, "commit_id": "0" * 40} for i in range(full)], f)

    def test_a_pull_request_with_more_reviews_than_the_bulk_page_needs_its_full_list(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(json.loads(run.stdout.strip().splitlines()[-1])["reviews"], 101)
            before = self.tree(out)
            # The full list not taken: 100 of 101 would silently replace the 101.
            self.many_reviews(src, 101, 100)
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("#2 (100 of 101)", run.stderr)
            self.assertEqual(self.tree(out), before)
            # The full list cut off.
            self.many_reviews(src, 101, 100, full=100)
            self.assertNotEqual(self.run_converter(src, out).returncode, 0)
            self.assertEqual(self.tree(out), before)
            # A row with no declared total cannot be checked.
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps({"number": 2, "reviews": {"nodes": []}}) + "\n")
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("no totalCount", run.stderr)
            self.assertEqual(self.tree(out), before)

    def owner_record(self, root, name="dump"):
        return json.dumps({"tool": "forge-snapshot-to-dump", "output": os.path.join(os.path.realpath(root), name)})

    def test_a_work_directory_that_is_not_this_tools_is_not_used_or_cleaned(self):
        for setup in ("unrelated file", "staging without an owner", "owner of another output",
                      "unmarked previous", "a link"):
            with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as elsewhere:
                src = snapshot(root)
                out = os.path.join(root, "dump")
                work = os.path.join(root, ".dump.fsd")
                if setup == "a link":
                    os.symlink(elsewhere, work)
                    with open(os.path.join(elsewhere, "keep.txt"), "w") as f:
                        f.write("k")
                else:
                    os.makedirs(work)
                    if setup == "unrelated file":
                        with open(os.path.join(work, "x.txt"), "w") as f:
                            f.write("x")
                    elif setup == "staging without an owner":
                        os.makedirs(os.path.join(work, "staging"))
                        with open(os.path.join(work, "staging", "keep.txt"), "w") as f:
                            f.write("k")
                    else:
                        with open(os.path.join(work, "owner"), "w") as f:
                            f.write(self.owner_record(root, "other" if setup == "owner of another output" else "dump"))
                        os.makedirs(os.path.join(work, "previous" if setup == "unmarked previous" else "staging"))
                        with open(os.path.join(work, "previous" if setup == "unmarked previous" else "staging", "keep.txt"), "w") as f:
                            f.write("k")
                before = self.tree(work)
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, setup)
                after = self.tree(work)
                after.pop("lock", None)  # the tool's own lock file may have been made before the refusal
                self.assertEqual(after, before, setup)
                self.assertFalse(os.path.exists(out), setup)

    def test_a_snapshot_kept_inside_the_work_area_is_never_cleaned_away(self):
        with tempfile.TemporaryDirectory() as root:
            snap_root = os.path.join(root, "x")
            os.makedirs(snap_root)
            src = snapshot(snap_root)
            work = os.path.join(root, ".dump.fsd")
            os.makedirs(os.path.join(work, "staging"))
            with open(os.path.join(work, "owner"), "w") as f:
                f.write(self.owner_record(root))
            os.rename(src, os.path.join(work, "staging", "snap"))
            moved = os.path.join(work, "staging", "snap")
            before = self.tree(moved)
            run = self.run_converter(moved, os.path.join(root, "dump"))
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("overlaps the snapshot", run.stderr)
            self.assertEqual(self.tree(moved), before)

    def test_a_work_area_a_killed_run_left_with_only_its_lock_is_claimed(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            os.makedirs(os.path.join(root, ".dump.fsd"))
            with open(os.path.join(root, ".dump.fsd", "lock"), "w"):
                pass
            run = self.run_converter(src, os.path.join(root, "dump"))
            self.assertEqual(run.returncode, 0, run.stderr)

    def test_an_empty_output_directory_is_filled_and_leaves_no_set_aside_copy(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            os.makedirs(out)
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertTrue(os.path.isfile(os.path.join(out, "issue.yml")))
            self.assertEqual(sorted(os.listdir(os.path.join(root, ".dump.fsd"))), ["lock", "owner"])

    def test_the_full_review_list_must_hold_every_bulk_review_once(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            before = self.tree(out)
            full_path = os.path.join(src, "reviews-pr-2-full.json")
            with open(full_path) as f:
                good = json.load(f)
            # A different id in place of one the bulk page has: still 101 distinct, a known review lost.
            swapped = [dict(x) for x in good]
            swapped[5]["id"] = 5000
            # The right 101 with one appended again: 102 entries, one id twice.
            doubled = good + [dict(good[7])]
            # Two entries for one review in place of the 101st.
            twice = good[:100] + [dict(good[3])]
            # A bulk page that itself repeats a review (no full list).
            for label, content, why in (("substituted", swapped, "lacks 1 review(s) of the bulk page"),
                                        ("duplicate appended", doubled, "appears more than once"),
                                        ("duplicate in place", twice, "appears more than once")):
                with open(full_path, "w") as f:
                    json.dump(content, f)
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, label)
                self.assertIn(why, run.stderr, label)
                self.assertEqual(self.tree(out), before, label)
            with open(full_path, "w") as f:
                json.dump(good, f)
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            # No full list, the bulk page repeating one review.
            os.remove(full_path)
            self.many_reviews(src, 3, 3)
            with open(os.path.join(src, "reviews.jsonl")) as f:
                row = json.loads(f.read())
            row["reviews"]["nodes"][2]["databaseId"] = row["reviews"]["nodes"][1]["databaseId"]
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps(row) + "\n")
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("appears more than once", run.stderr)

    def test_a_pull_request_listed_in_two_review_rows_is_refused(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            with open(os.path.join(src, "reviews.jsonl")) as f:
                line = f.read()
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(line + line)
            run = self.run_converter(src, os.path.join(root, "dump"))
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("#2 (two rows)", run.stderr)

    def test_a_deletion_of_the_set_aside_dump_that_was_cut_off_is_finished_by_the_next_run(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            work = os.path.join(root, ".dump.fsd")
            before = self.tree(out)
            # The state after the swap and a deletion cut off part way: the set-aside copy was
            # renamed to `discard` first, then emptied of its files, its mark among them.
            os.makedirs(os.path.join(work, "discard", "comments"))
            with open(os.path.join(work, "discard", "issue.yml"), "w") as f:
                f.write("- number: 1\n")
            for _ in range(2):  # and every retry, not only the first
                run = self.run_converter(src, out)
                self.assertEqual(run.returncode, 0, run.stderr)
                self.assertFalse(os.path.exists(os.path.join(work, "discard")))
            self.assertEqual(sorted(os.listdir(work)), ["lock", "owner"])
            self.assertEqual(self.tree(out), before)

    def test_an_unmarked_previous_is_still_protected_when_a_discard_is_pending(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            work = os.path.join(root, ".dump.fsd")
            os.makedirs(os.path.join(work, "discard"))
            os.makedirs(os.path.join(work, "previous"))
            with open(os.path.join(work, "previous", "theirs.txt"), "w") as f:
                f.write("not ours")
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("not a finished dump", run.stderr)
            self.assertTrue(os.path.isfile(os.path.join(work, "previous", "theirs.txt")))

    def test_the_converters_repository_metadata_passes_the_check_for_awkward_names(self):
        # PyYAML quotes what would otherwise read as something else; the check must read all of it.
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            for i, repo in enumerate(("null", "true", "1.5", "a: b", "x #y", "[z]", "-", "yes", "it's", "a\"b")):
                out = os.path.join(root, f"dump{i}")
                run = subprocess.run([sys.executable, os.path.join(HERE, "forge-snapshot-to-dump.py"), src, out,
                                      "owner", repo], capture_output=True, text=True, env={**os.environ, **GIT_ENV})
                self.assertEqual(run.returncode, 0, (repo, run.stderr))
                code, result = check_main([out])
                self.assertEqual(code, 0, (repo, result))

    def set_inline_comments(self, src, entries):
        """Replace the inline-comment listing: entries of (id, review id, pull request number or None)."""
        t = "2026-11-01T10:00:00Z"
        template = {"user": user("carol", 8), "body": "c", "path": "a.txt", "diff_hunk": "@@ -1 +1,2 @@", "position": 1,
                    "line": 2, "commit_id": "0" * 40, "created_at": t, "updated_at": t}
        listing = []
        for cid, review, pr in entries:
            c = {**template, "id": cid, "pull_request_review_id": review}
            if pr is None:
                c.pop("pull_request_url", None)
            else:
                c["pull_request_url"] = f"https://api.example/repos/o/r/pulls/{pr}"
            listing.append(c)
        with open(os.path.join(src, "review-comments.json"), "w") as f:
            json.dump(listing, f)

    def test_an_inline_comment_whose_review_was_lost_is_not_dropped_silently(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.set_inline_comments(src, [(500, 1100, 2), (501, 1100, 2)])
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual((summary["reviews"], summary["review_comments"]), (101, 2))
            before = self.tree(out)
            # The 101st review's id replaced in the full list only: both comments still name the old one.
            full_path = os.path.join(src, "reviews-pr-2-full.json")
            with open(full_path) as f:
                full = json.load(f)
            full[100]["id"] = 9999
            with open(full_path, "w") as f:
                json.dump(full, f)
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("inline comment 500 names review 1100, which no row has", run.stderr)
            self.assertEqual(self.tree(out), before)

    def test_inline_comments_must_name_a_review_and_its_own_pull_request(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            for entries, why in (([(500, None, 2)], "has no review id"),
                                 ([(500, 4242, 2)], "names review 4242, which no row has"),
                                 ([(500, 50, 7)], "names review 50 of #2 but pull request #7")):
                self.set_inline_comments(src, entries)
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, why)
                self.assertIn(why, run.stderr)
                self.assertFalse(os.path.exists(out), why)
            # Comments of a pull request the snapshot lacks altogether are reported, not refused.
            self.set_inline_comments(src, [(500, 50, 2), (501, 8888, 41), (502, 8889, 41)])
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual(summary["dropped_inline_comments"], {"41": 2})
            self.assertEqual(summary["review_comments"], 1)

    def test_a_submitted_review_without_its_time_is_refused_and_a_pending_one_is_not_imported(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.set_inline_comments(src, [(500, 1100, 2), (501, 1100, 2)])
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            before = self.tree(out)
            full_path = os.path.join(src, "reviews-pr-2-full.json")
            with open(full_path) as f:
                good = json.load(f)
            # Submitted, but no submission time: an incomplete record, not a pending review.
            broken = json.loads(json.dumps(good))
            broken[100]["submitted_at"] = None
            with open(full_path, "w") as f:
                json.dump(broken, f)
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("review 1100 is COMMENTED but has no submission time", run.stderr)
            self.assertEqual(self.tree(out), before)
            # A state the importer does not know.
            odd = json.loads(json.dumps(good))
            odd[100]["state"] = "WEIRD"
            with open(full_path, "w") as f:
                json.dump(odd, f)
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("review 1100 has the state 'WEIRD'", run.stderr)
            # Genuinely pending: not imported, with its inline comments, and said so.
            pending = json.loads(json.dumps(good))
            pending[100]["state"] = "PENDING"
            pending[100]["submitted_at"] = None
            with open(full_path, "w") as f:
                json.dump(pending, f)
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual((summary["reviews"], summary["review_comments"]), (100, 0))
            self.assertEqual((summary["pending_reviews"], summary["pending_inline_comments"]), (1, 2))
            code, result = check_main([out])
            self.assertEqual((code, result["counts"]["reviews"]), (0, 100))

    def test_the_review_set_matches_the_declared_count_and_one_parent_per_review_id(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            before = self.tree(out)
            # 102 distinct ids against a declared 101.
            self.many_reviews(src, 101, 100, full=102)
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("#2 (102 reviews against a declared 101", run.stderr)
            self.assertEqual(self.tree(out), before)
            # One review id claimed by two existing pull requests.
            self.many_reviews(src, 3, 3)
            with open(os.path.join(src, "pulls.json")) as f:
                pulls = json.load(f)
            with open(os.path.join(src, "pulls.json"), "w") as f:
                json.dump(pulls + [{**pulls[0], "number": 8}], f)
            with open(os.path.join(src, "reviews.jsonl")) as f:
                row = json.loads(f.read())
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps(row) + "\n" + json.dumps({**row, "number": 8}) + "\n")
            run = self.run_converter(src, out)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("review id 1000 is also in #2", run.stderr)
            self.assertEqual(self.tree(out), before)

    def test_the_bulk_page_and_the_full_list_must_agree_on_each_reviews_submission(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.set_inline_comments(src, [(500, 1000, 2)])
            run = self.run_converter(src, out)
            self.assertEqual(run.returncode, 0, run.stderr)
            summary = json.loads(run.stdout.strip().splitlines()[-1])
            self.assertEqual((summary["reviews"], summary["review_comments"]), (101, 1))
            before = self.tree(out)
            full_path = os.path.join(src, "reviews-pr-2-full.json")
            with open(full_path) as f:
                good = json.load(f)
            for label, change in (("pending in the full list", {"state": "PENDING", "submitted_at": None}),
                                  ("pending with its time kept", {"state": "PENDING"}),
                                  ("its time dropped", {"submitted_at": None}),
                                  ("another state", {"state": "APPROVED"}),
                                  ("another time", {"submitted_at": "2026-11-02T10:00:00Z"})):
                changed = json.loads(json.dumps(good))
                changed[0].update(change)
                with open(full_path, "w") as f:
                    json.dump(changed, f)
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, label)
                self.assertIn("review 1000:", run.stderr, label)
                self.assertEqual(self.tree(out), before, label)
            # The same review in both, the same way: fine.
            with open(full_path, "w") as f:
                json.dump(good, f)
            self.assertEqual(self.run_converter(src, out).returncode, 0)

    def test_a_pending_review_with_a_submission_time_is_refused(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            self.many_reviews(src, 3, 3)
            with open(os.path.join(src, "reviews.jsonl")) as f:
                row = json.loads(f.read())
            row["reviews"]["nodes"][1]["state"] = "PENDING"  # its submittedAt is still set
            with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                f.write(json.dumps(row) + "\n")
            run = self.run_converter(src, os.path.join(root, "dump"))
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("is PENDING but has a submission time", run.stderr)

    def test_a_repeated_review_id_on_the_bulk_page_is_refused_before_it_is_indexed(self):
        with tempfile.TemporaryDirectory() as root:
            src = snapshot(root)
            out = os.path.join(root, "dump")
            self.many_reviews(src, 101, 100, full=101)
            self.set_inline_comments(src, [(500, 1000, 2)])
            self.assertEqual(self.run_converter(src, out).returncode, 0)
            before = self.tree(out)
            full_path = os.path.join(src, "reviews-pr-2-full.json")
            with open(os.path.join(src, "reviews.jsonl")) as f:
                row = json.loads(f.read())
            good_nodes = row["reviews"]["nodes"]
            # Two bulk entries with one id and contradictory submission evidence, while the full list
            # (matching the later one) calls the review pending: the later row must not overwrite the
            # earlier one before the comparison, so the repeat itself is refused.
            for label, edit in (("contradictory", lambda nodes: nodes[1].update(
                                    {"databaseId": nodes[0]["databaseId"], "state": "PENDING", "submittedAt": None})),
                                ("identical", lambda nodes: nodes[1].update({"databaseId": nodes[0]["databaseId"]}))):
                nodes = json.loads(json.dumps(good_nodes))
                edit(nodes)
                with open(os.path.join(src, "reviews.jsonl"), "w") as f:
                    f.write(json.dumps({**row, "reviews": {**row["reviews"], "nodes": nodes}}) + "\n")
                with open(full_path) as f:
                    full = json.load(f)
                if label == "contradictory":
                    full[0].update({"state": "PENDING", "submitted_at": None})
                    with open(full_path, "w") as f:
                        json.dump(full, f)
                run = self.run_converter(src, out)
                self.assertNotEqual(run.returncode, 0, label)
                self.assertIn("review id 1000 appears more than once on the bulk page", run.stderr, label)
                self.assertEqual(self.tree(out), before, label)

    def test_a_directory_that_is_not_a_snapshot_is_refused(self):
        with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory() as elsewhere:
            run = subprocess.run([sys.executable, os.path.join(HERE, "forge-snapshot-to-dump.py"), root,
                                  os.path.join(elsewhere, "o"), "owner", "r"], capture_output=True, text=True)
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("not a snapshot directory", run.stderr)


if __name__ == "__main__":
    unittest.main()
