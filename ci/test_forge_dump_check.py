"""Tests of ci/forge-dump-check.py on synthetic dumps, and of the rate probe of
ci/forge-api-spike.py on a fake forge (fixtures, not the real archive or a real forge).

    python3 -I -m unittest discover -s ci -p 'test_forge_dump_check.py'
"""

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import threading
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


TILDE = "~"  # the YAML null spelling, kept apart from the text around it

GOOD = {"repo.yml": "name: r\n", "issue.yml": ISSUES, "pull_request.yml": PULLS, "comments/1.yml": COMMENTS_1,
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
            return iter([{"issue_url": f"http://forge.invalid/api/v1/repos/o/r/issues/{n}"}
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


class TimedForge:
    """A forge whose records carry times: issues and pull requests (number, kind, created_at),
    comments (number, created_at, field), reviews (pull request number -> submitted_at list)."""

    def __init__(self, items, comments=(), reviews=None):
        self.items, self.comments, self.reviews = items, list(comments), reviews or {}

    def pages(self, path, **query):
        if path == "/issues":
            kind = "issue" if query["type"] == "issues" else "pull request"
            return iter([{"number": n, "created_at": at} for n, k, at in self.items if k == kind])
        if path == "/issues/comments":
            out = []
            for i, (n, at, field) in enumerate(self.comments):
                url = f"http://forge.invalid/api/v1/repos/o/r/{'issues' if field == 'issue_url' else 'pulls'}/{n}"
                record = {"id": i, "issue_url": "", "pull_request_url": "", "created_at": at}
                record[field] = url
                out.append(record)
            return iter(out)
        if path.startswith("/pulls/") and path.endswith("/reviews"):
            n = int(path.split("/")[2])
            return iter([{"submitted_at": at} for at in self.reviews.get(n, [])])
        return iter([])


CUT = "2026-12-03T05:37:00Z"
EARLY = "2026-12-03T04:00:00Z"
LATE = "2026-12-03T05:37:01Z"
ITEMS = [(1, "issue", EARLY), (2, "issue", EARLY), (3, "pull request", EARLY), (5, "issue", EARLY)]
COMMENTS_3 = "- issue_index: 3\n  content: a\n- issue_index: 3\n  content: b\n"


class Cutoff(unittest.TestCase):
    def run_compare(self, forge, before=CUT, extra=None, reviews=True):
        files = {**GOOD, **(extra or {})}
        with dump(files) as d:
            dnum, dcom, _, drev, _ = check.read_dump(d, [])
        problems = []
        out = check.compare_forge(forge, dnum, dcom, drev, reviews, problems,
                                  None if before is None else check.parse_instant(before))
        return problems, out

    def matching(self, **kw):
        return TimedForge(ITEMS, comments=[(1, EARLY, "issue_url"), (1, CUT, "issue_url")],
                          reviews={3: [EARLY, CUT]}, **kw)

    def test_a_comment_on_a_pull_request_is_read_from_its_pull_request_url(self):
        forge = TimedForge(ITEMS, comments=[(1, EARLY, "issue_url"), (1, EARLY, "issue_url"),
                                            (3, EARLY, "pull_request_url"), (3, EARLY, "pull_request_url")],
                           reviews={3: [EARLY, EARLY]})
        problems, out = self.run_compare(forge, before=None, extra={"comments/3.yml": COMMENTS_3})
        self.assertEqual(problems, [])
        self.assertEqual(out["forge_comments"], 4)
        broken = TimedForge(ITEMS, comments=[(3, EARLY, "pull_request_url")])
        broken.comments.append((3, EARLY, "none"))  # a comment naming neither
        with self.assertRaises(ValueError):
            self.run_compare(broken, before=None, extra={"comments/3.yml": COMMENTS_3})

    def test_a_record_exactly_at_the_cutoff_is_counted(self):
        problems, out = self.run_compare(self.matching())
        self.assertEqual(problems, [])
        self.assertEqual(out["after_the_cutoff"], {"numbers": 0, "comments": 0, "reviews": 0})
        self.assertEqual(out["forge_comments"], 2)

    def test_a_record_one_second_after_the_cutoff_is_not(self):
        forge = TimedForge(ITEMS, comments=[(1, EARLY, "issue_url"), (1, LATE, "issue_url")],
                           reviews={3: [EARLY, LATE]})
        problems, out = self.run_compare(forge)
        # the dump has two comments and two reviews: the later ones are not counted, so they are missing
        self.assertIn("forge: #1 has 1 comments, the dump 2", problems)
        self.assertIn("forge: #3 has 1 reviews, the dump 2", problems)
        self.assertEqual(out["after_the_cutoff"], {"numbers": 0, "comments": 1, "reviews": 1})

    def test_the_cutoff_may_be_given_with_an_offset(self):
        problems, _ = self.run_compare(self.matching(), before="2026-12-03T09:37:00+04:00")
        self.assertEqual(problems, [])
        problems, _ = self.run_compare(self.matching(), before="2026-12-03T09:36:59+04:00")
        self.assertIn("forge: #1 has 1 comments, the dump 2", problems)

    def test_later_activity_is_counted_apart_and_is_no_problem(self):
        forge = TimedForge(ITEMS + [(6, "issue", LATE), (7, "pull request", "2026-12-04T01:00:00Z")],
                           comments=[(1, EARLY, "issue_url"), (1, CUT, "issue_url"),
                                     (1, LATE, "issue_url"), (6, LATE, "issue_url"), (3, LATE, "pull_request_url")],
                           reviews={3: [EARLY, CUT, LATE], 7: [LATE]})
        problems, out = self.run_compare(forge)
        self.assertEqual(problems, [])
        self.assertEqual(out["after_the_cutoff"], {"numbers": 2, "comments": 3, "reviews": 1})
        self.assertEqual(out["before"], "2026-12-03T05:37:00+00:00")

    def test_without_the_option_the_same_activity_is_reported(self):
        forge = TimedForge(ITEMS + [(6, "issue", LATE)],
                           comments=[(1, EARLY, "issue_url"), (1, CUT, "issue_url"), (1, LATE, "issue_url")],
                           reviews={3: [EARLY, CUT, LATE]})
        problems, out = self.run_compare(forge, before=None)
        self.assertIn("forge: number 6 is not in the dump", problems)
        self.assertIn("forge: #1 has 3 comments, the dump 2", problems)
        self.assertIn("forge: #3 has 3 reviews, the dump 2", problems)
        self.assertNotIn("after_the_cutoff", out)

    def test_a_real_difference_before_the_cutoff_is_still_reported(self):
        forge = TimedForge(ITEMS + [(7, "issue", EARLY)],            # an issue before the cutoff, not in the dump
                           comments=[(1, EARLY, "issue_url"), (2, EARLY, "issue_url")],  # one comment short, one extra
                           reviews={3: [EARLY]})                      # one review short
        problems, _ = self.run_compare(forge)
        self.assertIn("forge: number 7 is not in the dump", problems)
        self.assertIn("forge: #1 has 1 comments, the dump 2", problems)
        self.assertIn("forge: #2 has 1 comments, the dump 0", problems)
        self.assertIn("forge: #3 has 1 reviews, the dump 2", problems)

    def test_a_number_of_the_dump_that_the_forge_dates_after_the_cutoff_is_reported(self):
        forge = TimedForge([(1, "issue", LATE)] + ITEMS[1:], comments=[(1, EARLY, "issue_url"), (1, CUT, "issue_url")],
                           reviews={3: [EARLY, CUT]})
        problems, _ = self.run_compare(forge)
        self.assertEqual(problems, ["forge: number 1 is in the dump but the forge dates it after the cutoff"])

    def test_a_missing_number_is_reported_with_the_cutoff_too(self):
        forge = TimedForge(ITEMS[:1] + ITEMS[2:], comments=[(1, EARLY, "issue_url"), (1, CUT, "issue_url")],
                           reviews={3: [EARLY, CUT]})
        problems, _ = self.run_compare(forge)
        self.assertEqual(problems, ["forge: number 2 of the dump is missing"])

    def test_a_forge_time_that_cannot_be_read_stops_the_comparison(self):
        forge = TimedForge([(1, "issue", "not a time")] + ITEMS[1:])
        with self.assertRaises(ValueError):
            self.run_compare(forge)

    def test_the_cutoff_needs_the_forge_and_a_zone(self):
        with dump(GOOD) as d:
            for argv, why in (([d, "--before", CUT], "needs --forge"),
                              ([d, "--before", "2026-12-03T05:37:00", "--forge", "http://forge.invalid",
                                "--repo", "o/r", "--token-file", os.path.join(d, "none")], "no zone")):
                code, out = run(argv)
                self.assertEqual(code, 2, argv)
                self.assertIn(why, out["error"])

class RawForge:
    """A forge that returns the given records exactly as written, malformed ones included."""

    def __init__(self, issues=None, comments=None, reviews=None):
        self.issues, self.comments, self.reviews = issues, comments or [], reviews or {}

    def pages(self, path, **query):
        if path == "/issues":
            if query["type"] == "issues":
                return iter(self.issues if self.issues is not None else
                            [{"number": n, "created_at": EARLY} for n in (1, 2, 5)])
            return iter([{"number": 3, "created_at": EARLY}])
        if path == "/issues/comments":
            return iter(self.comments)
        if path.startswith("/pulls/"):
            return iter(self.reviews.get(int(path.split("/")[2]), []))
        return iter([])


GOOD_COMMENTS = [{"id": 1, "issue_url": "http://forge.invalid/api/v1/repos/o/r/issues/1", "created_at": EARLY},
                 {"id": 2, "issue_url": "http://forge.invalid/api/v1/repos/o/r/issues/1", "created_at": CUT}]
GOOD_REVIEWS = {3: [{"submitted_at": EARLY}, {"submitted_at": CUT}]}


class MalformedForgeAnswers(unittest.TestCase):
    """Whatever the forge returns that cannot be read is the documented JSON error and exit 2, never a
    traceback, and no part of it is counted one way or the other."""

    def through_main(self, forge, *extra):
        with dump(GOOD) as d:
            token = os.path.join(d, "token")
            with open(token, "w") as f:
                f.write("t\n")
            real = check.Forge
            check.Forge = lambda url, repo, tok: forge
            try:
                return run([d, "--forge", "http://forge.invalid", "--repo", "o/r", "--token-file", token,
                            "--before", CUT, *extra])
            finally:
                check.Forge = real

    def test_the_control_forge_is_clean(self):
        code, out = self.through_main(RawForge(comments=GOOD_COMMENTS, reviews=GOOD_REVIEWS), "--reviews")
        self.assertEqual((code, out["ok"]), (0, True), out)

    def test_a_missing_null_or_non_string_creation_time_is_a_json_error(self):
        for label, bad in (("missing", {"number": 1}), ("null", {"number": 1, "created_at": None}),
                           ("number", {"number": 1, "created_at": 5}), ("empty", {"number": 1, "created_at": ""}),
                           ("list", {"number": 1, "created_at": ["x"]}), ("text", {"number": 1, "created_at": "soon"})):
            code, out = self.through_main(RawForge(issues=[bad, {"number": 2, "created_at": EARLY}],
                                                   comments=GOOD_COMMENTS))
            self.assertEqual(code, 2, label)
            self.assertFalse(out["ok"], label)
            self.assertIn("no readable time", out["error"], label)

    def test_a_malformed_comment_is_a_json_error(self):
        for label, bad, why in (("no time", {"id": 9, "issue_url": GOOD_COMMENTS[0]["issue_url"]}, "no readable time"),
                                ("null time", {"id": 9, "issue_url": GOOD_COMMENTS[0]["issue_url"], "created_at": None},
                                 "no readable time"),
                                ("no url", {"id": 9, "created_at": EARLY}, "names neither an issue nor a pull request"),
                                ("url not a string", {"id": 9, "issue_url": 7, "created_at": EARLY}, "for its url"),
                                ("not a record", "oops", "where a comment was expected"),
                                ("null record", None, "where a comment was expected")):
            code, out = self.through_main(RawForge(comments=GOOD_COMMENTS + [bad]))
            self.assertEqual(code, 2, label)
            self.assertIn(why, out["error"], label)

    def test_a_malformed_review_time_is_a_json_error_but_a_pending_review_is_not_one(self):
        pending = {"submitted_at": None}
        code, out = self.through_main(RawForge(comments=GOOD_COMMENTS, reviews={3: GOOD_REVIEWS[3] + [pending, {}]}),
                                      "--reviews")
        self.assertEqual((code, out["ok"]), (0, True), out)  # not yet submitted: neither counted nor after the cutoff
        self.assertEqual(out["counts"]["after_the_cutoff"]["reviews"], 0)
        for label, bad in (("number", {"submitted_at": 5}), ("text", {"submitted_at": "soon"}),
                           ("empty string", {"submitted_at": ""}), ("zero", {"submitted_at": 0}),
                           ("false", {"submitted_at": False}), ("empty list", {"submitted_at": []}),
                           ("empty mapping", {"submitted_at": {}}), ("blank", {"submitted_at": "  "}),
                           ("not a record", 7)):
            code, out = self.through_main(RawForge(comments=GOOD_COMMENTS, reviews={3: GOOD_REVIEWS[3] + [bad]}),
                                          "--reviews")
            self.assertEqual(code, 2, label)
            self.assertFalse(out["ok"], label)

    def test_a_malformed_issue_record_or_number_is_a_json_error(self):
        for label, bad, why in (("no number", {"created_at": EARLY}, "without an integer number"),
                                ("text number", {"number": "1", "created_at": EARLY}, "without an integer number"),
                                ("bool number", {"number": True, "created_at": EARLY}, "without an integer number"),
                                ("not a record", [1], "where a issue or pull request was expected")):
            code, out = self.through_main(RawForge(issues=[bad], comments=GOOD_COMMENTS))
            self.assertEqual(code, 2, label)
            self.assertIn(why, out["error"], label)

    def test_without_the_cutoff_a_time_is_not_read_and_a_bad_one_is_no_error(self):
        with dump(GOOD) as d:
            dnum, dcom, _, drev, _ = check.read_dump(d, [])
        forge = RawForge(issues=[{"number": 1, "created_at": None}, {"number": 2}, {"number": 5, "created_at": 5}],
                         comments=[{"id": 1, "issue_url": GOOD_COMMENTS[0]["issue_url"]},
                                   {"id": 2, "issue_url": GOOD_COMMENTS[0]["issue_url"], "created_at": None}])
        problems = []
        check.compare_forge(forge, dnum, dcom, drev, False, problems, None)
        self.assertEqual(problems, [])

    def test_a_forge_that_is_not_json_or_does_not_answer_is_an_error_too(self):
        class Broken:
            def pages(self, path, **query):
                raise OSError("connection refused")

        code, out = self.through_main(Broken())
        self.assertEqual(code, 2)
        self.assertIn("connection refused", out["error"])


class DumpRoot(unittest.TestCase):
    def test_a_directory_that_is_not_a_dump_is_not_ok(self):
        with tempfile.TemporaryDirectory() as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertFalse(out["ok"])
        self.assertTrue(any("not a dump: issue.yml is missing" in p for p in out["problems"]), out)

    def test_a_dump_missing_one_file_is_named(self):
        files = {k: v for k, v in GOOD.items() if k != "pull_request.yml"}
        with dump(files) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("pull_request.yml is missing" in p for p in out["problems"]), out)

    def test_zero_byte_required_files_are_not_a_dump(self):
        with dump({"repo.yml": "", "issue.yml": "", "pull_request.yml": ""}) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertFalse(out["ok"])
        for name in ("repo.yml", "issue.yml", "pull_request.yml"):
            self.assertTrue(any(f"{name} is empty" in p for p in out["problems"]), (name, out))

    def test_a_document_of_the_wrong_shape_or_without_a_name_is_not_a_dump(self):
        files = {**GOOD, "repo.yml": "description: x\n", "issue.yml": "title: not a list\n"}
        with dump(files) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("repo.yml names no repository" in p for p in out["problems"]), out)
        self.assertTrue(any("issue.yml is not a list" in p for p in out["problems"]), out)

    def test_an_empty_comment_or_review_file_is_named(self):
        files = {**GOOD, "comments/1.yml": "", "reviews/3.yml": ""}
        with dump(files) as d:
            code, out = run([d])
        self.assertEqual(code, 1)
        self.assertTrue(any("comments/1.yml: not a document" in p for p in out["problems"]), out)
        self.assertTrue(any("reviews/3.yml: not a document" in p for p in out["problems"]), out)

    def test_truncated_or_unusable_repository_metadata_is_not_a_dump(self):
        for text, why in (("name:\n", "no usable repository name"),
                          ("name: # repository\n", "no usable repository name"),
                          ("name: [\n", "flow collection for `name`"),
                          ('name: ""\n', "no usable repository name"), ("name: " + TILDE + "\n", "no usable repository name"),
                          ("name: |\n  text\n", "no usable repository name"),
                          ('name: r\ndescription: "cut off\n', "ends inside a quoted value"),
                          ("name: r\nowner: [a,\n", "flow collection for `owner`"),
                          ("name: r\nmeta: [[1]\n", "flow collection for `meta`"),
                          ('name: "x" junk\n', "text after a closing quote"),
                          ("name: r\n  stray: 1\n", "indented line that belongs to no key"),
                          ("name: r\n- item\n", "not `key: value`"),
                          ("name: &a r\n", "anchor, alias, tag"),
                          ("name: null\n", "no usable repository name"),
                          ("name: r\ntopics:\n- [one\n", "flow collection"),
                          ("name: r\ntopics:\n  - [one\n", "flow collection"),
                          ("name: r\ndescription: |oops\n", "malformed block header"),
                          ("name: r\ndescription: >>\n", "malformed block header"),
                          ("name: r\ntopics:\n  - &x a\n", "anchor, alias, tag"),
                          ("name: r\ntopics:\n  - 'open\n", "ends inside a quoted value"),
                          ("name: r\ntopics:\n  stray line\n", "neither a list entry"),
                          ("name: r\ntopics:\n  - a\n  k: v\n", "mixes list entries and mapping keys"),
                          ("name: r\ntopics:\n  k: v\n  - a\n", "mixes mapping keys and list entries"),
                          ("name: r\ntopics:\n  - a\n    - nested\n", "inconsistent indentation"),
                          ('name: r\ntopics:\n  - "bad \\q"\n', "invalid escape"),
                          ('name: r\ndescription: "x \\q y"\n', "invalid escape"),
                          ('name: r\ndescription: "a\n  b \\q c"\n', "invalid escape"),
                          ('name: r\ndescription: "\\x4"\n', "invalid escape"),
                          ("name: r\ndescription: |4\n  two spaces\n", "indented 2 where 4 is required"),
                          ("name: r\ndescription: |\n    four\n  two\n", "indented 2 where 4 is required"),
                          ("name: r\ndescription: |\nflush\n", "not `key: value`"),
                          ("name: r\ndescription: |\n\ttab\n", "tab where a block scalar's indentation is expected"),
                          ("name: r\ndescription: |# c\n  t\n", "malformed block header"),
                          ("name: r\ndescription: >2-# c\n    t\n", "malformed block header"),
                          ("name: r\ntopics:\n  - k: a: b\n", "colon followed by a space"),
                          ("name: r\ntopics:\n  - k: v\n    k2: x: y\n", "colon followed by a space"),
                          ("name: r\ndescription: a: b\n", "colon followed by a space"),
                          ("name: r\ndescription: ends:\n", "colon followed by a space"),
                          ("name: r\ndescription: |\n  # first content\n less\n", "indented 1 where 2 is required"),
                          ("name: r\ndescription: |\n    # first content\n  less\n", "indented 2 where 4 is required"),
                          ("name: r\ndescription: , x\n", "reserves"),
                          ("name: r\ndescription: - x\n", "reserves"),
                          ("name: r\ndescription: |\n      \n  content\n", "indented line that belongs to no key"),
                          ("name: r\ndescription: |4\n  \t\n    content\n", "tab where a block scalar's indentation is expected"),
                          ("name: r\ndescription: |\n  a\n  \tb\n  c\n \td\n", "tab where a block scalar's indentation is expected"),
                          ("name: r\n \t\nowner: o\n", "tab in its indentation"),
                          ("name: r\n\t\nowner: o\n", "tab in its indentation"),
                          ("name: r\ndescription: |\n    \n \ttext\nowner: o\n", "tab in its indentation"),
                          ("name: r\ndescription: |\n  a\n# comment\n  b\n", "indented line that belongs to no key"),
                          ("name: r\ndescription: |\n    a\n  # lower comment\n    b\n", "indented line that belongs to no key")):
            with dump({**GOOD, "repo.yml": text}) as d:
                code, out = run([d])
            self.assertEqual(code, 1, text)
            self.assertTrue(any(why in p for p in out["problems"]), (text, out))

    def test_ordinary_repository_metadata_is_accepted(self):
        for text in ("name: r\n", 'name: "my repo"\nowner: o\ndescription: "a, b: c"\n', "name: r\ntopics: []\n",
                     "name: r # the repository\n", 'name: "r" # the repository\n',
                     'name: r\ndescription: "one\n  two"\n', "name: r\ndescription: |\n  a\n  - b: c\n",
                     "name: r\ntopics:\n- a\n- b\n",
                     "name: 'null'\n", 'name: "null"\n', "name: 'Null'\n", "name: '~'\n",
                     "name: r\ndescription: |-\n  t\n", "name: r\ndescription: >2+ # c\n  t\n",
                     "name: r\ntopics:\n  - a\n  - 'b c'\n  - k: v\n  -\n",
                     "name: r\ntopics:\n  - k: v\n    k2: w\n  - b\n",
                     "name: r\ndescription: |4\n    four\n     five\n",
                     "name: r\ndescription: |\n  two\n   three\n  two\n\nafter: x\n",
                     'name: r\ndescription: "tab\\there \\u00e9 \\x41 \\" \\\\ \\/"\n',
                     'name: r\ndescription: "a \\\n  b"\n',
                     "name: r\ntopics:\n  k: v\n  k2: w\nowner: o\n", "name: r\ntopics:\n- a\nowner: o\n",
                     "name: r\ndescription: |\n    text\n  # a dedented comment\nowner: o\n",
                     "name: r\ndescription: |2\n     \n  content\n",
                     "name: r\ndescription: |\n      \n  # comment\nowner: o\n",
                     "name: r\ndescription: |2\n  \ttext\n", "name: r\ndescription: |\n  a\n    \tb\n",
                     "name: r\ndescription: |2\n  \t\n  c\n",
                     "name: r\ndescription: |\n \t\nowner: o\n", "name: r\ndescription: |\n  \ttext\nowner: o\n",
                     "name: r\ndescription: |\n  \ttext\n  more\nowner: o\n",
                     "name: r\ndescription: |\n  a\n# comment at column 0\nowner: o\n",
                     "name: r\ndescription: |\n\n  \n  content\n    deeper\n\n        \nowner: o\n",
                     "name: r\ndescription: |\n  text\nowner: o\n",
                     "name: r\ndescription: | # c\n  t\n", "name: r\ndescription: |\n  # first content\n  more\n",
                     "name: r\ndescription: |\n  # first\n# a real comment after the block\nowner: o\n",
                     "name: r\ntopics:\n  - k: a:b\n    k2: http://forge.invalid/y\n", "name: r\ndescription: http://forge.invalid/y\n",
                     'name: r\ntopics:\n  - k: "a: b"\n'):
            with dump({**GOOD, "repo.yml": text}) as d:
                code, out = run([d])
            self.assertEqual(code, 0, (text, out))

    def test_explicit_empty_per_parent_collections_are_documents(self):
        files = {**GOOD, "comments/3.yml": "[]\n", "reviews/3.yml": "[]\n"}
        with dump(files) as d:
            code, out = run([d])
        self.assertEqual(code, 0, out)
        self.assertEqual(out["counts"]["reviews"], 0)
        self.assertEqual(out["counts"]["comments"], 2)  # comments/1.yml only

    def test_an_empty_repository_is_a_dump(self):
        with dump({"repo.yml": "name: r\n", "issue.yml": "[]\n", "pull_request.yml": "[]\n"}) as d:
            code, out = run([d])
        self.assertEqual(code, 0, out)
        self.assertEqual(out["counts"]["issues"], 0)


def load_spike():
    spec = importlib.util.spec_from_file_location("spike", os.path.join(HERE, "forge-api-spike.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class RateFakeForge:
    """A forge whose comment writes answer 201, or lose the connection after `ok_each` writes a worker."""

    def __init__(self, ok_each=None, status=201):
        self.ok_each, self.status = ok_each, status
        self.local = threading.local()

    def api(self, method, path, body=None):
        if path == "/user/repos":
            return 201, {}
        if path.endswith("/issues"):
            return 201, {"number": 1}
        n = getattr(self.local, "n", 0)
        self.local.n = n + 1
        if self.ok_each is not None and n >= self.ok_each:
            raise ConnectionResetError("connection lost")
        return self.status, {}


def scripted_clock(step=0.1):
    """A clock that moves a step at each reading, so no real time passes in these tests."""
    lock, now = threading.Lock(), [0.0]

    def clock():
        with lock:
            now[0] += step
            return now[0]

    return clock


class RateProbe(unittest.TestCase):
    def test_workers_that_run_the_interval_with_201s_are_verified(self):
        result, ev = load_spike().probe_rate(RateFakeForge(), 1, [2], clock=scripted_clock())
        self.assertEqual(result, "verified", ev)
        self.assertEqual(ev["cases"][0]["failed_workers"], [])

    def test_workers_that_lose_their_connection_fail_the_probe(self):
        # Each of two writers succeeds once and is then cut off: it stopped early, which the
        # old accounting read as zero errors.
        result, ev = load_spike().probe_rate(RateFakeForge(ok_each=1), 1, [2], clock=scripted_clock())
        self.assertEqual(result, "failed", ev)
        case = ev["cases"][0]
        self.assertEqual(len(case["failed_workers"]), 2)
        self.assertEqual(case["writes"], 2)

    def test_a_non_201_answer_fails_the_probe(self):
        result, ev = load_spike().probe_rate(RateFakeForge(status=500), 1, [1], clock=scripted_clock())
        self.assertEqual(result, "failed", ev)
        self.assertGreater(ev["cases"][0]["errors"], 0)

    def test_every_worker_is_counted_and_makes_a_write(self):
        result, ev = load_spike().probe_rate(RateFakeForge(), 1, [3], clock=scripted_clock())
        case = ev["cases"][0]
        self.assertEqual(len(case["writes_per_worker"]), 3)
        self.assertTrue(all(n >= 1 for n in case["writes_per_worker"]), case)
        self.assertEqual(sum(case["writes_per_worker"]), case["writes"])

    def test_a_verdict_cannot_rest_on_the_aggregate_while_a_worker_wrote_nothing(self):
        spike = load_spike()
        case = {"writers": 2, "errors": 0, "failed_workers": [], "per_second": 50.0}
        self.assertTrue(spike.rate_ok([{**case, "writes_per_worker": [3, 1]}], 0.0116))
        # The first worker used the whole interval before the second started: three writes in all.
        self.assertFalse(spike.rate_ok([{**case, "writes_per_worker": [3, 0]}], 0.0116))
        self.assertFalse(spike.rate_ok([{**case, "writes_per_worker": [3]}], 0.0116))  # a worker unaccounted for
        self.assertFalse(spike.rate_ok([{**case, "writes_per_worker": [3, 1], "per_second": 0.5}], 0.0116))

    def test_no_writes_at_all_fail_the_probe(self):
        result, ev = load_spike().probe_rate(RateFakeForge(ok_each=0), 1, [1], clock=scripted_clock())
        self.assertEqual(result, "failed", ev)
        self.assertEqual(ev["cases"][0]["writes"], 0)


if __name__ == "__main__":
    unittest.main()
