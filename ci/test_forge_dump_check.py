"""Tests of ci/forge-dump-check.py on synthetic dumps (fixtures, not the real archive).

    python3 -I -m unittest discover -s ci -p 'test_forge_dump_check.py'
"""

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("check", os.path.join(HERE, "forge-dump-check.py"))
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

ISSUES = """- number: 1
  poster_name: a
  title: first
  content: |
    A list in the body:
    - not a label
    - not a comment
  state: closed
  labels:
    - name: p1
    - name: ready
- number: 2
  title: "quoted: with a colon"
  content: ""
  labels: []
- number: 5
  title: after a gap
  labels:
  - name: old-style indent
"""
PULLS = """- number: 3
  title: a change
  merged: true
"""
COMMENTS_1 = """- issue_index: 1
  content: |
    - a bullet that is body text
- issue_index: 1
  content: two
"""
COMMENTS_9 = """- issue_index: 9
  content: orphan
"""
REVIEWS_3 = """- id: 10
  issue_index: 3
  state: COMMENT
  comments:
    - id: 100
      content: |
        - bullet
    - id: 101
      content: x
- id: 11
  issue_index: 3
  state: APPROVED
  comments: []
"""


def write(root, name, text):
    path = os.path.join(root, name)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def dump(files):
    d = tempfile.TemporaryDirectory()
    for name, text in files.items():
        write(d.name, name, text)
    return d


def run(argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = check.main(argv)
    return code, json.loads(out.getvalue())


GOOD = {"issue.yml": ISSUES, "pull_request.yml": PULLS, "comments/1.yml": COMMENTS_1,
        "reviews/3.yml": REVIEWS_3}


class Scanner(unittest.TestCase):
    def test_bullets_in_a_block_scalar_are_not_entries(self):
        with dump(GOOD) as d:
            items = check.scan(os.path.join(d, "issue.yml"))
            self.assertEqual([it["number"] for it in items], ["1", "2", "5"])
            self.assertEqual(items[0]["#n:labels"], 2)
            self.assertEqual(items[1]["#n:labels"], 0)
            self.assertEqual(items[2]["#n:labels"], 1)  # the older indent

    def test_a_quoted_colon_stays_in_the_value(self):
        with dump(GOOD) as d:
            self.assertEqual(check.scan(os.path.join(d, "issue.yml"))[1]["title"], "quoted: with a colon")


# Review comments whose text looks like entries: a wrapped double-quoted scalar continued at
# the entries' own indent, a single-quoted one, a block scalar of a diff, and a review body
# with bullets that are map-like. Two real entries follow; the file holds 2 reviews and 4
# inline comments.
TRICKY_REVIEWS = """- id: 20
  issue_index: 3
  state: COMMENT
  content: "wrapped text, then
    - id: 99
    a bullet that is not an entry"
  comments:
    - id: 200
      content: "a long comment that the encoder wrapped
    - id: 98
      and went on"
      diff_hunk: |
        @@ -1,2 +1,2 @@
        - id: 97
        -    removed code
    - id: 201
      content: 'single quoted, wrapped
    - id: 96
      done'
- id: 21
  issue_index: 3
  content: |
    Findings:
    - id: 95
    - note: 94
  comments:
  - id: 202
    content: older indent
  - id: 203
    content: "x"
"""


class Reviews(unittest.TestCase):
    def test_text_that_looks_like_entries_is_not_counted(self):
        files = {**GOOD, "reviews/3.yml": TRICKY_REVIEWS}
        with dump(files) as d:
            code, out = run([d])
            self.assertEqual(code, 0, out)
            self.assertEqual(out["counts"]["reviews"], 2)
            self.assertEqual(out["counts"]["review_comments"], 4)
            code, _ = run([d, "--per-file"])
            self.assertEqual(code, 0)

    def test_per_file_and_lines_name_what_was_counted(self):
        files = {**GOOD, "reviews/3.yml": TRICKY_REVIEWS}
        with dump(files) as d:
            self.assertEqual(check.review_files(d), {"3.yml": [2, 4]})
            lines = check.counted_lines(d, "reviews/3.yml", "comments")
            self.assertEqual([t for _, t in lines],
                             ["- id: 200", "- id: 201", "- id: 202", "- id: 203"])
            with self.assertRaises(ValueError):
                check.counted_lines(d, "../x.yml", "comments")

    def test_a_note_key_in_the_expected_file_is_ignored(self):
        with dump(GOOD) as d:
            exp = os.path.join(d, "expect.json")
            with open(exp, "w") as f:
                json.dump({"_gap": "one comment belongs to an issue GitHub no longer has",
                           "comments": 2}, f)
            code, out = run([d, "--expect", exp])
        self.assertEqual(code, 0, out)


class Counts(unittest.TestCase):
    def test_counts_and_gaps(self):
        with dump(GOOD) as d:
            code, out = run([d])
        self.assertEqual(code, 0, out)
        self.assertEqual(out["counts"]["issues"], 3)
        self.assertEqual(out["counts"]["pull_requests"], 1)
        self.assertEqual(out["counts"]["comments"], 2)
        self.assertEqual(out["counts"]["reviews"], 2)
        self.assertEqual(out["counts"]["review_comments"], 2)
        self.assertEqual(out["counts"]["max_number"], 5)
        self.assertEqual(out["missing_numbers"], [4])

    def test_a_number_used_twice_across_the_two_files_fails(self):
        with dump({**GOOD, "pull_request.yml": "- number: 2\n  title: x\n"}) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("number 2 is used" in p for p in out["problems"]), out)

    def test_an_orphan_comment_file_fails_unless_expected(self):
        files = {**GOOD, "comments/9.yml": COMMENTS_9}
        with dump(files) as d:
            code, out = run([d])
            self.assertEqual(code, 1)
            self.assertEqual(out["counts"]["orphan_comments"], 1)
            exp = os.path.join(d, "expect.json")
            with open(exp, "w") as f:
                json.dump({"orphan_comments": 1}, f)
            code, out = run([d, "--expect", exp])
            self.assertEqual(code, 0, out)

    def test_a_wrong_total_fails_naming_both_numbers(self):
        with dump(GOOD) as d:
            exp = os.path.join(d, "expect.json")
            with open(exp, "w") as f:
                json.dump({"comments": 3, "issues": 3}, f)
            code, out = run([d, "--expect", exp])
        self.assertEqual(code, 1)
        self.assertEqual(out["problems"], ["comments: the dump has 2, expected 3"])

    def test_a_comment_that_names_another_issue_fails(self):
        with dump({**GOOD, "comments/1.yml": COMMENTS_1.replace("issue_index: 1", "issue_index: 2", 1)}) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("issue_index 2" in p for p in out["problems"]), out)

    def test_a_review_file_for_an_issue_fails(self):
        with dump({**GOOD, "reviews/1.yml": REVIEWS_3}) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("no pull request 1" in p for p in out["problems"]), out)

    def test_a_missing_directory_is_a_usage_error(self):
        code, out = run(["/nonexistent-dump-dir"])
        self.assertEqual(code, 2)
        self.assertFalse(out["ok"])


class FakeForge:
    def __init__(self, numbers, comments):
        self.numbers, self.comments = numbers, comments

    def pages(self, path, **query):
        if path == "/issues":
            kind = query["type"]
            return iter([{"number": n} for n, k in self.numbers.items()
                         if k == ("issue" if kind == "issues" else "pull request")])
        if path == "/issues/comments":
            return iter([{"issue_url": f"http://x/api/v1/repos/o/r/issues/{n}"}
                         for n, c in self.comments.items() for _ in range(c)])
        return iter([])


class LiveForge(unittest.TestCase):
    def compare(self, numbers, comments):
        with dump(GOOD) as d:
            dnum, dcom, _, drev, _ = check.read_dump(d, [])
        problems = []
        check.compare_forge(FakeForge(numbers, comments), dnum, dcom, drev, False, problems)
        return problems

    def test_a_forge_with_the_same_numbers_and_comments_is_clean(self):
        self.assertEqual(self.compare({1: "issue", 2: "issue", 3: "pull request", 5: "issue"}, {1: 2}), [])

    def test_a_missing_extra_or_retyped_number_and_a_comment_count_are_named(self):
        problems = self.compare({1: "issue", 3: "issue", 4: "issue", 5: "issue"}, {1: 1})
        self.assertIn("forge: number 2 of the dump is missing", problems)
        self.assertIn("forge: number 4 is not in the dump", problems)
        self.assertIn("forge: number 3 is a issue, the dump has a pull request", problems)
        self.assertIn("forge: #1 has 1 comments, the dump 2", problems)


if __name__ == "__main__":
    unittest.main()
