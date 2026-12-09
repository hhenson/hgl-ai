# Forge import: recorded results

hgl-ai#827, design §12.8 step 3 and §12.11. A record of the import check and the API probes,
which ran once (2026-12-03 and 2026-12-04). Two kinds of result, kept apart: **counts** of an
import, and **probes** of the forge's API. Neither stands in for the other.

The tools that produced them (snapshot converter, dump check, API spike, SQLite bench) were
finished one-offs, and no operating or recovery procedure uses them: backup, restore and
reconcile are `hgl-ai forge backup` and `hgl-ai forge reconcile` (docs/install-profiles.md). They
were removed in hgl-ai#1448; the last tree that has them is `44bf0a9d`.

## Counts (import of hgl-ai, operator's run of the check)

Reported by the operator on #827 (notes 19856 and 20131, check at `077b9f38`), on the converted
hgl-ai dump: `ok`, no problems.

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

Two runs of the `forge-api-spike` step (since removed) on linux192. First: `772f41e9`, build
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
(`ci/forge-sqlite-bench.py`, since removed; macOS) measured the engine alone at 208 to 224 commits a second.

After the second run the `resolved` probe was changed (`11f51eec`) and run a third time
(`7c861fba`, build `20261203-150359-60b7c8`, Linux, on main `f5af7d53`): `resolved` verified
(read) as above, `counter` verified (4, then 501), `openid` unverified (forge side as before),
`rate` verified (62, 175 and 44 writes a second at 1, 4 and 16 writers, no errors, p99 416, 264
and 1016 ms).
What the fleet does with an unresolved finding is a design question for FORGE-5: the API reads
it after a web resolution, setting it by the API is not shown, and the web page is the only
route that was seen to change it. The proposed FORGE-5 in #821 already describes a provider
record for this case.
