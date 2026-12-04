#!/usr/bin/env python3
"""Count and number check of a Forgejo dump, offline (design §12.8 step 3, hgl-ai#827).

Reads a repository dump in Forgejo's restore format (`issue.yml`, `pull_request.yml`,
`comments/N.yml`, `reviews/N.yml`) and checks, with GitHub unreachable:

  * every issue and pull-request number is a positive integer, used once (GitHub numbers
    both kinds from one counter, so the two files share one number space);
  * the numbers missing between 1 and the highest are listed (deleted or transferred on
    GitHub: they are the "unresolved numbers" of the slice-0 record);
  * a comment file names an issue or pull request of the dump (else an orphan: counted
    and listed); a review file names a pull request;
  * the totals equal the expected ones (`--expect`, JSON), and, with `--forge`, the live
    forge holds exactly the same numbers and per-number comment counts.

Prints one JSON object: `ok`, `counts`, `problems`. Exit 0 when ok, 1 on any problem,
2 on a usage or read error. Standard library only (the dump's YAML is read by a scanner
of the subset the Go encoder writes, since PyYAML is not a given on a builder); the
forge is read only (GET), with a token read from a file and never printed.

    python3 -I ci/forge-dump-check.py DUMP [--expect FILE.json]
        [--forge URL --repo OWNER/NAME --token-file FILE [--reviews] [--before TIME]]

The forge comparison counts, without --before, everything the forge holds. A forge keeps being used
after a snapshot, so --before TIME (an ISO 8601 instant with Z or an offset, the snapshot's time)
compares only the records made at or before it, inclusive: issues, pull requests and comments by
their creation time, reviews by their submission time. What came later is counted apart under
`after_the_cutoff` and is no problem; a record before the cutoff that differs from the dump still is,
and so is a record of the dump that the forge dates after the cutoff. Comments on pull requests are
read from `pull_request_url` where the forge leaves `issue_url` empty.

The expected file holds any of: issues, pull_requests, comments, reviews,
review_comments, orphan_comments, max_number, missing_numbers (each an integer).
"""

import argparse
import datetime
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

KEY = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*):(?:\s+(.*))?$")
# An entry of a nested list is a map: `- key: ...`. A bullet of prose does not look like one
# often, and a bullet inside a scalar is skipped before it is looked at.
ENTRY = re.compile(r"^- ([A-Za-z_][A-Za-z0-9_]*):(?:\s+(.*))?$")


def scalar(text):
    """A plain or one-line quoted scalar; anything else (block, flow) is kept as written."""
    if text is None:
        return None
    t = text.strip()
    if len(t) >= 2 and t[0] == t[-1] and t[0] in "'\"" and "\n" not in t:
        return t[1:-1]
    return t


def scan(path):
    """The items of a dump file: a list of dicts of each item's top-level scalar fields, plus
    `#n:<key>` = how many entries a block list under that key holds (labels, comments).

    The Go encoder writes a list of maps: `- key: v` at column 0, further keys at column 2,
    a block scalar's lines deeper than that. A nested list counts only lines at the indent of
    its first entry, so a bullet inside a block scalar is not an entry.
    """
    items = []
    cur = None
    key = None  # the open key of `cur` whose value is a nested block, if any
    seq_indent = None
    quote = None  # inside a quoted scalar that continues over several lines
    skip_above = None  # inside a block scalar: the indent of its key
    try:
        with open(path, encoding="utf-8") as f:
            lines = f.read().split("\n")
    except OSError as e:
        raise ValueError(f"{path}: {e}")
    for lineno, raw in enumerate(lines, 1):
        if quote:
            # A wrapped quoted scalar may continue at any indent and begin with `- `.
            end = quote_end(raw, quote, 0)
            if end >= 0:
                quote = None
            continue
        if not raw.strip():
            continue
        indent = len(raw) - len(raw.lstrip(" "))
        if skip_above is not None:
            if indent > skip_above:
                continue
            skip_above = None
        if raw.lstrip().startswith("#"):
            continue
        body = raw[indent:]
        quote, skip_above = opens_scalar(body, indent)
        if indent == 0 and body.startswith("- "):
            cur = {}
            items.append(cur)
            key = None
            body = body[2:]
            indent = 2
        elif indent == 0:
            if body.strip() in ("[]", "---", "..."):
                continue
            raise ValueError(f"{path}: unexpected top-level line {body[:40]!r}")
        if cur is None:
            raise ValueError(f"{path}: a line before the first item")
        if indent == 2 and key is not None and ENTRY.match(body):
            # The older encoder writes a nested list at its key's own indent.
            cur[f"#n:{key}"] = cur.get(f"#n:{key}", 0) + 1
            cur.setdefault(f"#l:{key}", []).append((lineno, body[:60]))
        elif indent == 2:
            m = KEY.match(body)
            if not m:
                raise ValueError(f"{path}: not a key at column 2: {body[:40]!r}")
            k, v = m.group(1), m.group(2)
            key, seq_indent = None, None
            if v is None or v == "":
                key = k
                cur[k] = None
            else:
                cur[k] = scalar(v)
                if v.strip() == "[]":
                    cur[f"#n:{k}"] = 0
        elif key is not None and ENTRY.match(body):
            if seq_indent is None:
                seq_indent = indent
            if indent == seq_indent:
                cur[f"#n:{key}"] = cur.get(f"#n:{key}", 0) + 1
                cur.setdefault(f"#l:{key}", []).append((lineno, body[:60]))
    return items


def quote_end(s, q, start):
    """The index of the quote that closes a `q`-quoted scalar from `start` on, else -1."""
    i = start
    while i < len(s):
        c = s[i]
        if q == '"' and c == "\\":
            i += 2
            continue
        if c == q:
            if q == "'" and s[i + 1 : i + 2] == "'":
                i += 2
                continue
            return i
        i += 1
    return -1


def opens_scalar(body, indent):
    """(quote, skip_above) for a line that starts a scalar spanning further lines: a quote
    left open, or a block scalar (`|`, `>`) whose content is every deeper line."""
    m = ENTRY.match(body) or KEY.match(body)
    if not m:
        return None, None
    value = body.split(":", 1)[1].strip()
    key_indent = indent + (2 if body.startswith("- ") else 0)
    if value[:1] in ("|", ">"):
        return None, key_indent
    if value[:1] in ("'", '"') and quote_end(value, value[0], 1) < 0:
        return value[0], None
    return None, None


def open_text(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def document_kind(path):
    """`empty`, `list`, `mapping` or `other`: what a YAML file is, by its first content line."""
    for line in open_text(path).split("\n"):
        s = line.strip()
        if not s or s.startswith("#") or s in ("---", "..."):
            continue
        if line.startswith("- ") or s in ("-", "[]"):
            return "list"
        if KEY.match(line):
            return "mapping"
        return "other"
    return "empty"


BLOCK_HEADER = re.compile(r"^[|>](?:[1-9][+-]?|[+-][1-9]?)?(?:\s+#.*)?\s*$")
SIMPLE_ESCAPES = set('0abtnvfre "/\\N_LP\t')


def bad_escape(text):
    """The first invalid backslash escape in the text of a double-quoted value, or None. A backslash
    at the very end is a line continuation inside a multi-line value."""
    i = 0
    while i < len(text):
        if text[i] != "\\":
            i += 1
            continue
        if i + 1 >= len(text):
            return None
        c = text[i + 1]
        if c in "xuU":
            n = {"x": 2, "u": 4, "U": 8}[c]
            digits = text[i + 2:i + 2 + n]
            if len(digits) != n or any(d not in "0123456789abcdefABCDEF" for d in digits):
                return text[i:i + 2 + n]
            i += 2 + n
        elif c in SIMPLE_ESCAPES:
            i += 2
        else:
            return text[i:i + 2]
    return None


def read_inline(key, raw):
    """What the value after `key:` (or after a list dash) is: (kind, text, open_quote), or the
    reason it is not read. Kinds: quoted, plain, null, block, empty (`[]` or `{}`)."""
    raw = raw.strip()
    if raw[:1] in ("'", '"'):
        end = quote_end(raw, raw[0], 1)
        if raw[0] == '"':
            bad = bad_escape(raw[1:end] if end >= 0 else raw[1:])
            if bad:
                return f"has the invalid escape {bad!r} in a double-quoted value for `{key}`"
        if end < 0:
            return ("quoted", "", raw[0])  # continues on the next lines
        rest = raw[end + 1:].strip()
        if rest and not rest.startswith("#"):
            return f"has text after a closing quote for `{key}`"
        return ("quoted", raw[1:end], None)
    cut = raw.find(" #")
    value = (raw[:cut] if cut >= 0 else raw).strip()
    if raw.startswith("#"):
        value = ""
    if value == "":
        return ("null", "", None)
    if value[0] in "|>":
        if not BLOCK_HEADER.match(raw):
            return f"has a malformed block header for `{key}`"
        return ("block", "", None)
    if value in ("[]", "{}"):
        return ("empty", value, None)
    if value[0] in "[{":
        return f"uses a flow collection for `{key}`, which this check does not read (write it in block form)"
    if value[0] in "&*!%@`":
        return f"uses an anchor, alias, tag or directive for `{key}`, which this check does not read"
    if re.search(r":(\s|$)", value):
        return f"has a colon followed by a space (or ending the value) inside a plain value for `{key}`; quote it"
    if value[0] in ",]}" or re.match(r"[-?:](\s|$)", value):
        return f"starts a plain value for `{key}` with a character YAML reserves; quote it"
    return ("plain", value, None)


def metadata_problem(text):
    """Why a repository metadata mapping is not usable, or None.

    Reads a deliberate subset of YAML and refuses what it does not read, rather than guessing. The
    document is a mapping of `key: value` lines. A value is a quoted string (closed, possibly over
    several lines, with valid escapes if double-quoted, and at most a comment after it), a plain
    scalar (an inline ` # comment` is not part of it), `[]`, `{}`, a block scalar (`|` or `>` with an
    optional indentation and chomping indicator, its lines indented as the header says: more than
    the key, to the stated width, and no less than the first), or empty (null), under which a block
    list or a block mapping of such values may follow at one indentation, never mixed; a list entry
    may be `- key: value` and continue with more pairs of its own. Any other flow collection, an
    anchor, alias or tag, a malformed block header, text after a closed quote, an invalid escape, or
    a stray line is unsupported and named. The mapping must have a `name` that is a nonempty
    scalar: quoted (any text, so a repository literally called `null` is `name: 'null'`) or plain and
    not a null spelling; not a comment, a block or a collection.
    """
    name = None  # (kind, text) of the last `name:`
    open_quote = None
    quote_kind = None
    nested = None  # after a null-valued key: "null" (children follow); after a block scalar header: "block"
    top = ""
    block_width = None  # the indentation indicator of the open block scalar header, if any
    block_indent = None  # the indentation its first content line set
    seen_content, lead_blank = False, 0  # content seen yet; the longest leading blank line before it
    child_indent = shape = entry_pairs = None  # the children under a null-valued key
    for line in text.split("\n"):
        if open_quote:
            end = quote_end(line, open_quote, 0)
            if quote_kind == '"':
                bad = bad_escape(line[:end] if end >= 0 else line)
                if bad:
                    return f"has the invalid escape {bad!r} in a double-quoted value"
            if end >= 0:
                rest = line[end + 1:].strip()
                if rest and not rest.startswith("#"):
                    return "has text after a closing quote"
                open_quote = None
            continue
        ind = len(line) - len(line.lstrip(" "))
        rest = line[ind:]
        if nested == "block":
            # A block scalar's lines, read as libyaml reads them. The indentation is the explicit
            # indicator, or else the larger of the longest leading blank line and the first content
            # line (a content line less indented than a longer leading blank line is not part of the
            # block, which is then empty). A tab where indentation is still expected is an error; a
            # tab at or beyond it is content. A line less indented than the block ends it: a comment
            # is then just a comment, any other text is stray.
            width = block_width if block_width is not None else block_indent
            if rest.strip() == "" and "\t" not in rest:
                if width is None:
                    lead_blank = max(lead_blank, len(line))
                continue  # a genuine blank line
            if rest.startswith("\t"):
                if width is not None:
                    if ind < width:
                        return "has a tab where a block scalar's indentation is expected"
                    continue  # at or beyond the indentation: content
                if ind == 0:
                    return "has a tab where a block scalar's indentation is expected"
                if ind >= max(lead_blank, 1):
                    block_indent = ind  # its leading spaces set the indentation; the tab is content
                    continue
                nested = None  # a longer leading blank line made the block empty; the tab is then stray
            elif rest.strip() == "":
                continue
            if ind == 0:
                nested = None  # the block ended: this is the next key (or a comment)
            elif width is None:
                if ind >= max(lead_blank, 1):
                    block_indent = ind  # sets the indentation; a `#` line here is content
                    continue
                nested = None  # a longer leading blank line made the block empty
            elif ind >= width:
                continue
            elif rest.startswith("#"):
                nested = None  # a comment below the content ends the block
            else:
                return f"has a block scalar line indented {ind} where {width} is required"
        if not line.strip():
            if "\t" in line:
                return "has a tab in its indentation"  # a line of whitespace with a tab is no blank line
            continue
        if line.lstrip().startswith("#"):
            continue
        body = line.strip()
        if line[0] == "\t" or (ind < len(line) and line[ind] == "\t"):
            return "has a tab in its indentation"
        entry = body.startswith("- ") or body == "-"
        if nested == "null" and ind == 0 and not entry:
            nested = None  # a top-level key ends the children
        if nested == "null":
            if child_indent is None:
                child_indent, shape = ind, ("list" if entry else "map")
            if entry_pairs is not None and ind == entry_pairs and not entry:
                # another pair of the mapping that the previous `- key: value` entry opened
                m = KEY.match(body)
                if not m:
                    return f"has a line that is not `key: value` in a list entry under `{top}`: {body[:40]!r}"
                res = read_inline(m.group(1), m.group(2) or "")
            elif ind != child_indent:
                return f"has inconsistent indentation under `{top}`"
            elif shape == "list" and not entry:
                return f"mixes list entries and mapping keys under `{top}`"
            elif shape == "map" and entry:
                return f"mixes mapping keys and list entries under `{top}`"
            elif entry:
                item = body[1:].strip()
                m = KEY.match(item) if item else None
                entry_pairs = ind + 2 if m else None
                res = read_inline(m.group(1), m.group(2) or "") if m else read_inline(top, item) if item else ("null", "", None)
            else:
                m = KEY.match(body)
                if not m:
                    return f"has a line that is neither a list entry nor `key: value` under `{top}`: {body[:40]!r}"
                res = read_inline(m.group(1), m.group(2) or "")
            if isinstance(res, str):
                return res
            if res[0] == "block":
                return f"uses a block scalar inside the collection under `{top}`, which this check does not read"
            open_quote = res[2]
            quote_kind = open_quote
            continue
        if ind > 0:
            return "has an indented line that belongs to no key"
        nested = child_indent = shape = entry_pairs = None
        m = KEY.match(line)
        if not m:
            return f"has a line that is not `key: value`: {line[:40]!r}"
        key = top = m.group(1)
        res = read_inline(key, m.group(2) or "")
        if isinstance(res, str):
            return res
        kind, value, open_quote = res
        quote_kind = open_quote
        if kind == "block":
            nested, block_indent, seen_content, lead_blank = "block", None, False, 0
            digit = re.search(r"[1-9]", (m.group(2) or "").split()[0])
            block_width = int(digit.group()) if digit else None
        elif kind == "null":
            nested = "null"
        if key == "name":
            name = (kind, value)
    if open_quote:
        return "ends inside a quoted value"
    if name is None:
        return "names no repository (no `name:`)"
    kind, value = name
    if kind == "quoted":
        usable = bool(value.strip())
    else:
        usable = kind == "plain" and value not in ("~", "null", "Null", "NULL")
    return None if usable else "has no usable repository name (it must be a nonempty scalar)"


def number(item, where, problems):
    try:
        n = int(item["number"])
    except (KeyError, TypeError, ValueError):
        problems.append(f"{where}: an item without an integer number")
        return None
    if n < 1:
        problems.append(f"{where}: number {n} is not positive")
        return None
    return n


def read_dump(root, problems):
    unreadable = set()  # documents whose shape is wrong are reported, not scanned

    def load(name):
        p = os.path.join(root, name)
        return scan(p) if os.path.isfile(p) and name not in unreadable else []

    # A dump has these three files, however few items they hold (`[]` is an empty repository); a
    # directory without them is not a dump, and its absent collections must not read as empty.
    for name, want in (("repo.yml", "mapping"), ("issue.yml", "list"), ("pull_request.yml", "list")):
        path = os.path.join(root, name)
        if not os.path.isfile(path):
            problems.append(f"{root}: not a dump: {name} is missing")
            continue
        # A zero-byte or cut-off file is not a document: an explicit `[]` is an empty collection.
        kind = document_kind(path)
        if kind != want:
            unreadable.add(name)
            problems.append(f"{root}: not a dump: {name} is {'empty' if kind == 'empty' else 'not a ' + want}"
                            f" (a {want} document is expected; `[]` is an empty collection)")
        elif want == "mapping":
            why = metadata_problem(open_text(path))
            if why:
                problems.append(f"{root}: not a dump: {name} {why}")
    issues = load("issue.yml")
    pulls = load("pull_request.yml")
    numbers = {}
    for kind, items in (("issue", issues), ("pull request", pulls)):
        for it in items:
            n = number(it, f"{kind} file", problems)
            if n is None:
                continue
            if n in numbers:
                problems.append(f"number {n} is used by a {numbers[n]} and a {kind}")
            numbers[n] = kind
    pr_numbers = {n for n, k in numbers.items() if k == "pull request"}

    comments = {}  # number -> count
    orphans = {}
    cdir = os.path.join(root, "comments")
    for name in sorted(os.listdir(cdir)) if os.path.isdir(cdir) else []:
        m = re.fullmatch(r"(\d+)\.yml", name)
        if not m:
            problems.append(f"comments/{name}: not named <number>.yml")
            continue
        n = int(m.group(1))
        path = os.path.join(cdir, name)
        if document_kind(path) != "list":  # an explicit `[]` holds none and is a document
            problems.append(f"comments/{name}: not a document (empty, or not a list; `[]` is an empty collection)")
            continue
        items = scan(path)
        for it in items:
            idx = it.get("issue_index")
            if idx is not None and str(idx) != str(n):
                problems.append(f"comments/{name}: a comment says issue_index {idx}")
        (comments if n in numbers else orphans)[n] = len(items)

    reviews = {}
    review_comments = 0
    rdir = os.path.join(root, "reviews")
    for name in sorted(os.listdir(rdir)) if os.path.isdir(rdir) else []:
        m = re.fullmatch(r"(\d+)\.yml", name)
        if not m:
            problems.append(f"reviews/{name}: not named <number>.yml")
            continue
        n = int(m.group(1))
        path = os.path.join(rdir, name)
        if document_kind(path) != "list":
            problems.append(f"reviews/{name}: not a document (empty, or not a list; `[]` is an empty collection)")
            continue
        items = scan(path)
        if n not in pr_numbers:
            problems.append(f"reviews/{name}: no pull request {n} in the dump")
        reviews[n] = len(items)
        review_comments += sum(it.get("#n:comments", 0) for it in items)
    return numbers, comments, orphans, reviews, review_comments


def read_json(path):
    with open(path) as f:
        return json.load(f)


def review_files(root):
    """Per review file, `[reviews, inline comments]`, to compare with another reader's counts."""
    rdir = os.path.join(root, "reviews")
    out = {}
    for name in sorted(os.listdir(rdir)) if os.path.isdir(rdir) else []:
        items = scan(os.path.join(rdir, name))
        out[name] = [len(items), sum(it.get("#n:comments", 0) for it in items)]
    return out


def counted_lines(root, name, key):
    """The lines of one dump file that `scan` counted as entries of `key`: (line, text)."""
    if os.path.isabs(name) or ".." in name.split("/"):
        raise ValueError(f"{name}: a path inside the dump only")
    found = []
    for it in scan(os.path.join(root, name)):
        found.extend(it.get(f"#l:{key}", []))
    return found


def missing(numbers):
    top = max(numbers) if numbers else 0
    return [n for n in range(1, top + 1) if n not in numbers]


# --- the live forge, read only ------------------------------------------------------------


class Forge:
    def __init__(self, url, repo, token):
        self.base = url.rstrip("/") + "/api/v1/repos/" + repo
        self.token = token

    def pages(self, path, **query):
        page = 1
        while True:
            q = urllib.parse.urlencode({**query, "limit": 50, "page": page})
            req = urllib.request.Request(
                f"{self.base}{path}?{q}", headers={"Authorization": f"token {self.token}"}
            )
            with urllib.request.urlopen(req, timeout=60) as r:
                batch = json.loads(r.read())
            yield from batch
            if len(batch) < 50:
                return
            page += 1


def parse_instant(text):
    """An ISO 8601 instant with a zone (`Z` or an offset), as an aware datetime; ValueError else."""
    if not isinstance(text, str):
        raise ValueError(f"{type(text).__name__} is not a time string")
    t = text.strip()
    if t[-1:] in ("Z", "z"):
        t = t[:-1] + "+00:00"
    when = datetime.datetime.fromisoformat(t)
    if when.tzinfo is None:
        raise ValueError(f"{text!r} has no zone (write Z or an offset such as +00:00)")
    return when


def comment_number(comment):
    """The issue or pull request a forge comment is on. The forge fills `issue_url` for a comment on
    an issue and `pull_request_url` for one on a pull request, and leaves the other empty."""
    url = comment.get("issue_url") or comment.get("pull_request_url") or ""
    if not isinstance(url, str):
        raise ValueError(f"a forge comment (id {comment.get('id')}) has a {type(url).__name__} for its url")
    tail = url.rstrip("/").rsplit("/", 1)[-1]
    if not tail.isdigit():
        raise ValueError(f"a forge comment (id {comment.get('id')}) names neither an issue nor a pull request")
    return int(tail)


def forge_record(item, what):
    """A record the forge returned, which must be a mapping: anything else is the forge's answer
    being unusable, to be reported as such and not left to fail on the first lookup."""
    if not isinstance(item, dict):
        raise ValueError(f"the forge returned a {type(item).__name__} where a {what} was expected")
    return item


def compare_forge(forge, numbers, comments, reviews, with_reviews, problems, before=None):
    """The live forge against the dump. With `before` (an aware datetime), only forge records made at
    or before that instant, inclusive, are compared: issues and pull requests and comments by
    `created_at`, reviews by `submitted_at`. What came after is counted apart and reported, never as a
    discrepancy, and a record of the dump that the forge dates after the cutoff is a discrepancy."""

    def early(stamp):
        if before is None:
            return True
        try:
            return parse_instant(stamp) <= before
        except ValueError:
            shown = repr(stamp)
            raise ValueError(f"a forge record has no readable time ({shown[:40]}); cannot apply the cutoff")

    live = {}
    after = {"numbers": 0, "comments": 0, "reviews": 0}
    for kind, typ in (("issue", "issues"), ("pull request", "pulls")):
        for it in forge.pages("/issues", state="all", type=typ):
            it = forge_record(it, "issue or pull request")
            n = it.get("number")
            if not isinstance(n, int) or isinstance(n, bool):
                raise ValueError("the forge returned an issue or pull request without an integer number")
            live[n] = (kind, early(it.get("created_at")))
    for n in sorted(set(numbers) - set(live)):
        problems.append(f"forge: number {n} of the dump is missing")
    for n in sorted(n for n in set(live) - set(numbers)):
        if live[n][1]:
            problems.append(f"forge: number {n} is not in the dump")
        else:
            after["numbers"] += 1
    for n in sorted(set(numbers) & set(live)):
        if numbers[n] != live[n][0]:
            problems.append(f"forge: number {n} is a {live[n][0]}, the dump has a {numbers[n]}")
        if not live[n][1]:
            problems.append(f"forge: number {n} is in the dump but the forge dates it after the cutoff")
    per = {}
    for c in forge.pages("/issues/comments"):
        c = forge_record(c, "comment")
        if early(c.get("created_at")):
            n = comment_number(c)
            per[n] = per.get(n, 0) + 1
        else:
            after["comments"] += 1
    for n in sorted(set(per) | set(comments)):
        if per.get(n, 0) != comments.get(n, 0):
            problems.append(f"forge: #{n} has {per.get(n, 0)} comments, the dump {comments.get(n, 0)}")
    if with_reviews:
        for n in sorted(k for k, v in numbers.items() if v == "pull request"):
            got = 0
            for r in forge.pages(f"/pulls/{n}/reviews"):
                r = forge_record(r, "review")
                stamp = r.get("submitted_at")
                if before is None:
                    got += 1
                elif stamp is None:
                    continue  # not submitted yet (absent or null): neither counted nor after the cutoff
                elif early(stamp):  # any other value is read, so an empty, zero or false one is an error
                    got += 1
                else:
                    after["reviews"] += 1
            if got != reviews.get(n, 0):
                problems.append(f"forge: #{n} has {got} reviews, the dump {reviews.get(n, 0)}")
    out = {"forge_numbers": len(live), "forge_comments": sum(per.values())}
    if before is not None:
        out["before"] = before.isoformat()
        out["after_the_cutoff"] = after
    return out


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("dump")
    ap.add_argument("--expect")
    ap.add_argument("--forge")
    ap.add_argument("--repo")
    ap.add_argument("--token-file")
    ap.add_argument("--reviews", action="store_true")
    ap.add_argument("--before", metavar="TIME",
                    help="with --forge: compare only forge records made at or before this ISO 8601 instant "
                         "(inclusive, with Z or an offset, e.g. the snapshot's time); later activity is "
                         "counted apart, not reported as a problem")
    ap.add_argument("--per-file", action="store_true",
                    help="print [reviews, inline comments] of each reviews/ file and stop")
    ap.add_argument("--lines", metavar="FILE",
                    help="print the lines of FILE (e.g. reviews/761.yml) counted as inline "
                         "comments, with their line numbers, and stop")
    a = ap.parse_args(argv)
    problems = []
    try:
        if not os.path.isdir(a.dump):
            raise ValueError(f"{a.dump}: not a directory")
        if a.per_file:
            print(json.dumps(review_files(a.dump)))
            return 0
        if a.lines:
            print(json.dumps(counted_lines(a.dump, a.lines, "comments")))
            return 0
        numbers, comments, orphans, reviews, review_comments = read_dump(a.dump, problems)
        counts = {
            "issues": sum(1 for k in numbers.values() if k == "issue"),
            "pull_requests": sum(1 for k in numbers.values() if k == "pull request"),
            "comments": sum(comments.values()),
            "orphan_comments": sum(orphans.values()),
            "reviews": sum(reviews.values()),
            "review_comments": review_comments,
            "max_number": max(numbers) if numbers else 0,
            "missing_numbers": len(missing(numbers)),
        }
        if a.expect:
            want = read_json(a.expect)
            for k, v in want.items():
                if k.startswith("_"):
                    continue  # a note for the reader, e.g. a known gap and its cause
                if k not in counts:
                    problems.append(f"expected file: unknown count {k!r}")
                elif counts[k] != v:
                    problems.append(f"{k}: the dump has {counts[k]}, expected {v}")
        if orphans:
            problems.append(f"orphan comment files (no such number in the dump): {sorted(orphans)}")
        before = None
        if a.before:
            if not a.forge:
                raise ValueError("--before applies to the comparison with the forge: it needs --forge")
            before = parse_instant(a.before)
        if a.forge:
            if not (a.repo and a.token_file):
                raise ValueError("--forge needs --repo and --token-file")
            with open(a.token_file) as f:
                token = f.read().strip()
            counts.update(compare_forge(Forge(a.forge, a.repo, token), numbers, comments,
                                        reviews, a.reviews, problems, before))
    except (ValueError, OSError, urllib.error.URLError, json.JSONDecodeError, KeyError, TypeError, AttributeError) as e:
        print(json.dumps({"ok": False, "error": f"{type(e).__name__}: {e}"[:300]}))
        return 2
    # Orphans are reported as a problem unless the expected file counts them: the slice-0
    # record has one, and an expectation of `orphan_comments: 1` is how a known one passes.
    if orphans and a.expect and "orphan_comments" in read_json(a.expect):
        problems = [p for p in problems if not p.startswith("orphan comment files")]
    print(json.dumps({"ok": not problems, "counts": counts,
                      "missing_numbers": missing(numbers)[:200], "problems": problems[:200]}))
    return 0 if not problems else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
