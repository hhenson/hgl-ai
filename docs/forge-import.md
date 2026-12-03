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
python3 -I ci/forge-dump-check.py DUMP --expect expect.json [--forge URL --repo O/R --token-file F [--reviews]]
python3 -I ci/forge-dump-check.py DUMP --per-file | --lines reviews/N.yml     # to compare with another reader
python3 -I ci/forge-api-spike.py NEWDIR [--strict]
```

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

## Probes (a scratch Forgejo, loopback, SQLite WAL)

Not run yet: this table is filled from the step's summary line.

| Probe | Question | Design rule | Result |
| --- | --- | --- | --- |
| `resolved` | can a review comment's resolved state be read and set by the API | FORGE-5 | pending |
| `counter` | can the issue counter be raised by a supported means; is a number reused after a delete | FORGE-15 | pending |
| `openid` | does the forge take an OpenID Connect source and offer it at sign-in | FORGE-14 | pending |
| `rate` | API writes a second and errors at 1, 4, 16 writers | §12.11 | pending |

Read from the schema, not run: the API schema of 15.0.12 has a read-only `resolver` on a
review comment and no path that sets it; the console is a relying party only and has no
OpenID provider endpoint. A SQLite benchmark (`ci/forge-sqlite-bench.py`, macOS) measured
the engine at 208 to 224 commits a second against a need of about 0.012 a second: that is
the database, not the forge's API.
