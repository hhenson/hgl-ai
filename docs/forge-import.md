# Forge import: archive check and API probes

hgl-ai#827, design §12.8 step 3 and §12.11. Two kinds of result, kept apart: **counts** of
an import, and **probes** of the forge's API. Neither stands in for the other.

## Tools

| Tool | What | Runs |
| --- | --- | --- |
| `ci/forge-snapshot-to-dump.py` | one repository of the slice 0 snapshot (#824) into Forgejo's dump format; reads only the snapshot, never GitHub; needs PyYAML | offline; step `forge-snapshot-convert` runs it on a synthetic snapshot |
| `ci/forge-dump-check.py` | counts and numbers of a Forgejo dump; `--forge` compares with the live forge, read only | offline; step `forge-dump-check` runs its fixture tests |
| `ci/forge-api-spike.py` | the four §12.11 probes on a disposable local forge | step `forge-api-spike` (Linux, `tool:forgejo`) |

```
python3 ci/forge-snapshot-to-dump.py SNAPSHOT/REPO DUMP/REPO OWNER REPO     # prints one JSON line of counts
forgejo restore-repo --repo_dir DUMP/REPO --owner_name OWNER --repo_name REPO \
    --units issues,labels,milestones,comments,pull_requests
python3 -I ci/forge-dump-check.py DUMP/REPO --expect expect.json [--forge URL --repo O/R --token-file F [--reviews] [--before SNAPSHOT_TIME]]
python3 -I ci/forge-dump-check.py DUMP/REPO --per-file | --lines reviews/N.yml     # to compare with another reader
python3 -I ci/forge-api-spike.py NEWDIR [--strict]
```

The converter builds `DUMP/REPO` beside itself and swaps it in only when complete, so a failed
run leaves an earlier dump as it was. It replaces an existing directory only if that holds the
mark the tool writes last (`.forge-snapshot-to-dump`), and never one that overlaps the snapshot
or its mirror; a dump made before the mark existed is removed by hand first. Its counts are what
it wrote: reviews of a pull request the snapshot lacks are listed under `dropped_review_groups`.

It needs the exporter's primary listings (`issues.json`, `pulls.json`, `issue-comments.json`,
`review-comments.json`, `reviews.jsonl`, all written even for an empty repository) and refuses a
snapshot without one, or with one that is not valid JSON, before touching the output; the
`missing-*` supplements and `reviews-pr-N-full.json` stay optional. The exporter writes
`reviews.jsonl` one row per visible pull request and stops at a failed page, so the converter also
requires a row for every pull request in `pulls.json` (an empty stream is right only when none is
listed): an emptied or cut-off stream is an interrupted export and replaces nothing. The bulk
query takes the first 100 reviews of a pull request and declares the total, so a row whose distinct
review ids are fewer than its `totalCount` (after `reviews-pr-N-full.json`, taken for a pull
request of more than 100, replaces the row's list) is refused too, naming the pull request. What
is written is that set: every review has an id and appears once (on the bulk page too, checked before the pages are compared), the full list holds every review
the bulk page had (a substituted id is a lost review), and a pull request has one row. The set is
reconciled with the rest of the input before anything is published: the distinct ids equal the
declared total (more is refused as well as fewer: take the snapshot again), a review id belongs to
one pull request in the whole dump, and a review is imported only if it is complete: a state the
importer knows with a submission time (a `PENDING` review is not submitted, is not imported and is
counted as `pending_reviews`; a submitted one with no time is refused). Every inline comment of an
imported pull request must name a review that is written or pending, and its own pull request; one
naming a review no row has (a review lost from the full list), or none, is refused, so its comment
cannot vanish with it. Comments of a pull request the snapshot lacks are listed in
`dropped_inline_comments`. Where the bulk page and the full list both describe a review, they must
agree on its state and on whether and when it was submitted; a full list that calls a submitted
review `PENDING` or drops its time contradicts the bulk page, and is refused rather than letting it
drop the review and its inline comments. A `PENDING` review that has a submission time is refused.

Everything a conversion sets aside lives in one private work area named for the exact output,
`.NAME.fsd` beside `NAME` (holding `lock`, `staging/` and `previous/`); no other path is matched,
so a sibling output, whatever its name, is never touched, and one conversion into an output runs
at a time. The area is used only when it is this tool's for this output: not a link, resolved
clear of the snapshot and its mirror in both directions, holding only `lock`, `owner`, `staging`
and `previous`, with an `owner` record naming this output (an area a killed run left with only its
`lock` is claimed). Otherwise, and when a `previous` there is not a finished dump, the run refuses
before cleaning or discarding anything. **Recovery contract:** the swap renames the old dump to `.NAME.fsd/previous` and the new
one into place; a kill between the two leaves no dump at `NAME` and the last complete one in
`.NAME.fsd/previous`. A reader that finds no dump but a marked `.NAME.fsd/previous` is looking at
an interrupted swap. The next run of the tool puts that dump back first, before it looks at the
snapshot, so a run that then refuses or cannot read the mirror still leaves the dump in place.
Once the new dump is in place the old one is renamed to `.NAME.fsd/discard` in one step and then
deleted; a run cut off in the deletion leaves `discard` (its mark may already be gone), and the
next run finishes it. A `previous` that is not a finished dump is never touched.

The check refuses a directory whose `repo.yml` is not a flat `key: value` mapping with a nonempty
scalar `name` (a comment, a null spelling, a block or a collection is not a name; an inline
` # comment` is not part of a value; a quoted name is any text, so a repository called `null` is
`name: 'null'`), or that uses what the check does not read (a flow collection other than `[]` and
`{}`, an anchor, alias or tag, a malformed block header, text after a closed quote, a quote left
open, an invalid escape in a double-quoted value, block-scalar lines indented less than the header
or the first line sets, a tab where a block scalar's indentation is still expected (at or beyond it a tab is content, and a first content line whose leading spaces set an inferred indentation may continue with a tab; a line of whitespace holding a tab is no blank line anywhere), content less indented than the leading blank lines that set an inferred indentation (the block is then empty, and a comment there is valid), a comment below the block's indentation or at column 0 that is followed by more block content, a block header with a comment not set off by a
space, a plain value holding a colon followed by a space or ending in a colon, or one starting with
a character YAML reserves; an indented `#` line is block content, not a comment). A block list or block mapping under an empty
key is read entry by entry by the same rules, with the entries of one indentation and never mixed
(a list entry may be `- key: value` with more pairs of its own). The check also refuses a
directory whose `issue.yml` or `pull_request.yml` is empty or not a list. An explicit
`[]` is an empty collection (a repository's files, a parent's comments or reviews file); a
zero-byte file is not a document.

The live comparison (`--forge`) counts everything the forge holds, and a forge goes on being used after
the snapshot. `--before TIME` (ISO 8601 with `Z` or an offset, the snapshot's time) compares only forge
records made at or before that instant, inclusive: issues, pull requests and comments by creation time,
reviews by submission time. Later activity is counted under `after_the_cutoff` and is no problem; a record
before the cutoff that differs from the dump still is, and so is a dump number the forge dates after it.
Without the option the comparison is the full one. Comments on pull requests are read from
`pull_request_url`, where the forge leaves `issue_url` empty. A forge answer that cannot be read (a time that is missing, null, not a string or not a time, a record that is not a mapping, a number that is not an integer) is the JSON error and exit 2, never a traceback; a review not submitted yet (`submitted_at` absent or null) is neither counted nor after the cutoff, and any other value (an empty string, zero, false, an empty list) is read and refused. (The operator's first live run, 2026-12-04, found
this and the need for the cutoff: #827.)

Exit of the check: 0 pass, 1 problems (JSON), 2 unreadable. The spike exits 0 once its
probes ran, so read its last line: `{"probe":"summary","results":{...}}` gives each probe
as `verified`, `failed` or `unverified`; `--strict` exits 1 on a `failed` one.

The converter is the operator's of 2026-12-03, the one that loaded the forge, changed only to
check its inputs and to name the orphan comments' issues (provenance in its header). The
snapshot itself is owner-only and is not in this repository. The scripts that take it from
GitHub (`github-snapshot.sh`, `github-snapshot-missing-gql.sh`) stay on the operator's branch
`wip/operator-forge-import-tooling`: they read the bot's credential from a host path and need
GitHub, so they are not tracked here.

## Counts (import of hgl-ai, operator's run of the check)

Reported by the operator on #827 (notes 19856 and 20131, check at `077b9f38`), on the converted
hgl-ai dump: `ok`, no problems. The fixture tests pass in CI; the real archive is the operator's
to run, not CI's.

| Count | Dump | Snapshot | Status |
| --- | --- | --- | --- |
| issues | 494 | 494 | match |
| pull requests | 326 | 326 | match |
| highest number | 822 | 822 | match |
| missing numbers | 2 (#18, #258) | 2 | match: unresolvable even for the bot |
| inline review comments | 1236 | 1236 | match; the scanner counted 1248 at `37d43d7f` (text that looked like list entries), fixed in `dfce8eb5` and confirmed on the real dump at `077b9f38` |
| comments | 3952 | 3953 | **known gap**: one comment belongs to an issue GitHub no longer resolves; the converter drops it as an orphan |

The snapshot's "3953 + 509" is one set: the 509 comments fetched one by one on hidden
issues are already in the 3953 (union by ID). The +131 reviews on #746 are inside the
1523 reviews. Orphan comment files in the dump: 0. An expected file marks the gap:
`{"comments": 3952, "_gap": "one comment on an issue GitHub no longer has"}`.

## Probes (a scratch Forgejo 15.0.12, loopback, SQLite WAL)

Two runs of the `forge-api-spike` step on linux192. First: `772f41e9`, build
`20261203-144820-fe7c89`; two probes broke on defects of the script. Second: `472cfeca`, build
`20261203-145933-fa9269`. A step that passes only ran; read the per-probe result. Scope of every
row: a disposable forge started by the step on loopback, its own scratch directory, no TLS, one
host. Nothing here says anything about the fleet's own forge.

| Probe | Question | Rule | First run | Second run (results of build `-fa9269`) |
| --- | --- | --- | --- | --- |
| `resolved` | can a review comment's resolved state be read, and set, by the API | FORGE-5 | `failed`: the script's CSRF parse broke | **unverified** (build `-fa9269`: the browser step stopped before any mutation, this release's login page names no CSRF token). Third run, `7c861fba`, build `20261203-150359-60b7c8`: **read verified, set by the API not shown.** `resolver` was `null`; four API write attempts answered 405, 405, 405 and 422 (a 405 is no such path; the 422 is the generic comment edit rejecting a body it does not know), none a resolve operation and none changed the state. The conversation was then resolved through the web route as a signed-in user (no CSRF token needed; the request carries its origin), and the API read `resolver` back as that user. What this shows: a state changed through the web page is read back by the API. What it does not show: that no API route can set it. The four attempts and the schema found none, which leaves setting by the API **unverified** (not shown), not disproved |
| `counter` | can the issue counter be raised by a supported means; is a number reused after a delete | FORGE-15 | `failed`: script defect (`restore-repo` form) | **verified.** After #3 was deleted the next issue was #4 (no reuse); after `restore-repo` of a dump holding #500, the next issue was #501 (raised) |
| `openid` | does the forge take an OpenID Connect source, and start the flow | FORGE-14 | `unverified`: an unreachable discovery URL is refused when the source is added | **unverified.** Forge side shown: source added, offered on the login page, 307 to the provider's authorize URL with `client_id`, `redirect_uri`, `response_type`, `scope`, `state` (no `nonce`, no PKCE parameters). No id_token was issued, so no sign-in completed, and the console has no provider endpoint |
| `rate` | API writes a second and errors at 1, 4, 16 writers | §12.11 | `verified`: 175, 159, 39 a second | **verified.** 113, 190, 41 writes a second, no errors, p99 126, 132, 1222 ms; about 0.012 a second is needed |

Read from the schema of 15.0.12, not run: a review comment has a read-only `resolver` field and
no path names a resolve operation; no endpoint raises the issue counter. Read from the console's
source: it is a relying party only and has no OpenID provider endpoint, so the console side of
FORGE-14 needs new work whatever the forge side shows. A SQLite benchmark
(`ci/forge-sqlite-bench.py`, macOS) measured the engine alone at 208 to 224 commits a second.

After the second run the `resolved` probe was changed (`11f51eec`): it records each write
attempt's answer, counts a write only when an attempt succeeded and the API then shows the
state changed, and signs in without a token (sending the page's origin). The third run
(`7c861fba`, build `20261203-150359-60b7c8`, Linux, on main `f5af7d53`) passed all three
steps `forge-dump-check`, `forge-snapshot-convert` and `forge-api-spike`; its probe results:
`resolved` verified (read) as above, `counter` verified (4, then 501), `openid` unverified
(forge side as before), `rate` verified (62, 175 and 44 writes a second at 1, 4 and 16 writers,
no errors, p99 416, 264 and 1016 ms). PyYAML 6.0.3 is provisioned on the macOS builder (owner-approved, q-28bafb44): there
`forge-snapshot-convert` passed 35 converter fixtures (build `20261203-172911-860e19` at `c996969a`,
and again in `-c6f8ac` at `ffb1b5fd`) and `forge-dump-check` passed 29 tests (build `-941a0b` at
`5f580e82`); `forge-api-spike` runs on Linux only.
What the fleet does with an unresolved finding is a design question for FORGE-5: the API reads
it after a web resolution, setting it by the API is not shown, and the web page is the only
route that was seen to change it. The proposed FORGE-5 in #821 already describes a provider
record for this case.
