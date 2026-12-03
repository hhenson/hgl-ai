# GitHub REST quota (hgl-ai#753)

One login's REST allowance is 5,000 calls an hour. A conditional request answered
`304 Not Modified` does not count against it (checked on the fleet login: the
`X-RateLimit-Remaining` of a `304` equalled that of the `200` before it). GraphQL has its own
allowance (#698).

## Measure

Every `gh` run of `hgl-ai` itself (`GhCli`) is counted by `hgl_ai_gh::meter`:

- caller: `<role> <command words>` (`controller gh coord`, `implementor gh land`), from the
  seat's role and the command's names only;
- stage: the coordinator part that made it (`batch conflicts tiers routing train backlog
  intake`), `-` elsewhere;
- call: `GET repos/:o/:r/pulls/:n/files?per_page`, `graphql Backlog`, `cli run view`.
  Owners, repositories, numbers, hashes, branches, query values and bodies never reach a key;
- outcome: `ok`, `not_modified` (free), `failed`.

Where it shows:

- `gh coord run`: top 12 keys and a total after each round, target `hgl_ai_gh::meter`, level
  `info` (on by default);
- `bridge run`: the same every 10 minutes;
- any short command: `HGL_AI_GH_METER=1 hgl-ai gh ...` prints `gh-meter` lines to stderr
  at exit.

Not counted: a seat's own `gh` CLI (`gh pr view` in a turn). Count it with `GH_DEBUG=api` in a
wrapper or from the seat's shell history, and add it to the table.

## Cut: conditional reads

`GhCli` keeps the last good answer and `ETag` of each plain GET whose caller reads the
body alone (`exec::get`, `get_raw`, `read_bounded` without pages; keyed by path and `Accept`)
and sends `If-None-Match`. A `304` returns the held answer. Every answer is GitHub's current
one, so a decision made on it is as fresh as on an unconditional read (PC-1). In memory only; at
most 1,024 answers, 1 MiB each, 24 MiB in all, least recently used out. A long-running process
(the coordinator, the bridge) gains; a short command starts empty.

- One read is one `gh` run, so the landing guard's check before a call is the check before
  every run. A `304` is answered from a snapshot taken when its request was made, never from
  what a concurrent read stored since; with nothing held it is a failed read.
- Not conditional: a read that follows pages (`get_pages`, `get_list`, `read_bounded` with
  pages). A `304` does not say whether the pages it links changed, and the retry that would
  settle that must pass the guard again. Each page is a full request.
- Keyed by a fingerprint of the runner's token; a runner without a token of its own (an
  operator login can differ between runs) is not conditional. A conditional request names
  `--hostname github.com` itself, so `GH_HOST` and the sign-ins in `hosts.yml` cannot send a
  relative path to another origin than a pinned one.

The bridge's pull-request lookups are now plain GETs with percent-encoded values, so they
revalidate too.

## Baseline, from the code (inferred, not live)

Per coordinator round (5 minutes minimum, so at most 12 rounds an hour), N = 60 open PRs, a
workload of 6 Ready PRs outside the train, 3 train cars, 2 waiting pre-checks:

| Source | Calls per round |
| --- | --- |
| train `admit`, per candidate (~21) | ~125 |
| train `step_existing`, per car (~22) | ~65 |
| pre-check drain, per waiting note (~20) | ~40 |
| train `ahead::schedule`, per car after the first (~17) | ~35 |
| everything else (prune, watchdog, survey, tiers, routing) | ~10 |

About 270 a round, 3,200 an hour: most of it re-reads of unchanged PRs, `main`, labels, events
and comments. That is not the 13,000 an hour seen on 2026-12-02 (2,203 in 10 minutes): the
rest is other callers (20+ seats' turns, the bridges, triage). Which, only the meter says.

## Savings

- Scripted GitHub (unit tests, a `gh` that serves ETags): 5 single-object resources over 4
  rounds, 20 reads, 5 cost quota; a change to one resource costs one read. Steady state of
  unchanged polls: 0. Paged lists are not covered (see above).
- Live: not yet measured. Read it from the meter after a day: `not_modified` against
  `ok` per caller and call.

## Not done

- Split identities, reserve and per-credential quota in the console (items 3-5 of #753); the
  credentials are the owner's.
- A verdict memo for a Ready candidate that fails the gate each round (train `admit`).
- Replace `pulls/N` and `git/ref/heads/main` polls with the round's GraphQL batch.
- A persistent cache across short commands.
- Revalidate paged reads (comments, labels, reviews, files, events), a share of the
  pre-check and tier reads: needs a retry that goes back through the `Gh` trait, so a guard
  checks it, when a `304` omits or changes the page links.
