# v3 contracts

Every boundary of v3 as a schema with examples (`design/v3/3-contracts.md`,
**contracts**). This file holds the conventions; `units/README.md` the rules while v3
is built. A contract only grows inside a major version, and an example is never
changed. A version that proves wrong gets the next number, and the old one goes as
[the version rule](#when-a-version-goes) says.

## A contract's id

Its name on the hub, with its major version:

| Kind | Id | Example |
| --- | --- | --- |
| Event | `evt.<unit>.<name>.v<N>` | `evt.builder.built.v1` |
| Request | `req.<unit>.<name>.v<N>` | `req.rules.set.v1` |
| Document | `doc.<unit>.<name>.v<N>`; a document's key is left out | `doc.tester.run.v1`, `doc.rules.v2` |
| Note | `note.<kind>.v<N>` | `note.assign.v1` |
| A unit's ways out | `override.<unit>.v<N>` | `override.lander.v1` |
| Command | `cmd.<unit>.<name>.v<N>` | `cmd.tree.list.v1` |
| File | `file.<unit>.<name>.v<N>` | `file.release.list.v1` |

A shape shared by every unit has a bare name in `common/`: `envelope.v1`, `reply.v1`,
`override.v1`, `override.v2`, `override-record.v1`, `override-part.v1`, `aside.v1`, `health.v1`, `up.v1`, `alive.v1`, `offer.v1`, `file.unit.v1`,
`file.lib.v1`, `file.hub.v1`, `binding.v1`, `key-token.v1`, `progress.v1`, `work-pass.v1`, `wait.v1`. A `unit.toml` names ids. The example names of page 5, such as
`bridge.seat.v1`, are read as ids: `evt.bridge.seat.v1`.

## When a version goes

1. A unit writes one version of each event and document, and accepts at most two of a
   request, command or override. No version is chosen by content.
2. A new version stands alone: no `$ref` to another version of its own id, and it has every
   way, kind and field still in use of all the versions that it replaces, not of the last one
   alone. A version with the new way alone keeps the older ones in use for good, since the way
   then picks the version. What versions share is a contract of its own, such as
   `main-asked.v1`.
3. A change-over is four landings, each alone:
   1. Contracts add `v<N+1>`, with its own examples.
   2. Every reader takes `v<N>` and `v<N+1>`.
   3. The writer writes `v<N+1>`. `checks units` must refuse this while a reader lacks
      `v<N+1>`. Deploy must refuse to roll the writer before those readers are installed;
      it holds each installed `unit.toml`.
   4. Each reader drops `v<N>` once the hub holds none. For an event that is at most the
      stream's age; documents the writer rewrites at its roll. A unit's tests that load
      `v<N>` by its id go then too.
4. The next contracts change deletes `v<N>`. Across all `unit.toml` an id never has more
   than two versions named.

Contracts older than this rule may break 1, 2 and 4. The next version of such an id meets 2
when it is published, and replaces all the older ones. The units meet 1 and 4 at the end of
its change-over, when each reader has dropped all of those. Where more than two versions would
be named on the way there, that id first needs a ruling of its own, stated here.

Two exceptions, each by a ruling of the operator:

- By the rulings on hgl-ai#8414 (q-0b1599e3) and hgl-ai#8972 (q-f28b83f2) `evt.watcher.stall`
  may stand in v2, v4, v6, v9 and v10. The hub holds v2 alone: a count of `EVT` on 2 January
  2027 found no event of v4, v6 or v9, whose watcher was never installed. So the readers drop
  v4 and v6 as they take v10 (hgl-ai#8972, hgl-ai#8973). The watcher then writes v10 alone, and
  v4 and v6 leave this exception (hgl-ai#8970). v2 stays until 14 days, the age of `EVT`, after
  that watcher is installed. `units/checks/version-exceptions.tsv` carries the row for
  `version-limit`. hgl-ai#8518 records the date, deletes the old versions and then removes this
  exception and that row.

- By the ruling on hgl-ai#8448 (q-02b5e38d) work of main has a version of its own of
  `doc.builder.build`, v7, and of `evt.tester.run`, v4. Other builds and runs keep theirs.
  hgl-ai#8517 ends it.

Enforced today:

- `checks contracts` refuses, as `version-in-use`, to delete a version that a
  `unit.toml` names or a schema refers to. It does not see a test that loads an id, so
  search `units/`, `kit/` and `integration/` for the id before deleting it.
- `checks contracts` refuses, as `own-version` (against the base), a new schema with a
  `$ref` to another version of its own id, or a new such reference in an existing schema.
- `checks units` refuses, as `version-limit` (against the base), a change that adds a
  version of an id while all `unit.toml` together name more than two, unless
  `units/checks/version-exceptions.tsv` lists the id and every version it may stand in.
- `checks units` refuses, as `reader-behind` (against the base), a unit that adds a newer
  version of an id (whether or not older versions stay in `provides`) while a unit that
  consumes an older version lacks the new one, or drops a version in favor of a newer one
  while a consumer takes no remaining provided version.
  For a request, command or override, which the provider accepts, adding a newer version
  alongside an old one passes until the old version is dropped.
- Deploy holds the roll of a writer whose `unit.toml` no longer provides `v<N>` while
  another unit's installed or kept version consumes it, also one that takes `v<N+1>` too.

Required and not built yet: Deploy's refusal of landing 3 (hgl-ai#8240).
Deploy's hold is not its refusal: it does not ask for `v<N+1>`, and it stops the order
above.
Until Deploy's refusal is built, the author shows in the pull request of landing 3 that
every reader of `v<N+1>` is installed.
Review covers the rest.

## Its files

```
contracts/<unit>/<id>.schema.json
contracts/<unit>/<id>.examples/ok/*.json     every reader accepts each
contracts/<unit>/<id>.examples/bad/*.json    every reader of this version alone refuses each
contracts/<unit>/<id>.examples/reader-bad/*.json   the schema accepts each, and a reader that uses the field refuses it
contracts/<unit>/hub.toml                    the unit's rights on the hub
contracts/seat/vendors.toml                  the seats and their vendors (`file.seat.vendors.v1`)
```

Every contract has at least one `ok` and one `bad` example. A `bad` example breaks one
thing, which its file name says. Each example stands alone, but the kit sends a
unit's `ok` request examples on one hub, so an id names one thing across them
and the same build id always means the same build.
A reader that takes two versions under one key, such as `doc.state.host.v1` and `.v2`,
refuses a value only when it is invalid under both. A `bad` example of one version may be
valid under the other, and such a reader accepts it: `main-with-string-user` and
`task-with-forged-seat` of `doc.state.host.v2` can pass v1. That holds only for a value that
does not name its version. One that does, such as a `doc.builder.build` with `v` 7, is held to
that version alone, and what v7 refuses is refused even if v5 would take it.
No contract tool runs the optional `reader-bad` examples. The tests of the
unit that reads the field exercise them.

Where two versions share a document's key and the value does not name its version, a reader
of both refuses a `bad` example only if it is bad as each version.

## The schema

JSON Schema 2020-12, in these words only: `type`, `properties`, `required`, `items`,
`enum`, `const`, `pattern`, `minimum`, `maximum`, `minLength`, `maxLength`, `oneOf`,
`$ref` (to a file under `contracts/`, by a path relative to the schema),
`description`, `default` (a note: no check reads it and no reader fills it in), and
`additionalProperties` with a schema, for a map: v2's types have
maps, and a map stays a map. `$schema` is at the top. Never `additionalProperties:
false`: a reader ignores what it does not know. Require only what a reader cannot act
without, so that a later fix is an addition.

### Integers

Where a schema says `integer`, a writer spells the number with digits alone, after a `-`
if it is negative: `12`, not `12.0` or `1.2e1`. Most readers need that: they refuse the
other spellings as they refuse a wrong type, and do not round or convert them.

These fields are the exception. Their own readers take every spelling of a whole number,
so `2.0` is two, and go on doing so in this major version:

- `times`, how often a test runs, in the asks, events and documents of builds and test
  runs, where the builder, the tester or the bridge reads it;
- `largest`, `reopen_after` and `wait` under `watcher` in `doc.rules.v2`, as the watcher
  reads them.

Another reader of the same message may still refuse it, so digits alone are safe there too.

JSON Schema 2020-12 goes by the value, and so does the kit's checker
(`testing::schema`): for the type `integer` it takes `12.0`, and the field's other words,
such as `minimum`, hold as for `12`. So a pass there does not show that each reader takes
the message. An example that only its spelling makes wrong is no `bad` example. It is a
`reader-bad` one ("Its files"), for a reader that refuses it.

### Lists of values

A list of values is closed unless it is written as open; nothing marks a closed one.

- **Closed:** an `enum`, a `const` or the branches of a `oneOf`. A new value or branch needs
  the next major version, since a reader with the old schema refuses it. A closed list
  becomes open only with the next major version, for the same reason. A branch beside one
  that matches everything only rules out, so it is no new value.
- **Open:** a `string` with a `pattern`, never an `enum`. Its `description` names the known
  values in these words: ``Open list: `a`, `b`; a reader takes any other as "other".`` An `ok`
  example has a value that is not among them.
- An unknown value never counts as a pass, a permission or an end. A list that a gate, a
  right or a landing decides by stays closed.

`checks contracts` holds the first two (`closed-list`, `open-list`); the third is the
author's and the reviewer's.

A contract that holds state of a task or of a worker says which of the two levels it is
of, in its top `description`: `Level: the task's.` or `Level: the model's.` (page 3,
"What holds for every contract", point 6). A seat, a repository or a host that stands in
a subject or a key is written part by part, each part in `key-token.v1`.

A contract's first version takes its fields from v2's type where there is one, and
its `description` names that type, the fields added and the fields left out. A
pattern is v2's check of that field.

## Reserved unit names

No directory under `units/` or `libs/` has one of these names. Where a contract holds a unit,
each stands for a part of a repository that is not under `units/`:

| Name | What it is |
| --- | --- |
| `kit` | `kit/` |
| `contracts` | `contracts/` |
| `repository` | A repository without `units/`, whole. In one with `units/`, the paths outside `units/`, `kit/` and `contracts/` that the owner's landing settings give it (`file.lander.landing.v1`, `paths`). |

The unit `repository` has its `recipe.toml` and `tests.toml` at the root, and both name
`unit = "repository"`. It has no `unit.toml` and nothing is deployed from it. Every
repository may have one, so its name says which unit only together with the repository's.

## What a schema describes, and what an example is

- **A message on the hub** is `{"env": ..., "body": ...}`. `env` is `envelope.v1`. A
  message's schema describes `body`, and an example is a whole message, whose `env`
  is a valid envelope with the message's kind and major version.
- **A document's** schema describes its value, and an example is a value.
- **A command's** contract gives the arguments, the request file, the JSON result and
  the exit code (0 done, 1 failed, 3 a gate is not met, 10 the hub cannot be
  reached), with examples of each.
- **A file's** contract is a schema of the file read as JSON; an example is a file so
  read.
- **A part of a message** (`envelope.v1`, `health.v1`) is described and exemplified as
  that part.

**The rule a tool applies:** an example whose top level has exactly the two keys
`env` and `body` is a whole message: its `env` is checked against `envelope.v1`, and
its `body` against the schema. Any other example is the value itself, checked against
the schema. The `description` at the top of each schema says which it is. For the
common shapes:

| Id | An example is |
| --- | --- |
| `envelope.v1` | the value of `env`. A control seat is named by its name, and a worker and a topic by their parts. |
| `reply.v1` | a whole message: a reply |
| `override.v1`, `override.v2` | a whole message: `req.<unit>.override` |
| `override-record.v1` | a whole message: `evt.<unit>.override` |
| `override-part.v1` | the value of `doc.<unit>.override-part.<request>.<side>.<n>` |
| `aside.v1` | the value of `doc.<unit>.aside.<id>` |
| `health.v1` | the value: a reply's `value`, or `<command> health --json` |
| `up.v1` | a whole message: `evt.<unit>.up` |
| `alive.v1` | the value of `doc.<unit>.alive.<host>` |
| `offer.v1` | the value of `doc.builder.offer.<host>`, `doc.tester.offer.<host>` or `doc.bridge.offer.<host>` |
| `file.unit.v1` | the value: `unit.toml` read as JSON |
| `file.lib.v1` | the value: `lib.toml` read as JSON |
| `file.hub.v1` | the value: a `hub.toml` read as JSON |
| `binding.v1` | the value: a worker's binding, a part |
| `key-token.v1` | the value: one part of a key, a string |
| `progress.v1` | the value: the body of an `evt.<unit>.progress` |
| `work-pass.v1` | the value of `doc.<unit>.pass.<schedule>.<repo>.<tick>` for a daily job |
| `wait.v1` | the value of `doc.<unit>.wait.<item>` |

## The hub

- `evt.>` is one stream and `note.>` another (`common/hub.toml`). Each gives a message
  its place: the stream and a number there that only rises. Order is the hub's, not
  the envelope's `time`.
- A request is `req.<unit>.<name>`. The hub keeps it until its unit has taken it, and
  the reply (`reply.v1`) returns on the subject that the envelope's `reply` names. A
  reply's kind is the request's with `reply.` for `req.`. On NATS the kit keeps
  requests in the work-queue stream `REQ` (`req.>` and `_req.>`) with no age limit.
  Each instance reads two durable consumers. The unit's shared consumer
  `req_<unit>` takes requests that name no host. The other takes requests
  addressed to the instance, including those passed on to it. Each request stays
  until acknowledged, and one taken but not acknowledged comes again.
  The original ask's `Nats-Msg-Id` is `<kind>:<id>`, so asking again under the
  same kind and id stores nothing new for as long as the hub keeps a reply (a day by
  the kit's layout, `reply_age_seconds` on an installed hub), even if the host changes.
  A pass has its own `Nats-Msg-Id`, `pass-<seq>-<moves>:<kind>:<id>`, using the original
  `REQ` sequence and `env.moves` (for example, `pass-42-0:<kind>:<id>` for request 42 on
  move 0), and carries that original sequence in `Hgl-Request-Sequence`.
  The reply goes to the stream `REPLY` on `_reply.<unit>.<asker's public key>.<digest of
  kind and id>`: one subject for every ask under the id by that key, also tagged with
  `Hgl-Request-Sequence` for the original `REQ` sequence.
  Only the unit publishes on it, and only an identity of that key may make a reader of it.
  Only the last reply on that subject is kept for the reply window.
  An ask again under the id by the same key matches a stored reply only when its
  `Hgl-Request-Sequence` equals the `REQ` sequence of the ask's record (or when the header
  is absent on an untagged legacy reply from an older program, which is judged by its
  content binding alone).
  A reply tagged with another sequence — for example, a stored reply tagged 41 when the ask
  stored record 42 — is skipped even on the same reply subject with the same key and id,
  and a malformed `Hgl-Request-Sequence` header is ignored as unreadable.
  The builder removes the bytes of an artifact sooner (`req.builder.artifact`). The kit's layout
  makes both streams; `common/hub.toml` names neither.
- `doc.<unit>.<key>` is key `<key>` of the bucket `doc_<unit>`, and its revision is the
  bucket's.

## Receiver answers

Install and lander validate `receiver-answer.v1` against its schema before using
the answer. Both refuse an invalid `source.moved`.

Forge produces the answer. Its answer deserialization is used to replay examples
in tests, so the running receiver does not need to reject incoming answers. The
typed replay drops `moved` and fails the new examples until the receiver change
in hgl-ai#6881 adds and validates the field.

## Placed Ready recovery

Keep `doc.tester.run.v2` and `doc.builder.build.v2`. The optional
`ready_budget` adds evidence to the existing `ready_rebuild: true`
fence. With no such object, use the absence rule after peer grace
and the ordinary recovery candidates. Never infer a budget from reason
text or treat a malformed object as absence.

Only the placed tester may report a budget refusal. Before any step
starts, check the frozen release plan and its recipe revision. Among
selected runnable steps with an explicit `memcap_gb`, take the largest
limit and convert it to bytes with checked arithmetic. If it exceeds
the total pool, report that step and limit. For ties use the first in
plan order. A default limit, a skipped step or temporary contention
cannot trigger this fence. Record the refusing host, step, required
bytes and total pool in force at refusal. Write the report, flag and
`not-run` end together at the current run revision. Keep the original
event and ask. A lost revision requires a fresh check. A result, newer
claim, cancellation, closure or replacement defeats the write.

This refusal is an exception to the result-row rule in
`file.tester.tests.v2`. For a planned repository Ready, copy the
complete build `test_plan`, including runnable and skipped entries.
The run may have empty `steps` or only the plan's skipped rows.
The runnable entries have no results.

Builder checks the run against the placed pass, including the event,
original ask, recipient, head, test plan, task life and absence of a
result or cancellation. For a budget report require `ready_rebuild: true`,
`status: not-run`, `ended_at` and a reason. Reject a run with `tests`
or a row in `steps` for any step that ran. Only skipped rows may appear.
Reject a replacement, reused result or note owed on the run. Require
the refusing tester to match the run host, builder and placed host.
The recorded limit must exceed the pool. Before writing `replaced.by`
and `ready_run`, read the placed build's `artifacts/pack/tests.toml`.
For a remote pack, send `req.builder.artifact` to the placed host
with the build id and that path. Hash the exact file bytes with SHA-256.
Read the first eight digest bytes as an unsigned big-endian integer
and shift right one bit. Compare with the run's `recipe_rev`. The
build's revision covers its own recipe serialized as JSON.

Apply the frozen plan and the same selection and tie rule as Tester.
Require `ready_budget.step` and `required_bytes` to match the recomputed
step and limit. Reject mismatches. Only an unlinked fence waits for
the exact recipe. The durable link proves this check to every Builder,
including after restart. Recheck the fence, source, task and candidate
pair without reading the recipe again. The report stays fixed across
restarts and later pool changes.

Use `replaced.ready_run` and the single winning `replaced.by` under the
original ask for either cause. For a budget refusal, filter the ordinary
live pairs before ranking and recheck the chosen pair before accepting
the rebuild. Exclude the refusing tester even if its pool grows. Require
the candidate tester to be live by its `alive.v1`. Read the current
`doc.tester.resources.v1` for that host. Require a matching `host` and
`in_force.pool_bytes >= ready_budget.required_bytes`. A missing row,
null `in_force` or null pool cannot qualify. Ignore the age of the row
and of `in_force.since`. If the pair stops qualifying, choose again.
When none fits, keep the same obligation pending. Recheck the fence,
source and task before starting. Rebuild locally with the same request
and a backlink. Only the live successor can answer the ask.

In `doc.tester.run.v2.examples/ok/ready-fenced-after-budget.json`,
host-b refuses 32 GiB on 24 GiB. Another eligible host with exactly
32 GiB qualifies. If its pool drops to 24 GiB before acceptance, wait
for a qualifying pair. In `ok/ready-budget-repository.json` the plan
selects `unit` at 32 GiB and `integration` at 48 GiB. Report 48 GiB
so the rebuild can serve both. Reject the 32 GiB report in
`reader-bad/ready-budget-smaller-step.json` against that same recipe.
In both examples `recipe_rev` 7 stands for the test recipe digest.
Reader tests substitute the digest of their own packed recipe.

Grant Builder the `req.builder.artifact` right before deploying the
Builder reader. Deploy all readers before enabling Tester to write
`ready_budget`.
Every Builder that can select, accept or recover the work must enforce
the filter and preserve the fence. Readers following the ask must
recognize both causes. Keep the writer disabled while any older Builder
can recover the run, since it would ignore the added field. Keep those
readers in service through recovery of outstanding budget fences.

## Compiling a gate and running named programs

Use `req.builder.run.v3` only once the builder and readers understand the new
record and event. A v2 reader could ignore `compile_only` and start release
tests. A v2 successful gate event requires that handoff.

The lander sends `compile_only: {}` for compilation and packing alone.
In `compile_only.quick_steps` it can also name recipe steps and built-in
checks that the builder runs for this repository's ordinary gate.
A failed step or check fails the build. The initial reply
acknowledges the build id. The builder records the result in
`doc.builder.build.v3` for unreserved compile-only work or
`doc.builder.build.v4` for work with `compile_only.keep`. It publishes
`evt.builder.built.v3` in either case. Only a successful
compile-only gate carries `proof` set to `compiled` for its `tree` and
`base_sha`. Omitting `compile_only` keeps the ordinary gate.

For stack work, the lander supplies `compile_only.keep` with a unique stack
generation id and a UTC deadline. The first member starts a fresh
generation. When a member joins at the end, build it under the current
tip's generation and keep all earlier packs. When
a member leaves or its head changes, assign a fresh generation from that
position up. A move of the base gives every position a fresh generation.
Prefixes below a change keep their generations and packs.
The deadline must be after acceptance and at most 24 hours from it.
Before reporting `compiled`, the builder durably reserves
the test pack under its build id through that deadline. If it cannot reserve
the full pack, the build fails. The event and record copy the reservation
scope. The builder preserves the reservation across restarts and ordinary
artifact pruning. For `reused.from`, reserve the bytes of the build that
did the work until the last reservation on those bytes ends. Builds without
`keep` use ordinary artifact retention.

When a reservation loses its last live stack, including when the stack
lands or is discarded, the lander sends `req.builder.release-pack.v1`.
The lander sets `env.host` to the owning builder's host from the build
record. The builder refuses a release without that target.
The reservation ends on release or at the deadline, whichever comes first.
The builder records the first end in `doc.builder.build.v4.reservation_ended`
even if the build is still in progress, and preserves it on every later write.
Release is idempotent. Return `done` once the end is durable, including on
repeats. If the build record is already gone, return `done` only when that
reservation can no longer take effect. Refuse a known build and stack
mismatch. An ended reservation cannot be revived by retry or by late build
completion. An early release ends retention without changing the build's
compile result. After the end, ordinary pruning can reclaim unreserved bytes.

For stack diagnosis, send `req.tester.programs.v2` with the build id,
exact checkout root tree, program names and the generation recorded for
that build. The tester checks the build record and compiled proof before
obtaining the pack. A reservation is live while `compile_only.keep.until`
is in the future and `reservation_ended` is absent.
A tree or stack mismatch is refused with a reason. If the reservation
has ended or the pack is gone, reply `refused` with a reason and
`value.kind` set to `build_not_kept`. Verify the requested pack before
starting any program. Once the tester has copied it, the run can finish
even if the reservation ends. The v1 request remains available to its
existing callers. Both versions answer with `reply.v1` and
`programs-answer.v1` as its value for a completed run. Each requested
name gets one result.

After a stack test fails, the lander requests the failed programs in
parallel at every member's kept prefix.
It matches answers by request id and build and compares each program at
adjacent positions in merge order. A pass immediately below a failure
identifies the member that introduced that failure. At the first member,
a failure on its own build identifies that member. One round finds every
visible pass-to-fail transition, including multiple transitions for the
same program. A fail-to-fail pair leaves the later member unresolved:
an earlier failure can mask an independent failure in that member.
To resolve it, rebuild the remaining stack after removing the identified
changes and run the gate again. Missing packs, missing results and
`not_run` also leave comparisons unresolved. The results are findings.
Neither the compile proof nor the named results
satisfy `tested` or authorize landing.

Enable scoped requests only after the builder honors reservations and
release and the tester checks v2 scope. Keep legacy readers and their
examples through rollout.

## Full gate from a kept compile

Only the lander sends `req.builder.gate.v1`. The owning builder can
serialize acceptance with release, expiry and pruning of the actual pack,
including bytes behind reuse. Set `env.host` to that builder and copy the
compile request's `about`. The lander saves the exact request before sending.
If no answer arrives, it retries under the same envelope id.
As in the kit's request binding,
exact agreement excludes `env.time`, `env.until` and `env.reply`.
The lander checks the current stack position
under its queue lease before asking. Serialize invalidation with admission
by ending the old reservation with `release-pack` before publishing a
generation change. Recover pending releases before admitting more work.
An already accepted run may finish but cannot prove a different position.

### Admission and examples

Start with `compiled-kept.json` in the v4 build and v3 built examples.
Send `req.builder.gate.v1.examples/ok/kept.json` while the reservation is
live. The builder checks the authenticated sender and target, original
request, successful build record and matching published event. Require
the same keep, compiled proof, head, base, checkout tree and platform
throughout, including the actual pack producer's tree and platform.
Verify the whole pack before acceptance.

Derive the ordinary full gate from the recipes at that tree and base,
including platform filters, train steps and release cuts. Check both
recipe revisions and every build result required by that gate, including
mandatory checks and packing. When compiling ahead for a full gate,
the lander sets `full` to true and names only the required runnable
extras beyond compile and pack in `compile_only.quick_steps`. Leave
trigger-skipped steps out of that list. Where the ordinary gate runs the
builder's built-in checks, include `checks-change`, `checks-contracts`,
`checks-units` and `checks-literals` there too. See
`req.builder.run.v3.examples/ok/kept-with-checks.json`.
The builder must support these names before the lander sends them.

For a kept full gate of the unit `repository`, the builder uses the
ordinary full repository planner before executing the compile. Keep
`compared` equal to `base_sha` and preserve the ordinary build rows in
both the build record and the published event. Include path selections
(`full` or `nightly` for a release cut), skipped rows with their exact
`trigger_skip`, and ordinary scheduled or synthetic packing. A skipped
row requires no command. Naming only runnable extras must not erase it.
Admission refuses missing or different evidence with `wrong_plan`.
It cannot add results or repair the event.

Compare `plan` in recipe order with the expected test
rows, including exact trigger skips for repository work. For other units
use the ordinary whole release list (omit night-only steps). No path
reduction, deferred step, empty plan, subset or extra row qualifies.
The caller cannot select commands.

Before admission checks, a late request, a reused id naming another
request or an invalid body gets `reply.v1` with `state` set to `refused`
and a reason alone. See `gate-answer.v1.examples/ok/late.json`.
A late refusal decides nothing. The builder persists no decision for it.
The hub can return the stored late reply for the lifetime of the pack.
After that refusal the lander saves and sends a request for the same
scope with a new envelope id and a new `until`. The build id stays
the same, so an existing handoff still leads to the same run.

These are independent examples of builder admission refusals. Change one condition
of the example above and use the request id in the corresponding
`gate-answer.v1.examples/ok` file. Reply `refused` with the reason and
`value.kind`. Start no work and emit no test result.

| Condition | Kind |
| --- | --- |
| Missing target or another host | `wrong_host` |
| Missing, failed, replaced or unreserved compile | `not_compiled` |
| Change unit, repository, PR or head | `wrong_scope` |
| Change one digit of the root tree | `wrong_tree` |
| Change one digit of the base | `wrong_base` |
| Use stack-43 or release stack-42 first | `stale_stack` |
| Change Linux to macOS or x86_64 to aarch64 | `wrong_platform` |
| Set `env.time` to `20261219T163959Z` and `env.until` to `20261219T164500Z`. Take the request at the pack deadline `20261219T164000Z`. | `pack_expired` |
| Remove the reserved crate-lists executable | `pack_missing` |
| Empty the plan, omit crate-lists, change a revision or lack a required build result | `wrong_plan` |

### One run

Admission, release, expiry and pruning of a pack take the same lock of
the owning builder, also when several builds share the bytes. Admission
holds it from its check of the reservation until its write has returned.
The reservation must be live once admission has the lock:
`reservation_ended` is absent and the builder's clock is before
`keep.until`. It then counts as live for this admission, however long
validation and the write take. Commit the immutable `gate` in
`doc.builder.build.v4` by revision. If the revision has moved, repeat the
checks on the new record, except the clock. A `gate` committed after
`keep.until` is valid, and no reader refuses it for its time. This write
both pins the bytes for the run and hands the work to the tester. Store
the entire request, original built event id and a fresh run id.
Preserve the handoff on every write.
Only then answer `accepted`. See `gate-accepted.json` and the answer
examples `accepted.json` and `asked-twice.json`. Sending the same request
twice, even concurrently or after reply expiry, returns run
`20261218-164510-a70106` twice. A cached reply may be identical.
Check existing admission before checking expiry on replay. A new
envelope for the same scope also finds the same run. Never overwrite
the first admission or use it to answer a different scope. Persist
the builder's admission refusals by request id across restarts.

A passed `keep.until` alone never deletes a pack. The builder first
records `reservation_ended` by revision. It deletes the bytes only when
every kept build that shares them has a recorded end and none has a
`gate` whose run has not ended. A `gate` write left over from before a
restart is then either found in the record or fails on the revision.

The tester watches build records and reconciles existing handoffs on
startup and after gaps. The compile event alone starts nothing. Check
the handoff against that event and record. Claim the named run by
create-if-absent in `doc.tester.run.v2` before executing. Only the
claimant starts work. Preserve the built event link in `asked.event`.
For `repository`, the tester takes the plan from the build record's
`gate.request.body.plan` on execution and recovery. Copy it unchanged
to `doc.tester.run.v2.test_plan` on claim and require equality on
recovery. Never fall back to an unplanned release. Keep `full` true.
Report one result per plan row in the run and verdict, including
`skipped` with the exact `trigger_skip`. Omit `test_plan` from the
verdict and from runs of other units.

Verify the fetched pack and recipe against the admission. Execute the
ordinary full release once, with purpose `gate`. Recover by run id,
resume observation of running work and replay pending publication with
the original event id. Never relaunch uncertain work. If execution
cannot be recovered, fence it and report `evt.tester.not_run.v1`.
On restart the builder restores pins before pruning. Release this pin
only after the matching run durably ends, including cancellation or
non-execution. Neither an early release nor the keep deadline drops
this pin. The pin grants no new admissions or diagnostic runs.

For a run started by this handoff the tester refuses both `again`
and `fresh`. Explain that the handoff authorizes only its original
run and another run needs a new kept build. Even after the run ends,
asking again for the same scope returns the original run id. The
lander reads the run record. A `not-run`, `stopped` or replaced run
ends use of that handoff. None counts as a failed test. For a gate
still needed, the lander requests a new kept compile with a new build
id and gates that build. It may restate eligible work by `reused`.

### Proof and rollout

See `kept-gate.json` in the v2 run and v1 verdict examples. The tester
reports the actual results of both steps against the original build.
Keep the ordinary verdict, completion, replacement and reuse checks.
No second built event is published.

The `kept-repository.json` examples in the v3 built event, v4 build
record, v2 run and v1 verdict show a pull-request gate. The path-filtered
compile records `selection` of `full`. The main-only build step is
skipped without being requested. The night-only test remains in the
handoff plan and has a skipped row in both results.

* Lander and Forge receiver read built v3 alongside v1 and v2. The
  receiver currently requires a v2 build request and `test.release`
  in train work. For a kept compile only, require the v3 request,
  matching v3 event and v4 record with the accepted handoff instead.
  Bind that record revision and check the run id, built event id,
  request scope and both recipe revisions. Use the handoff plan where
  repository checks expect the build's test plan (v3 forbids top-level
  `test_plan`). Require the repository run's `test_plan` to equal that
  handoff plan. Recompute the same full gate and check every build and
  test row, tree, base, platform and underlying producer as usual.
  A missing handoff, finding or compile proof alone never suffices.
* Tester keeps the ordinary handoff for ordinary events. Rules matching
  built events read v3 summary fields and distinguish compilation from
  a gate verdict. Console reads v3/v4 build records for status and links
  the run by id. State reads built v3 alongside v1 and v2 and reports
  a successful compile as compilation only. Only a matching test
  verdict can show a passed gate.
* After designer agreement, implement builder admission and tester
  recovery, including builder read access to run records. Install
  readers including the receiver before enabling lander requests.
  Retain legacy readers. Ordinary gates, nightly requests and named
  program findings keep their existing behavior.

## Ready on current main

The builder publishes a merged Ready as `evt.builder.built.v4`. It keeps the
author's commit in `head`, records the main commit selected at build start in
`base_sha`, and puts the merged root tree in `tree`. A Ready built from the
head alone omits `base_sha`. Ready work uses `worktree: false`.
The tester takes those artifacts from the build and copies `head`, `base_sha`
and `tree` into `evt.tester.verdict.v2`. State uses the result for the
asking seat and checks the verdict against the build it names. A merged
Ready still counts for Ready only.

Deploy the readers of the new majors before publishing merged Ready results.
The tester needs built v4. State, release and deploy need both new majors
to accept the events. The gate proof readers in lander and the forge receiver
also have version checks.
Keep publishing their existing versions for artifact, gate and release work.

If the merge conflicts before the build starts, the builder puts `conflict`
in `evt.builder.not_run.v1`. It records the attempted `head` and `base_sha`
and the conflicting paths. State and coordinator can read it when reporting
the failure. A consumer unfamiliar with `conflict` treats the notice as
before, using `reason`. Readers that understand it check the Ready purpose,
that no build started, and the path count, order and uniqueness.
`reader-bad` examples exercise these reader checks, which the schema
vocabulary cannot fully express.

## The complete artifact inventory

A build's `artifacts/@artifacts.txt` is the complete inventory of its kept artifacts,
in the build's artifact directory: UTF-8, one path for each line, covering every step
and failed attempt. The builder refuses to keep an artifact whose name has a line
break. In a builder's `summary.v1` the first paths of each list stay, at most the
builder's setting. `artifacts_total` is present only where that list is cut and gives
its full count; without it the list is whole, as before. A tester's list is whole and
has no inventory file. `req.builder.artifact.v1` serves the inventory by its fixed
name and each artifact path in it, in the existing byte ranges. There is no new
message kind. Paths under `artifacts/<step>@first/` are failed attempts': the builder
keeps and serves them too, and a reader that fetches the pack leaves them out.

An old record stays valid. An old reader of a cut record sees the listed prefix but
misses the other names. Only where `artifacts_total` is present does a reader that
needs a path outside the short list read the inventory first; without the field the
list is whole and no file is read. A reader that shortens a list further takes the
full number from `artifacts_total` where it is present. Install those readers in
Tester, Deploy, Builder (including pack verification), Roles (including prompt
shortening) and Bridge (including the shortening of earlier notes) before the builder
starts cutting lists. Writing the inventory without cutting is safe at any time.

## An author's own build that did not run

`note.build.v2` and `note.test.v2` tell an implementor that its own `iterate` build, or the tests planned with it, did not run, and why (hgl-ai#7373).
A pass or a failure stays v1 of either note.
Each v2 note ends the wait of its ask, so the author can put the cause right or ask for the same build again.
For Ready, a gate, a run asked for directly and every other role, a build or a run that did not run still gives no note.

Deploy the readers first: the bridge, which ends the wait, roles, which shows the reason, and state, which drops the wait that it shows.
A bridge or roles from before v2 refuses the notes, and the wait would stay.
Then the builder and the tester send the notes.
They write `note_owed` in the record of the build or the run with its end, so that the bridge lets no assignment end the wait before the note does.
A record without it, from before they send, leaves that rule as it was.
Last, the coordinator stops asking for such a build or run again.
If it stopped before the notes are sent, the author would get neither a new try nor a note.
Until it stops, it asks nothing once the bridge no longer lists the ask.
If it asks again before the note is admitted, the bridge refuses that note, since a later attempt is in force, and the new attempt sends its own.

## Steps that an author names

Which steps an `iterate` build runs (`req.builder.run.v2`, hgl-ai#7868):

| Build | Steps |
| --- | --- |
| An author's with `manual` | the named `steps`, and what they and the named tests need |
| An author's with named tests and no `manual` | those that `on` and `steps` select, and what the tests need, whatever its `on` |
| The operator's with `manual` | exactly the named `steps` |

An author's build is refused where a step that `manual` names, or one that has to be added,
does not run on main.

These settings of `builder` in `doc.rules.v2` are maps by host, then repository:

| Setting | Value | Without an entry |
| --- | --- | --- |
| `author_steps` | the steps an implementor may name, among those that main runs | each step that main runs |
| `author_step_slots` | builds with named steps at a time, within `test_slots` | `test_slots` alone |
| `cargo_incremental` | a boolean | false |
| `rust_seed_gib` | 0 to 4096 | 0, no seed |

For example, where `test-programs` needs `generate` and `generate` needs `fmt`, the list
`["test-programs"]` lets an author name the first alone, and all three run.

`req.rules.set.v3` and `evt.rules.changed.v3` take a host of 32 characters with a repository
of 100 for each. Their pattern also takes a short pair with a wrong host, such as one of 33
characters, as an ordinary map key (`reader-bad`), and the schema cannot bound the keys of a
map. So Rules has to check both names, also in a write of the whole section.

Until Rules splits HOST.REPO for a setting, no edit of one pair works:

- a value is refused;
- a clear (`null`) removes nothing. Rules can answer `unchanged` while the setting stays in
  force, so that answer is no proof of a clear.

Rely on neither before Rules supports the pair. Until then write the whole `builder` section
and read it back. A builder from before a setting ignores it and names it as unknown in
`doc.builder.resources.v1`. Deploy the readers of `evt.rules.changed.v3` before Rules sends
it, and the builder before a setting is made.

## Checking landing rules

For edits requiring comparison under `doc.rules.v2` (`lander`, #7605),
Rules sends `req.lander.check-rules.v1` before publication with the
complete `lander` and `flow` sections before and after the edit, including a revert.
Omit absent sections and entries. Apply deletions first. Never fill in
defaults at the writer. Use a fresh request id for each comparison. If the
rules revision changes before publication, start again from that revision.

Only the active Lander answers. Compare both snapshots with the same active
service defaults, service train list, landing settings and landed plans
(one main revision per repository). Read only. Never queue, start or cancel
work, write landing state or issue evidence.

* Include every repository whose `train_repositories` entry is added,
  changed or removed. Rules requires an answer for each, even if no other
  setting changes. Apply each snapshot's membership overrides separately
  to the same service list. An absent entry inherits membership from that
  list. In `train-membership.json`, changing `demo` from true to false
  introduces a fault because it inherits `compile` on both sides.
* Include each repository whose compile ahead entry or group proof changes
  on the wire, including removal. Resolve each setting independently as in
  `doc.rules.v2` (#7605). Absence inherits. Explicit `off` and `full` override.
  On each side use that side's effective group proof to decide whether
  compile ahead requires a test executable producer.
* For a flow change also include every repository with effective `compile`
  on either side, including service defaults outside the train list.
  Use the union of `when.repo` globs of all rows with `steps.land`.
  A missing repository condition covers every repository. Coverage
  conflicts with `compile` in either order of activation, even with no
  queued change (Flow landing marks).
* Compile ahead and `compile` each require train membership. For `compile`,
  require a valid nonempty plan per required target and platform under
  [Compile group gates](#compile-group-gates), whether ahead or on demand.
  Only compile ahead for `full` needs a test executable producer in each
  kept compile selection, even at zero concurrency. Thus `held-ahead.json`
  checks membership for both modes and `inherit.json` checks a full gate
  with inherited compile ahead.

Before checking plans, record the affected names in `value.scope` of
`check-rules-answer.v1`. Determine scope from the snapshots and active
defaults independently of the results. Keep a repository in scope even
if its plan cannot be read. With no affected repositories send both
`scope: []` and `repositories: []`.

Compare faults by repository, setting and failed requirement for each
mode independently. Report every reason, even when another check fails.
A fault on both sides is existing, one added is
introduced and one removed is resolved. Put an indeterminate comparison
in unavailable. Refuse with a reason if the scope or common inputs cannot
be established. A complete proposed pass has empty existing, introduced
and unavailable lists.

Rules checks the reply kind, sender, version and request id. Require scope
to include every repository known to be affected from the edit. Lander
supplies the names only it can determine from inherited defaults.
Require exactly the same names in scope and results, once each in any
order. Treat no answer, refusal, invalid replies and any mismatch as
unavailable. For edits requiring an answer under `doc.rules.v2`, refuse
introduced faults and unavailable comparisons. Report existing faults
as warnings. If Rules cannot establish the flow coverage or the explicit
`full` exemption from the two documents, require an answer.

When a changed `group_proof.REPO` becomes explicit `full`, ask unless the
proposed document explicitly sets `compile_ahead.REPO` to `off`. Refuse
this switch only for a fault listed in `introduced`, as in `full-ahead.json`.
Give the repository and reason and say to set `lander.compile_ahead.REPO`
to `off` first. Otherwise, with no answer, a refusal or an unavailable check, write
`full` with a warning that compile ahead was not checked for that repository.
Existing faults only warn. Explicit `off`, `batch`, `review_wait` and
`write_scoped` alone need no check. In a mixed edit, other changes that
require an answer still require one.

Deploy the contracts, hub rights and responder before enabling the
validating writer (#7597). Disable that writer first on rollback.

## Flow at join and landing

The examples for issue 691 in `demo` follow one head. The task waits for
review and the gate together. The join request names the row used to enter
the stack. The landed event records the row used at the push, the sign-off
it omitted and the review waived for that head. A waiver can also apply
without a matching row, as in `judged-default-waiver.json`.

The kit's `contracts` test checks every example, including the join request
and both task versions. These unit contract tests also replay examples.

| Contract | Units |
| --- | --- |
| `doc.rules.v2` | console, deploy, rules, scheduler, slack, state, tester, watcher |
| `doc.state.task.v1` | console, notifier, watcher |
| `evt.lander.landed.v1` | builder, coordinator, deploy, forge, install, notifier, owner, release, state, usage |

### Flow landing marks

`landing-attempt.v5` covers a rules landing of one or more members. The
lander saves the final mark and its evidence before pushing. The receiver
checks the destination and receiver identity, the exact task, PR, head,
visit and facts of every member, and the clean merge chain from current
`main` to the marked tip and tree. Use the PR number as the task only
when the PR itself is the task. The facts list of linked issues alone
cannot establish the task. These checks always apply.

While holding the landing locks, fetch the exact `rules_rev` from the hub.
The stated row is the lander's choice of the first matching row. For
each member, find that row by id, check `when.repo` against the destination
and compare its own revision (`set.rev`, or 0 without `set`).
Take the remaining matching conditions from the lander's judgement.
With no row or no `land` step, require `pull-request`, `reviewed`, `signed`,
`no-finding`, `merges`, `no-hold` and `tested`. An explicit empty list
requires no proofs. Compare the complete needs and omissions by name and
each omission's `set`. Without a row, require no omissions. Reject
duplicates and unknown needs.

Check each required proof or waiver. Bind the evidence actually read
using the v7 hub bounds, including supporting records and absences.
Always bind `evt.forge.pr`, `$KV.doc_rules.rules` at `rules_rev` and each
member's `$KV.doc_forge.risk.<repo>.<pr>`, whatever the needs.
The other subjects under Evidence in Scoped landing marks, including
`evt.bridge.turn`, are due for the needs that use them. For `pull-request`
and `merges`, use the locked PR and merge chain. For `reviewed`, `signed`
and the findings part of `no-finding`, check that the subjects used are
bound and each cited place is covered by its bound and holds a readable
event of the right kind for the repository and PR. The lander judges
sufficiency, carry, whether a proof is due and whether a finding blocks.
For the blocking-thread part of `no-finding`, cite the latest original
Forge review or thread snapshot of the current visit at the exact PR and
head. The receiver checks the bound `evt.forge.review` place for a valid
Forge event with `blocking: 0` and uses the bound PR and review inputs
to rule out a superseding snapshot or a move to another visit.
For a `no-hold` proof, the receiver takes the lander's final
`hold_labels` list from the mark. Refuse an absent or empty list, or a
blank entry. Check the current PR labels from the bound Forge risk record
and locked Forge facts against that list, trimming whitespace and ignoring
ASCII case. Check the destination for an active repository freeze in the
bound rules document at the final decision. Read the bound owner thread
set and refuse an open question on the PR, its task or any issue it
closes, using the bound risk record for those identities. Split the
thread's issue reference at the last `#`. Compare the numeric issue
number and the ASCII-lowercased last slash-separated component of the
repository name on both sides. For example, `DEMO#12` and `team/demo#12`
both match `demo#12`. Compare their current labels to the destination's
`owner_question_labels` without regard to ASCII case, using the
landing settings identified by `evidence.settings`. The default is
`["needs-owner"]`. An empty list disables only the question label check.
Refuse when any check fails or its inputs cannot be verified.
For `tested`, verify the repository gate as in v2 or the complete
unit/platform gate as in v4, covering the exact train and tree. Cite
the places of the build and release verdicts and bind their supporting
records, including originals behind reuse. A need that is omitted or
waived takes no ordinary proof. Shared inputs still apply where another
member or need uses them.

For a waiver, compare its id and full value with the named entry at
`rules_rev`. Check its repository, task, head and proof, and verify
that its UTC deadline is still in the future at the final decision.
A train can waive `tested` only with a live matching waiver for every
member, even one whose row omits it. When such a train has an omitted
`tested` need, put that member's supporting waiver in
`judged.tested_waiver`; its omission stays in `judged.omitted`.
Omissions derive their authority and lifetime from the row in force.

Apply Last check before the atomic update under Scoped landing marks
to the combined evidence. Compare the current rules revision last under
the locks. Refuse both refs if the hub is unavailable, a bound is stale,
or the latest rules revision differs. Use `hgl-refused-v2 ` with
`receiver-refusal.v2` for recognized v5 marks. Name the differing field,
expected and received values where available, and the affected PR and need when
applicable. For example, with rules revision 43 and row revision 40,
`reader-bad/row-revision-mismatch.json` refuses PR 12 with row revision
41. Keep the exact saved decision through restart and reconcile both
refs and the full chain before reporting success.

After success, copy the saved row and exceptions to each member's
`evt.lander.landed.v1.judged` and its PR comment. Include the setter,
reason and waiver deadline. For a member with `judged.tested_waiver`
in the mark, report both an `omitted` exception from the row and a
separate `waived` exception from the supporting waiver for `tested`.
The latter carries the waiver's setter, reason and deadline in both
the event and comment. Use the original event IDs on recovery.

Deploy v5 readers in the Forge receiver, the install access window and
the lander's recovery paths for restart, renewal, set-aside and
recognition of earlier landings. Keep v4 and the other existing mark
readers. Enable the v5 lander writer only after those readers are live
everywhere. Activate rows
with a `land` step only after both deployments. Once any such row
can apply to a repository, refuse every other mark with `by: rules` there
(v1, v2, v4, v6, v7, v8 and v9). Existing override and fence paths retain their
own checks. For rollback, remove those
land steps through the rules first, then disable v5 writes. Retain v5
readers while saved attempts or reachable marks can still name v5.

## Requesting a designer's read

For the [designer's read workflow](../units/coordinator/docs/contract-read.md#the-designers-read-of-a-contract),
[`override.coordinator.v4`](coordinator/override.coordinator.v4.schema.json)
defines the operator's `step read` request for a specific pull request and full
head (#7722). Coordinator support is tracked in #7703.

## The places of a standing role

A standing role has an ordered list of places, each an account with a model and an
effort: its row in `doc.rules` `seat`, whose own account is the first, and then the row's
`then`. One mechanism serves every role with a v3 row and every provider. The deputy has
no row: its menu in `deputy` has its accounts in order already.

| Contract | What it says |
| --- | --- |
| `doc.rules.v2` | `seat[].then`, the list, and `standing`, the two margins |
| `doc.coordinator.place.v1` | Where the role serves now, why and since when, its pin and its wait |
| `evt.coordinator.place.v1` | The role moved, waits, or serves again |
| `note.place.v1` | The same to the controller, for every role but its own |
| `req.coordinator.move.v1` | The controller asks for a move |
| `override.coordinator.v3` | The operator's `pin-seat` and `release-seat`, recorded with a reason |

**Who decides.** The coordinator, by rule and with no model, as for workers. It does not
need the controller's account, so it moves the controller too. A move never writes
`doc.rules`. The first document names the row's own place, with number 1 and the cause
`start`, whatever room it has. Leaving it is a move like any other.

**Room.** A place has room by what `doc.coordinator.accounts` is decided by: the login is
signed in, no hold on the account or its host and no reservation bars it, a limit of
workers has space, and no window is at its stop or spent. The role's own place in a limit
does not count against it. A reading that is missing or too old (`unread`) is no room to
go to, and no reason to leave.

**Holds.** `dispatch_hold` says whom a hold stops, as today. For room only two count, and
only where they stop this role: a hold on the account, and one on its host. A hold on a
host in v2's form (`host` without `covers`) spares the controller, so it takes no room
from it, and one that lists `seats` is a hold on those seats. A restart hold never counts.
A hold on the fleet, the role, the seat or a task does not count either. What does not
count moves nothing and is no wait of the document: no event and no note.

**When it leaves.** What is left of a window is a share of its stop (`standing`). With
`leave_pct` or less left in a window the role leaves its place, for the first in the list
that has room and more than that left in every window. If there is none, it serves on up
to the stop. Where its place has no room it leaves at once, for the same one, and if there
is none, for the first place with room, however little is left there. It waits only where
no place has room.

**When it goes back.** Once an earlier place has room and at least `return_pct` left in
every window, the first such. Between the margins nothing moves, so it does not swing. A
place that the controller asked for is kept until the role leaves it by rule. That is so
too where the role was there already: the document then has the cause `asked`, the
`request` and `asked`, with the same `number` and no event. An ask for a place with no
room, or with `leave_pct` or less left in a window, is refused.

**Between turns.** The document names the place of the next turn. A turn that runs ends
where it started, and no bridge starts another before that end is on record. A note is
addressed to the role's name, so one that waits is taken at the new place, once.

**What moves with it.** The handover of `design/v3/2-architecture.md`, one topic at a
time, each when its next note comes. For the same model on another account the session is
kept, where the runtime is proven to carry it. For another model or runtime the topic
starts from its bundle, at the level that the adaptor accepts. Another effort alone is no
handover.

**A pin** holds the role at one place of its list, with room or without. Rules and the
controller's asks do not move it, but it follows the account to another host. It ends by
`release-seat`, or when the row loses the place, and then the rule chooses again. Where the
role is there already, the pin sets the cause `pin` with its reason and `request`, with the
same `number` and no event. A release names the document's revision, so a late one cannot
end a newer pin. It changes none of the three unless the role then moves. Each pin
and release stays in `taken`, with the pin that it ended, until its override record is
stored. So when asked again it is answered done with the same record, also where another
pin came in between.

**No place has room.** The role waits and says so once, with the place that has room first
and its time where one is known. Once a place gets room it goes there. If that is where
it was, it serves again with no move, and the document keeps that wait in `waited` until
the next move or wait.

**The rules change.** A place is named by its account and model. If the row no longer has
the one that serves, the role leaves it as one without room (`rules`), and if no place has
room it goes to the first of the list and waits there. If the row still has it, the
coordinator writes the copy in the document again where it differs:

- Another effort: the same `number` and no event. It holds from the next turn.
- Another host of the account: a move to the same account and model with the next `number`
  and the cause `rules`, since another bridge takes over. A pin or an ask stays.

**Order.** The coordinator writes the document, then publishes the event, then sends the
note. Both are made from the document. `untold` in it names what may not be out yet: the
move, the wait or the end of a wait. The write that makes one puts it there, and it is
taken off once its event and note are out. Until the list is gone nothing else is written
there. After a restart the coordinator looks up by their ids only those that it names, and
publishes what is missing. So a move that the hub no longer keeps is not told again.

A move to a place with no room is one write, with the move and `waits`. No turn starts
there, also while the two are still to be told or the coordinator is away.

**Cause.** It is what made this move, or this write in place. A pin or an ask counts only
for the write that took it, not while it only stands. Where several made one move, the
first counts: `pin`, `asked`, `rules`, `spent`, `stop`, `closed`, `margin`, `back`. A move
that only follows the account to another host is always `rules`. A role that was asked to
stay, waits there and then goes elsewhere has moved for what its place lacked.

The examples follow one architect with three places: `standing-second-provider` in
`doc.rules.v2`, then `moved-same-provider`, `moved-second-provider`, `all-full`,
`room-again` and `back` in the document and the event. `pinned`, `asked` and
`host-changed` start from its first place. In `least-left` only that one has room, with
less than the margin. `pinned-host-changed` follows `pinned`. In `wait-ended-by-move` a
designer's wait ends by a move.

**Rollout.** A reader that knows neither `then` nor the document stays at the row's own
account. Before a row gets a `then`, the rules unit must check it, the bridges must read
the document, and the coordinator must write it (hgl-ai#7216).

## What a blocked task waits for

`evt.roles.blocked.v1` may name it in `waits_for`, and the coordinator keeps it in
`doc.coordinator.waiting.v1`, with `since` and who said it (hgl-ai#7239). Each entry is an
object with one key, its kind. One of each:

```json
[
  {"issue": {"repo": "demo", "issue": 41}},
  {"thread": "q-0a1b2c3d"},
  {"operator": "Sign the build account in on host-b."}
]
```

- The kinds are an open list, held by the key, since the value of each kind has its own
  form. No `oneOf` names them: that would close the list. A later kind is a new optional
  property. `open-list` of `checks contracts` reads strings only, so this list is the
  author's and the reviewer's.
- A reader keeps an entry of a kind that it does not know, shows it as "other" and never
  counts it as over. Such a task does not wake by itself. An assign still starts it.
- `waits_for` counts only in the `blocked` of a worker (`env.seat_parts.kind` is `worker`).
  From a control seat or its topic, as with a designer's edits or an architect's objection,
  it is passed over and makes no wait (reader check).
- The operator can give a wait too, by `wait` of
  [`override.coordinator.v6`](coordinator/override.coordinator.v6.schema.json), with the
  same `waits_for`. Then `said` names no event and no worker. `unwait` ends a wait,
  whoever gave it, at the revision that `why` shows in `waiting`. The coordinator serves
  both with hgl-ai#8002.
- The coordinator may ask `req.forge.write` for one thing, `remove_label` of `blocked`.
  The hub's right is of the subject alone, so the forge adaptor checks it (hgl-ai#8014).
  Until then it refuses, and the coordinator does not ask.
- `since` is the time at which the hub took the event or that request, as a wait is a
  duration.
- An issue is over when its change has landed, a pull request when it is merged. Closed
  without that, it still holds the task, and the coordinator tells the controller once.
- An event without `waits_for` means what it meant before the field came.

## One record for each wait

**The rule.** Each unit that holds an open item keeps exactly one record for it, with a
debtor and an `until` in the future. Anything else, past a grace, is an alarm
(hgl-ai#8270).

The record is `wait.v1`, the value of `doc.<unit>.wait.<item>`. An item is open until it has
ended. The unit that holds its next step writes the record. `<item>` is the kind and its
parts, each a token in the form of `key-token.v1`:

| `item` | Key |
| --- | --- |
| `{"task": {"repo": "demo", "issue": 12}}` | `doc.<unit>.wait.task.demo.12` |
| `{"pull": {"repo": "demo", "pr": 40}}` | `doc.<unit>.wait.pull.demo.40` |
| `{"message": {"id": "evt-0022-7c1e"}}` | `doc.<unit>.wait.message.evt-0022-7c1e` |
| `{"pass": {"repo": "demo"}}` | `doc.<unit>.wait.pass.demo` |

- `item` and `owed_by` are objects with one key, the kind, and both lists of kinds are open,
  as in `waits_for` above. A reader refuses an object with no key or with two (reader check).
  It keeps a record of a kind that it does not know, shows it as "other" and holds it to its
  `until` as any other.
- `since` is when the wait began. A retry keeps it, moves `until` and adds one to `tries`,
  which begins at 0 and stays at 4294967295 once it is there. A wait for something else, or
  owed by another, is a new one with its own `since`.
- An `until` that has passed by more than the reader's grace is an alarm, whatever `then`
  says. So is an open item that has had no record for longer than the grace, and a wait that
  is too old by its `since`, however often `until` has moved.
- An open item always has a next step, also while work on it runs: then the one who works
  owes it. So the next wait takes the record's place, in one write. The unit deletes the
  record only when the item has ended or another unit holds it. That a record is missing
  never says that the item can go on.
- `says` and `way` are for a person. A reader shows them as they are, takes neither apart and
  never runs `way`.

`waits` and `open_waits` of `doc.state.task.v1` and `.v3` may have `says`, `owed_by`, `until`
and `way` in the same form. State folds each from an event that states it, never from a
`wait.v1`. Each is optional: a row without them means what it meant before.

**Rollout.** No unit writes or reads `wait.v1` yet. The kit's part comes with hgl-ai#8271.
No event states the four fields of `doc.state.task` yet, and state writes none of them.

## Version drift, idle test queues, disk use and turns at the limit

`evt.watcher.stall.v6` adds three kinds and more evidence for a fourth (hgl-ai#7244,
hgl-ai#7400). It replaces v5, which no unit named. All else is as in v4, save that a
`not_run_wait` of a build or a run now refuses a top-level `repo`: `task.repo` and
`parts.repo` name its repository. The kinds of v4 stand in v6 by reference, so v4's
schema stays as long as v6 does.

| Kind | Evidence from | Limit |
| --- | --- | --- |
| `version_drift` | `units` of each `doc.state.host.v2` | `stall_limits.version_drift` in `doc.rules.v2` |
| `test_queue_idle` | `doc.tester.resources.v1` of the host | `queue_stall_seconds` of that row |
| `disk`: `largest`, `over_budget` | `trees` of the `doc.state.host.v2` | `stall_limits.target_budget_gb`, held against `build_bytes` alone |
| `turns_at_limit` | `evt.bridge.turn.v2` and `.v3`: `ended` or `failed`, `ending.limit` `time` | `stall_limits.turns_at_limit`, the number, and `turns_at_limit_period` |

The schema cannot say these, so the reader checks them: a drift names each host once, at
least two hosts and at least two versions, a tree in `over_budget` has more
`build_bytes` than the budget, and `turns_at_limit` has at least the number of turns and
names each task once. The `reader-bad` examples show each.

Zero turns each of the first three limits off, so no event has it. `turns_at_limit` is off
without its number or its period, and with a period of zero. A version counts for drift
only where the unit's entry has the same `boot` as its host's row. An entry of an earlier
boot, or one without that evidence, is no running version.

**Rollout.** In order:

1. State and the notifier read v6 (and v9), and state provides `doc.state.host.v2`
   (landed with hgl-ai#7995).
   The `trees` of `doc.state.host.v1` leave out a v3 task tree that nobody uses, so a list
   made from it would look complete and be wrong.
2. The watcher consumes `doc.state.host.v2` and `doc.tester.resources.v1` and reports
   `test_queue_idle` (landed with hgl-ai#6292).
   Reporting `version_drift` (hgl-ai#7243) and filling `largest` and `over_budget` in the
   `disk` event remain open.
3. `turns_at_limit` waits for step 1's readers, but not for `doc.state.host.v2`, and for
   the watcher card (`design/v3/3-contracts.md`) to list `evt.bridge.turn` under Reads
   (hgl-ai#7420). The watcher then consumes `evt.bridge.turn.v2` and `.v3` and reports it.
   The kind also waits until the notifier of hgl-ai#8052 runs. An older one reads v6 but records
   what it told by host and turn, without `since`, so after its upgrade a replay could be
   told twice or a new crossing stay silent. If the watcher that reports it (hgl-ai#7969)
   has to run first, `stall_limits.turns_at_limit` stays unset in `doc.rules.v2` until that
   notifier runs: without it the check is off.

Until then the watcher keeps v2 and v4, and both stay for the readers and the stored
events that have them. What of this is not done when v9 comes is done with v9: see
**Rollout** under [the hub's store as a whole](#the-hubs-store-as-a-whole).

## A train held by the red build limit

Where the next step of a red train does not fit in `figures.red_builds`, the train waits
for a person (hgl-ai#8013). Three contracts show it:

| Contract | For |
| --- | --- |
| `doc.lander.held.v1`, key `doc.lander.held.<repo>` | the watcher, and the notifier before it reminds |
| `held` in a row of `cmd.lander.status.v1` | a person who runs `hgl-ai land status` |
| `train_held` of `evt.watcher.stall.v9` | state and the notifier |

**The document** is there only while the train is held.

| At a look of the lander | Document |
| --- | --- |
| The next step does not fit and no work is under way | created, with `since` of now |
| Still held, another value differs | replaced, `since` stays |
| Still held, nothing differs | not written |
| The next step is sent, the train lands or is given up, or it waits for another reason | deleted |

A drop, a higher figure or a move of `main` deletes nothing by itself: the look after it
decides. The lander writes and deletes by revision under its queue lease. After a restart
it first settles the document against its dispatch document and keeps `since`. A missing
document says that no train is known to be held, which also holds for a lander that does
not write it yet.

**The stall.** The watcher reports at the first tick that finds the document, and again once
for each change of `spent`, `next` or `figure`. A stall is over when the document is gone or
has another `since`, `spent`, `next` or `figure`: the later report takes its place. A change
of `members` or `command` alone is not reported, so a reminder takes both from the document
as it is then. The `--at` of a drop command can change so.

The reader checks of `train_held` are the document's: each member once, and `spent` and
`next` together more than `figure` unless that is 0. The `reader-bad` examples show each.

The examples follow one train of `demo`. `hold` needs 43 builds more with 20 of 24 spent.
In `figure-raised-too-little` the figure is 40, so the document is replaced and a second
stall goes out. At 63 the train goes on: the document is deleted, and `train-goes-on` of
the status has no `held`. `held-again-after-recovery` is a later hold with its own `since`.

**Rollout.** In order, but for the lander's write of the document. That needs no reader and
may come at any time before step 4.

1. The cards (`design/v3/3-contracts.md`) name `doc.lander.held`: the lander's under Owns,
   the watcher's and the notifier's under Reads (hgl-ai#8019).
2. State and the notifier read v9, with its reader checks. A notifier without it reads a v9
   as v2 and refuses it. Before a reminder of a `train_held` the notifier reads
   `doc.lander.held.v1`, to see whether the stall is over.
3. A row of `urgent` in `doc.rules` names `train_held`. Without it the stall goes to the
   digest alone, with no reminder. Before step 4 the row matches nothing and does no harm.
4. Once all of this and the lander's write are in place everywhere, the watcher consumes the
   document and publishes `train_held`.

To go back, stop the watcher's `train_held` first. The readers stay while the hub holds such
an event.

## The size of a bucket

`bucket_size` of `evt.watcher.stall.v9` (hgl-ai#8072) tells of a unit's bucket past a limit.
The limits are rows of `stall_limits` in `doc.rules.v2`:

| Row | Absent |
| --- | --- |
| `bucket_keys`: `all`, and `units` by name | 150,000 keys |
| `bucket_gb`: `all`, and `units` by name | 10 GB, and 40 GB for `state` |
| `bucket_alert_every` | one day |

A unit's own entry goes first. `all` does not change the 40 GB of `state`: only its entry
does. A bucket past both limits is two stalls, each with its own `limit` and end.

The schema cannot say these, so the reader checks them too: the size that `limit` names is
above its value, and there are at least as many messages as keys. The `reader-bad`
examples show each.

**Rollout.** In order:

1. The watcher card (`design/v3/3-contracts.md`) lists the hub's state of each unit's
   bucket under Reads and this stall under Guarantees, and its Never allows the defaults
   of this table (hgl-ai#8130).
2. State and the notifier read v9, in the order of
   [the hub's store as a whole](#the-hubs-store-as-a-whole). Both do today.
3. The rules have an `urgent` row for `bucket_size` (hgl-ai#8131). Without it the alarm goes
   to the digest alone.
4. The watcher reports `bucket_size` (hgl-ai#8073).

## Full runs of a fixed main

The operator sends `req.builder.run.v4` once per recipe platform, with a common
`batch`, repository and full commit SHA. For a unit under `units/`, the matrix
is `platforms` in its `unit.toml` at that SHA. For `repository`, `kit` and
`contracts`, the builder reads `builder.main_platforms.<repo>.units.<unit>`
in its own host settings, falling back to `builder.main_platforms.<repo>.platforms`
if the unit entry is absent. Each entry is an array of platform pairs maintained
to match the corresponding landing settings. The builder reads its own table.
An OS-only entry means `linux-x86_64`, `macos-arm64` (`mac` or `macos`), or
`windows-x86_64`, respectively. Wire `aarch64` is platform suffix `arm64`.
Refuse admission if the matrix cannot be resolved or omits the requested pair.
Step filters do not supply pairs. A host may take a pair only if it can run it.
The caller keeps one build ID per (unit, platform, arch) in the batch.

Each request names the whole batch in `matrix`: every (unit, platform, arch) with
its build ID, the same list in each (hgl-ai#8012). It covers every recipe platform
of every unit of the repository at that SHA: each `units/<unit>/` with a `unit.toml`,
`kit` and `contracts` where the repository has them beside `units/`, and `repository`
where it has a root `recipe.toml`. Before it accepts, the builder resolves the same
set and refuses a `matrix` that misses a pair, has one that is not in the set, names
a pair or an ID twice, or gives this request's pair another ID. A caller that wants
less than a full run leaves `matrix` out. Such a request stays valid.

The builder keeps the request, so each build record of the batch has the list in
`asked.request.body.matrix`, and that of a batch that a landing started in
`asked.event.body.matrix`. Events do not repeat it: their reader takes it
from the build record, by the build's ID. A refused request leaves no record, and
the records of the other pairs still name it. This list is the size of the batch for
every reader, and nothing else is. Readers hold a batch to these rules:

- It is complete only when each row of `matrix` has its build record, by ID, with a
  terminal build state and, where that has a handoff, a terminal test outcome. The
  record's batch, repository, head, unit and pair match the row and the batch.
- It is a pass only when it is complete, each build passed and each test outcome is
  `pass` or `skipped`.
- A row without a record is missing and is shown as such. It may be refused or not yet
  taken. It is never a pass, and no record outside `matrix` stands in for it.
- A failure that a record holds counts at once, also in an incomplete batch.
- Where a record of the batch has no `matrix`, or two records differ in it, the
  coverage is unknown. Unknown is never complete.
- A batch speaks for the units in its `matrix` and for no other. A complete one covers
  each of them in full, since the builder puts every recipe platform of a unit in the
  list or refuses. It covers the repository only where the operator asked for it: that list
  has every unit. A landing's list has the units that were opted in, and no record says
  whether those are all. So its pass is told by unit, never as one of the repository.

For example, `cli` on `linux-x86_64` passes its build and tests, and its request for
`linux-arm64` is refused. The one record names both, so the batch is incomplete.
The list says what to expect and permits nothing. For a landing the claim permits
([below](#automatic-main-runs-after-a-landing)), and the list is the claim's.

The builder requires the hub-authenticated `operator` identity, and verifies that
the requested head is the tip or an ancestor of the configured primary's
`refs/heads/main` at admission. Refuse if identity or membership cannot be verified.
Acceptance replies with the build ID. Copy the observed tip into `main_head`.
Before replying or scheduling work, atomically claim the build ID with its
authenticated request and admission. An exact replay uses the same envelope
and build IDs, sender and body. Return the recorded acceptance, and resume any
unfinished work under the same record and exclusive claim. A terminal record
returns its stored admission without starting work again. Refuse a different
request under either ID without changing the record. Store the tester
reservation in the passing record before publishing, and reuse it on recovery
or republication.
Check out exactly `head` on every host and take the build recipe and test recipe
from that commit even if main moves. Apply `main-envelope.v1` to every main
request and outcome on the wire, including tester lifecycle messages. Where
`about` gives a repository or head, it must agree with the body. Reject any
issue or PR scope. Match persisted request and result identities, including
the platform pair, before acting on them.

Run all steps applicable to main and the requested OS and architecture, in
recipe order with dependencies. An absent trigger includes main. Honor
platform exclusions declared by the recipe and bypass changed-path filters.
Use the same rules for the complete main test plan. Run each applicable test
step once, or hand off an empty plan if the recipe defines no test steps.
For pass, fail and skipped outcomes, reconcile the rows with the resolved recipe
or test plan in order, with every step exactly once. Give reasons for trigger and
platform skips and for work blocked by a dependency or an earlier failure.
A not-run or stopped outcome records the rows it reached, or none if no recipe
was resolved. No terminal outcome carries a running row. A pass
requires every applicable step to pass and every skipped row to match a recipe
skip. Dependency skips or unfinished applicable work cannot count as a pass.
A skipped test verdict requires no applicable steps. Main work carries no merge,
gate, compile-only reservation, reuse claim or release authority.

The builder persists `doc.builder.build.v5`, or v7 after
[the change-over](#one-version-for-both-starts), publishes `evt.builder.built.v5`
after pass or fail and uses `evt.builder.not_run.v2` for work that cannot run
or is stopped. On pass it reserves one tester run ID, records the full test
plan, and keeps the matching artifact pack available through the test run.
Fail and not-run give no tester handoff. A pass or fail of the release unit
names its packed inputs under `packing.v1`. The tester verifies the event sender
and matches the event to the persisted passing build by ID, repository, fixed
head, tree, unit, platform pair and originating ask. Require the full handoff
to match, including the reserved run ID and ordered plan. Deduplicate and claim
the run using the persisted reservation. The tester reads the resource inventory
from that same build record and requires any event rows to agree. The record
keeps the complete `summary.v1` resource rows, including missing resources, and
may omit the inventory only if there are no rows. Fetch the pinned artifacts
by build ID and verify their digests under `file.tester.tests.v3`.
The test record `doc.tester.run.v3` retains the verified passing event. The
tester emits `evt.tester.run.v2`, or v4 after the change-over, for lifecycle and
`evt.tester.verdict.v3`
after pass, fail or a plan with no applicable tests, and `evt.tester.not_run.v2`
when tests cannot run or are stopped. A plan with no applicable tests ends as
`skipped` with its reason and any recipe skip rows. The platform's outcome
includes both build and test state where a handoff exists.

For each verdict, persist and publish the same `tests` summary. The tester
totals the case counts it obtained from the final attempts and records how many
executed steps supplied no case counts in `tests.unreported_steps`. Those
steps still have execution outcomes. Recipe skips do not add test cases.
An empty or wholly skipped plan has zero totals and zero unreported steps.
Copy the three case totals into lifecycle `ended.counts` from the persisted
summary, with `ended.passed` true only for a passing verdict. Readers use the
recorded totals and never infer missing case counts from step outcomes.

Deploy readers of these main-only versions before enabling the operator request
and builder event writers. The tester consumes the new built event and writes
the new run record and outcomes together. `req.tester.run.v1` remains a direct
request for its existing kinds. Existing writers retain their versions for
their existing purposes. Landing and release readers exclude main runs from
proof. Scheduling, reporting and monitoring belong to hgl-ai#7595.

### The place of a tested commit on main

`main_place` in the build record and its outcome events orders the tested commits of a
repository for good, without landing events and without a clock (hgl-ai#8050). A place is
the number of commits on main's first-parent line from the root up to and with the commit.
Count on the full history, without grafts or replace refs.

Places compare only on one line. A push straight to main can take it to a tip whose
first-parent line does not hold the old tip, and a forced push can drop commits. After
either, a newer commit may have a lower place, so a new line starts, and a line only goes
forward. A push of several commits whose first-parent line holds the old tip stays on the
line. The builders of all hosts share `doc.builder.main-line.v1`, one per repository, and
its `line` goes into each record. At each admission, before the build ID is claimed or, for
a landing, before `doc.builder.main-batch.v1` is created, the builder reads it, then fetches
and observes the primary's main, in this order, and compares the observed tip with the
stored one:

| The observed tip | The document |
| --- | --- |
| No document yet | Create it with a new `line` ID, the observed tip and its place |
| Is the stored tip | Stays. The place counts on the stored `line` |
| Has the stored tip on its own first-parent line | Same `line`, with the observed tip and its place |
| Any other, also one behind the stored tip | A new `line` ID, the observed tip and its place |

- No row takes a tip observed before that read. Main may have moved back since, and another
  builder may have started a new line on which that tip never was.
- The tip observed then is `main_head`. Check the membership of `head` against it, and refuse
  as above if that fails: a forced push may have dropped `head` since an earlier look. A
  landing then gets no claim.
- Each write is by revision. If it fails or its answer is lost, begin again with the read, and
  observe main again after it. Where a line starts, take another new ID.
- The place is part of the admission. An exact replay returns it as stored, and nothing adds
  or changes it later. Each outcome event copies it from the record.
- For a landing the claim is the admission. It holds `main_head` and `main_place`, and each
  build record of the batch copies both, also where another host resumes it later. Where the
  claim has no `main_place`, its records have none.
- If the history or the document cannot be read or written, the build goes on without
  `main_place`. A missing place never refuses or holds a build; only failed membership does.
  A landing for which main itself cannot be read stays undecided, as below.

`main_place.main_head` is always there. `main_place.head` is left out where the head came in
by another parent of a merge: such a head is on main but has no place on the line. Where
`head` and `main_head` are the same commit, both places are there and equal.

**Order.** A reader takes `main_place` from `doc.builder.build.v5`, `doc.builder.build.v7` or
their outcome events. For a test result it takes that of the build that the result names. Any
record of the same repository and line may give a commit's place.

| Two different commits of a repository | Order |
| --- | --- |
| Both have a place on one line | The higher place is newer |
| One has none, and the other's place is that of the first's `main_head` or higher, on one line | The one without a place is older |
| Any other | Unknown |

These are faults, and the order of those records is unknown: a `head` above its `main_head`,
one place for two commits of a line, two places for one commit of a line, and no `head` place
where `head` is `main_head`. Show unknown as such, and never settle it by the time of a
request, the order of arrival or a build ID. A test of an older commit that ends after that
of a newer one changes nothing: the newer stays the newest tested.

**Lag.** The reader takes main's current line from `doc.builder.main-line.v1`. For a commit
with a place on that `line`, the document's `place` less the commit's is the number of
commits that main gained after it, up to the document's `tip`. For a head without a place,
count from its own `main_head` on that line, which gives a lower bound. The lag counts
commits, also those pushed without a landing, so it is no number of landings. No builder may
have seen what came after that tip: call the lag "at least", as of that tip, unless main is
known to stand there still.

Subtract only if the document's `place` is at or above each place in the record. A document
read before the build was admitted may be behind: read it again. The lag to today's main is
unknown where the document is still behind or cannot be read, without `main_place`, for a
commit placed only on an earlier line, and for a record with a fault named above.

**Rollout.** The field is optional, so the versions stay, and a record without it is valid
with its order unknown. The readers of hgl-ai#7984 and hgl-ai#7985 take it before the
builder's main writes are switched on.

### Automatic main runs after a landing

A landing alone authorizes nothing, and the lander never sends `req.builder.run.v4`:
that request stays the operator's. For an opted-in repository the builder itself starts
one batch, as it does for a landed artifact, and sends no request.

**Authority** is the operator's standing setting in the builder's own host settings,
`builder.main_after_landing.<repo>`. Its `units` are the names of the units to run, with the
reserved names. Its `opt_in` is a name for this opt-in, and the operator gives a new one
each time the setting is turned on. Without units or without a name it is off, and that is
the default. It is no section of `doc.rules`, so a sender of `req.rules.set` cannot grant
it. The builder that claims a batch goes by its own setting. The claim then authorizes
exactly its builds on any host.

**From when** an opt-in counts is a place in EVT, in the hub's order. Each builder keeps
it in `doc.builder.main-opt-in.v1`, one for its host, the repository and the name:

- **A name without a document:** the builder creates it with the last place in EVT. The
  opt-in is in force from that write, and until then the builder's health says that it is
  not. Every landing up to that place starts nothing.
- **A name whose document is `on`:** the place stands, also after a restart and when the
  list of units changes. Each landing after it counts, whenever it is delivered and also
  when it came while the builder was down. A builder that stops or fails a write before it
  settles such a landing takes it again and decides it by the same place.
- **The setting is off or has another name:** the builder writes `off` in the document
  before it settles a landing of the repository, and tries again if that fails.
- **A name whose document is `off`:** it starts nothing, and health asks for a new name.

So turning the setting on again revives no landing, since a new name has a later place. It
does not rest on the `off` write: if that failed, the new name still has its own place. An
old name used again is an operator's error. The builder refuses it where `off` was written,
and else takes it as the same opt-in. If EVT was made again, its places do not compare:
the builder writes the document that is `on` anew with the last place in the new one.

Each builder decides for itself: one that is off settles no landing for another. A landing
that the hub stored again counts at the first place of its envelope ID, here and in the
order below.

**Evidence** is an `evt.lander.landed.v1` from the hub-authenticated `lander`, with any
`mark`. `head` is its `merge.resulting_main`. `about.head` is the pull request's and
never the one to build. Where `head` has its claim already, the builder resumes that and
checks no more. Else, before it claims, it checks that:

1. its setting opts `about.repo` in, the `doc.builder.main-opt-in.v1` of that name is `on`,
   and the landing stands after its place, in the same EVT;
2. no later landing of that repository is on the hub, by the hub's order;
3. `head` is the tip or an ancestor of the configured primary's `refs/heads/main`. The
   observed tip is `main_head`;
4. the matrix of each listed unit at `head` resolves, by the rules above.

It then creates `doc.builder.main-batch.v1` under the repository and `head`, only if it
is absent, with the landing whole, its place, and for each build an ID that no other row
has. `builds` is every recipe platform of each listed unit, and no other unit: for example,
with `cli` opted in and `forge` not, the platforms of `cli`. That one write is the claim,
before any build record, event or work. It is never changed. Before the write and on each
read the builder refuses a claim that has the same unit, platform and arch twice, or an ID
twice. Two units can share a platform pair.

| Landing | Result |
| --- | --- |
| Repository not opted in | No claim, build record or event. |
| At or before the place of the opt-in, also delivered again later | No claim. Opting in revives no landing: the next one is the first that counts. |
| After that place, and the builder was down or stopped before it settled it | It counts: delivered again, it is decided by the same place. |
| Another repository | Nothing for this one. Each repository has its own setting and claims. |
| Touches none of the listed units | A batch: `units` of the landing selects nothing, as a change outside a unit can break it. |
| A later landing is on the hub | No claim. The later one decides. |
| Delivered again, or to another builder | The claim stands. Resume its unfinished builds under the same IDs. |
| Another landing with the same `resulting_main`, as in a train | The same key, so the same batch. |
| `head` not on main, or a matrix that does not resolve | No claim. The builder's health says why. |
| Main or the setting cannot be read | Undecided: keep the delivery and try again. |

A claimed batch runs to its end at its `head`, also when main moves or the setting goes.
When to claim, and so how landings close together become one batch, is hgl-ai#7982's.
An operator's batch of the same commit is separate: neither stands for the other.

Each build is persisted as `doc.builder.build.v7`, which names the landing in
`asked.event`. Its `asked.event.body.matrix` is the claim's `builds`, whole and the same in
each record of the batch. Before acting on such a record, the builder matches its batch,
repository, `head`, unit, platform pair, ID and `matrix` to the claim, and refuses one that
differs. The tester matches the event to the build record, as above, and reads no claim.
`ask` is the landing's envelope ID in the record and in each outcome.

The tester emits `evt.tester.run.v4` for lifecycle, with `by` `builder` at the start.
Everything else above holds unchanged: the fixed checkout, the platform checks, the
steps, the handoff, `evt.builder.built.v5`, `evt.builder.not_run.v2`, `doc.tester.run.v3`,
`evt.tester.verdict.v3` and `evt.tester.not_run.v2`. The landing's issue, pull request and
task go into no build, event or run. The batch is no proof for a landing, a gate, a
release or a roll.

### One version for both starts

`doc.builder.build.v7` and `evt.tester.run.v4` hold a main run whoever started it
(hgl-ai#8448). A writer never chooses a version by who asked: it writes the old one for
every main run, and after its step below the new one for every main run.

| | Operator | Landing |
| --- | --- | --- |
| `doc.builder.build.v7` | `asked.request` | `asked.event` |
| `by` of `evt.tester.run.v4` at the start | `operator` | `builder` |

1. Every reader of main builds takes `doc.builder.build.v7` beside v5: the builder, the
   tester and the console. Every reader of main runs takes `evt.tester.run.v4` beside v2;
   today no unit reads v2. A reader takes the version from the message, never from the
   other content: a record is v7 where its `v` is 7, and then v7 alone judges it, never v5 in
   its place. An event has `env.v`. With any other `v`, or none, a record is older. In v2 to
   v4, and in the v5 that the builder writes, `v` is 1: that is v2's `BUILD_VERSION` and not
   the version of the contract. Which of v2 to v5 such a record is, a reader finds as it does
   today, until hgl-ai#8517. The two starts are told apart by `asked`, not by the version.
2. The builder writes v7 and the tester v4, each for the operator's runs too. An open v5
   record is finished as v5. Each keeps the old version in `provides` while a unit consumes it.
   The bucket keeps a record without an age limit, so the builder also rewrites each ended v5
   record as v7, by [the rules below](#the-v5-records-that-are-left).
3. Only then may `builder.main_after_landing` be turned on. Before it no version that is
   written can hold such a build.
4. Each reader drops v5 once [nothing of it is left](#the-v5-records-that-are-left), and run
   v2 14 days after the last host's tester writes v4. Then the builder takes v5 and the tester
   v2 out of `provides`, and only after that a change of the contracts deletes them.

They replace build v6 and run v3, which held a landing's runs alone and which no unit named.
Run v3 is gone. Build v6 stays while a test of the kit loads its example (hgl-ai#8777), and the
next change of the contracts after that deletes it. No unit writes or reads it.
Builds and runs that are not of main keep their own versions, by the exception in
[when a version goes](#when-a-version-goes), until hgl-ai#8517 brings all to one.
Each version's description says which builds or runs carry it.

### The v5 records that are left

A v5 record is one that has `purpose` `main`, whose `v` is not 7, and that v5 takes. After its
start the builder scans the whole bucket `doc_builder` for them, and again until a scan finds
none. It rewrites each ended one, and an open one once it has ended:

1. `v` becomes 7. An `asked.event` beside `asked.request` goes: v5 does not know that field
   and the operator's request is what it rests on, while v7 takes one of the two. All else
   stays.
2. The result must pass v7 before it is written, and is written by the revision that was read.
   At another revision the builder reads the record again. Every record that v5 takes passes
   after rule 1. One that does not shows a fault of the rewrite: it stays as it is, counts as
   left, and health names it.

A main record whose `v` is not 7 and that v5 refuses, such as one with `asked.event` alone, is
no v5 record. It stays as it is and does not count as left: no reader takes it as v5, so none
loses it. The builder's health names it and why.

Health gives the last whole scan: its start, its end and how many v5 records it left. A scan
that stopped or could not read a record is not whole, and says so.

No reader drops v5 before both of these are shown in its pull request:

- Every host that has a builder has switched: its new builder, which writes v7, has started and
  the old one there has ended. The `unit.toml` installed there does not show that, since in a
  roll the old builder takes builds until it is told to stop. A host that is off or cannot be
  read counts as one that writes v5, until it is seen to have switched or is no host of the
  fleet any more.
- A whole scan that began after the last of them had switched left none.

Evidence that is missing, older or not whole holds the step. That no builder reports a v5
record is no evidence.

### The controller's note of a failure

The coordinator tells the controller of a failure of main once (hgl-ai#8024). Such a run has
a repository and a head and no task, so `note.escalate.v1` cannot carry it: its
`env.about.issue` is required, and it opens the controller's topic of that task. The note
is a kind of its own, `note.main-failure.v1`, and `note.escalate.v1` stays as it is.

| | Decision | Note |
| --- | --- | --- |
| Contract | `evt.coordinator.decision.v2`, action `alert`, rule `main-failure`, state `applied` | `note.main-failure.v1` |
| `env.id` | `main-failure-` and the SHA-256, in lower-case hex, of the `env.id` of the outcome that it answers, whatever that id's length | `note-` and the decision's id |
| `env.about` | `repo`, `head` | `repo`, `head`, and the decision's id as `step` |
| Recipient | `to`, the one seat with the role `controller` | `env.to`, the same |
| Text | `reason` | `text`, the same, at most 8192 characters |

The action is not `escalate`: the note of an applied `escalate` is `note.escalate`, and
`req.coordinator.again` answers one.

The ids in the examples come from these outcome ids, hashed as UTF-8 with no newline:

| Example of the note, and of the decision with `main-failure-` before it | `env.id` of the outcome |
| --- | --- |
| `tests` | `demo-main-linux-tests-01` |
| `build` | `demo-main-macos-build-01` |
| `test-in-failing-step` | `demo-main-linux-tests-02` |
| `named-steps` ("The escalation") | `demo-main-steps-tests-01` |
| `named-steps-no-earlier-pass` | `main-steps-built-clippy` |

**What counts.** The outcomes are `evt.builder.built.v5` and `evt.tester.verdict.v3`.

- A streak is of a step or of a test. Its key is the repository, the unit, the platform pair,
  `build` or `test` for the kind of outcome, the step's name and, for a test, its name in
  `tests.failures`. No id of a run, a build or a batch is in it, so it is the same for each
  main. Each step that fails has its streak, and each test that is named has its own.
- An entry of `tests.failures` whose name is its step's is the step's failure: the tester
  could read no failed test. It names no test, so it has no streak of its own and no test
  line in the text, and it does not count as a name below.
- It starts with the first `fail` and ends with the next known pass of the same key. Each
  outcome counts once, by its `env.id`.
- A step passed where its row says `pass`.
- A test passed only where the outcome proves it. The step's row has counts,
  `tests.failures` names as many tests of the step as its `failed`, this test is not among
  them, and one of these holds:
  - The row says `pass` and `skipped` is 0. Only here does a test that is gone count as
    passed.
  - The step's `cases.names` has the test, in the same spelling as in `tests.failures`.
    Today the tester adds the program to a failure's name and not to a case's. Another
    spelling proves nothing.
- Anything else leaves a test unknown: no counts, a test that may have been skipped, or one
  that a failed step may not have reached. Its streak stays open and its last known pass
  stays as it was. If it fails again, that is the same streak. The step's own streak does
  not rest on this: once the step passed, its next failure is told.
- Skipped, not-run and stopped work neither starts nor ends a streak.
  Nor does an outcome of an older main than the newest one counted for the same unit, pair
  and kind of outcome (`build` and `test` keep their newest main apart, by `main_place`).
  Where the order to that newest main is unknown, the outcome does not become the newest
  main counted.
  A pass then changes nothing; a failure is still told if no streak is open for that step or
  test, with the first line saying that the order is unknown.
  After a forced push to a new line (`doc.builder.main-line.v1`), the first outcome on the
  line that main stands on now becomes the newest main counted, and open streaks go on.
- A run of named steps ("Named steps on main") is no full run. It neither starts nor ends a
  streak and moves no last known pass.
- One decision has every streak that starts with one outcome. A later main that fails in
  the same steps and tests has no decision. One with other failures has a decision for those.

For example, test A fails on main 1. On main 2 its step passes with one case passed and one
skipped, and no names. The step's streak ends and A is unknown. If A fails on main 3, the
step starts a new streak, and the one decision names the step. A is listed there with its
last known pass, from before main 1.

If instead the step fails on main 2 in another test B and ends before it reaches A, B is
told and A is unknown, also with `skipped` 0. If A then fails on main 3, nothing is told.

**The text.** An entry for each step that failed and has a new streak, its own or a test's,
and under it its tests: each with a new streak and, where the step's is new, each other that
failed. Every entry has its own last known pass, since a test can pass while its step still
fails. In the example `test-in-failing-step`, `parse::tabs` passed on a main where the step
failed. That rests on `cases.names` of that main's outcome.

**Order and replay.** The coordinator keeps a record of each decision: its id, text and
recipient, its streaks, and for the decision and the note each `pending` or `confirmed`.

1. One write starts the streaks and makes the record, with both `pending`.
2. It publishes the decision. The hub's acknowledgement makes that `confirmed`, in a write.
3. Then it does the same with the note.

After a restart, what is `confirmed` is never published again, whatever the hub still keeps.
What is `pending` is looked up by its id. If it is there, it becomes `confirmed`. If not, it
is published as saved, under the same id. The record stays after its streaks end, for at
least as long as EVT can deliver the outcome again.

One case stays uncertain: a message went out, its acknowledgement was lost, and the hub's
copy expired before the restart. It is published again, and the readers make that harmless.
The bridge keeps `doc.bridge.note.<id>` after NOTE has dropped the note, and an id with an
`end` there is acknowledged without a second turn. A reader of the decision keys what it
does by `env.id`, so the same id is the same fact.

While the rules name no single controller, the streaks are saved with no record, and no
decision is made. Once there is one, each outcome with such a streak still open has its
decision.

**The controller's turn.** It is the seat's own turn, with the target `inbox`: no topic, no
tree, no round end, and a new session. The note gives the controller no new right.

- It may read, and use the commands that its role already has, such as `rules set`.
- It sends no note. `coordinator again` is refused, since there is no escalation and no
  worker. `req.builder.again` and `req.tester.again` are for work that was not run, and a
  failure is a result. Only the operator, or the builder after a landing, starts a full run
  of main.
- It ends with a finding: what it did, or what it could not do and who can. That is the
  summary of the turn. Nothing waits for it, and it ends no streak.

**Rollout.** In order:

1. Roles takes `note.main-failure.v1` in a controller's turn without a task (landed with
   hgl-ai#8300).
2. Bridge passes the note to the seat's own turn (landed with hgl-ai#8301).
   Every bridge that can serve the controller, also after a move, must have both installed.
   State and the other readers of `evt.coordinator.decision.v2` must take a decision without
   an issue and make no task of it.
3. The coordinator publishes the decision and sends the note (landed with hgl-ai#7984).
   It does not check step 2, so that coordinator is installed only once step 2 is installed
   everywhere, since a note sent earlier would only fail its turn.

## Named steps on main

When one failure shows in several tasks, the coordinator asks whether it is on main too
(hgl-ai#7241). Nothing lands because of the answer.

| Contract | What it says |
| --- | --- |
| `req.builder.main-steps.v1` | The coordinator's request: named steps of one recipe, for one unit and platform pair, at a commit of main |
| `doc.builder.main-steps.v1`, `evt.builder.main-steps.v1` | The build's record and its end; `main-steps-build.v1` has the fields of both |
| `doc.tester.main-steps.v1`, `evt.tester.main-steps.v1` | The same of the run, where the steps are tests; `main-steps-test.v1` has the fields of both |
| `override.coordinator.v6` | The operator's ruling, by the way `main-fault`: it is main, or it is not |
| `note.main-failure.v1` | The escalation |

**Authority.** The request has a name of its own, so the hub lets the coordinator alone send
it, and the coordinator gets no right to `req.builder.run`. A full run stays the operator's
(`req.builder.run.v4`) or the builder's own after a landing ("Automatic main runs after a
landing"). This request starts neither, and needs no opt-in of the repository.

**Admission.** As for v4 ("Full runs of a fixed main"): the authenticated sender, here
`coordinator`; `head` as the tip or an ancestor of the primary's `refs/heads/main`, with the
tip seen in `main_head`; the requested pair as one of the unit's, resolved as there; and
`main-envelope.v1`, whose `about` agrees with the body. The request is no batch and has no
`matrix`. The builder also refuses:

- no step, more than 16, one twice, or a step that the recipe at `head` does not have or
  leaves out on this pair;
- `checks-change`, which judges a change against its base. Main alone is no change. The other
  built-in checks can be named with `part` `build`.

What only shows after acceptance ends as `not-run` with the cause `invalid-request`.

**Replay.** As for v4. The build ID is claimed in one write with the request and the admission.
The same envelope ID, build ID, sender and body get the recorded acceptance, and unfinished
work goes on under the same record. Another request under either ID is refused. Only a pass with
`part` `test` reserves a run ID: in its record, before the event goes out. Recovery uses it again.

**What runs.** The named steps and what they need, from the recipes at `head`:

- `build`: the named steps and, through `needs`, each step that they rest on.
- `test`: the steps of a compile-only build, then the named test steps and the test steps that
  they rest on, each once.

A named step runs whatever its `on` and `paths` say, since it may have failed in a Ready or a
gate. `platforms`, `arch` and what the recipe leaves out still hold. A step that reads a base
gets none. The record and the events have a row for each of these steps and for no other.

**The checkout.** Every host checks out exactly `head`, also when main has moved, and
`checkout_sha` equals `head` wherever it is present. The builder reserves no run and hands nothing
over from another checkout: it ends as `not-run`, without `checkout_sha`. The tester refuses a
handoff with another `checkout_sha`, and the coordinator takes no answer from such an outcome.

**Order.** It starts only while no gate, group compile or Ready work waits that the host could
take, at the builder and at the tester. It may be paused or stopped for such work, and holds up
no landing.

**The handoff.** Only a pass with `part` `test` has one. The tester takes it as v4's: it checks
the sender and matches the event to `doc.builder.main-steps.<build>`. It fetches the pack by
build ID, which `req.builder.artifact` serves for these builds too, as the two `log` requests
serve their logs. `again` and `cancel` of both units refuse these IDs. There is no
`evt.tester.run`.

**Progress.** The build and the run state theirs as any other, in `evt.builder.progress.v1` and
`evt.tester.progress.v1`, under their own ID and with no task. Every `evt.builder.main-steps`
ends the build's, and every `evt.tester.main-steps` the run's, whatever its status. A reader
that keeps such progress clears it on these.

**The answer.** It is about the named steps alone. The same key as in "What counts" is used.

| On main | Where |
| --- | --- |
| A build step fails | Its row says `fail` |
| A test step fails in itself | Its row says `fail`, and `tests.failures` names no test of it. An entry with the step's own name names none |
| A step passes | Its row says `pass` |
| A test fails | The row of its step says `fail`, and `tests.failures` has the test under that step |
| A test passes | The outcome proves it, by the rules of "What counts" |
| Not known | Anything else, such as a build that failed before the named test steps, a step that was only needed and failed, or, for a test step's own failure, a `fail` in which a test is named |

`tests.failures` has the step, the name and the message of each failed test, as a Ready's has.

**No answer.** A refusal, `not-run`, `stopped`, "not known" or no end in the coordinator's own
time leaves it with today's send-backs. It does not ask again for that failure at that commit.
An end that comes later changes nothing. A request that waits on the hub past `env.until` is
refused as late.

**How it differs from a full run.** The outcome of a full run, whoever started it, has a row for
every step of the recipe, and a pass says that main passed on the pair. This one says nothing of
the steps that it does not name. So its events and records have names of their own, and no
reader of `evt.builder.built`, `evt.tester.verdict`, `doc.builder.build` or `doc.tester.run`
meets it. It neither starts nor ends a streak of "The controller's note of a failure", and it is
no "tested up to" commit. It is proof for no landing, gate, Ready or release, and no other work
reuses its result.

### The operator's ruling on a fault of main

`override.coordinator.v6` has the way `main-fault`. Its `item` is the failure's key: the
repository, the unit, the platform pair, `part`, the step and, where one is named, the test.
Without `test` it is the step's own failure, in which no test is named, and it covers no named
test. `value.ruling` is `main` or `not-main`. A reason is required, and the override's record
keeps it. The latest ruling on a key holds, and it outranks each answer from main up to then.

- `main`: the coordinator holds the send-backs for that failure, as after a failure on main, and
  asks for no run first. It ends with a later ruling, or when the failure is known to have passed
  on a newer main than the newest landed one at the ruling. It sends no escalation, since a
  person knows already.
- `not-main`: the tasks held for that failure go back as today. For one window of hgl-ai#7241
  (the setting, 2 hours by default) from the ruling the coordinator neither asks nor holds for
  it, whatever an open request answers.

A task with another failure beside it goes back for that one, whatever the ruling.

### The escalation

`note.main-failure.v1` carries it, with its decision, as for a full run. The failure is main's,
so the note has the repository and the tested head, and no task. `note.escalate.v1` needs one
task and would open the topic of that one alone.

- One outcome that makes the coordinator hold tasks has one decision and one note. Their ids
  come from the `env.id` of that `evt.builder.main-steps` or `evt.tester.main-steps`, as in the
  table of "The controller's note of a failure".
- The first line ends in `named steps`. Then come the steps and tests that failed, each with
  its last known pass, the held tasks with their runs, and the landings. The tasks are text:
  nobody reads them from there, and the coordinator keeps its own list. What is cut for length
  is counted, here too.
- The landings are those after the oldest last known pass among the entries, up to the tested
  head, and their line names that pass. An entry with none does not count for this. Where no
  entry has one, the line is `Landings not listed: no earlier pass known.`, as in the example
  `named-steps-no-earlier-pass`.
- Its order and replay, the controller's turn and the readers that have to come first are those
  of that section. It has no streak to save. A full run that fails in the same way is told on
  its own account.

**Rollout.** The builder and the tester take the request and the handoff first. Then the
coordinator asks (hgl-ai#7241).

The ruling needs only the coordinator, by a change-over of its override ("When a version goes").
v6 has every way of v2 to v5, so the version follows from no way:

1. The coordinator takes v6, each way of it that it serves, beside what it takes today. `wait`
   and `unwait` (hgl-ai#8002) come in v6 alone: nothing reads or writes v5.
2. Its command writes v6 for every way.
3. v2 to v4 go from its code.
4. A later contracts change deletes v2 to v5.

## The hub's store as a whole

A full store refuses every write, so all units stop at once. `hub_store` of
`evt.watcher.stall.v9` says so early, for the file store and the memory store each
(hgl-ai#8414).

**Source.** `/jsz` on the hub's monitor port, at the address `[hub_store] monitor` of the
host file. It gives the use and the limit of each store and the size of each stream. The
watcher runs on the hub's host and needs no right on the hub. A store without a limit is not
judged.

| Level | Reported when | Over when |
| --- | --- | --- |
| `high` | the store is at `hub_store_percent` or more | it is below that share |
| `critical` | it is at `hub_store_critical_percent` or more, or full in less than `hub_store_full_within` | it is below that share and no longer full within that time |

`critical` can come without `high`, where a store below the first share grows fast. The key is
store and level, so a store has at most two incidents. Each is reported once and not repeated
while it holds, also where its figures or the row in `limit` change. No event says that it is
over: after that, a new crossing is a new event.

The rows are in `stall_limits` of `doc.rules.v2`. Where one is absent, its default holds:

| Row | Default |
| --- | --- |
| `hub_store_percent` | 70 |
| `hub_store_critical_percent`, above the first | 90 |
| `hub_store_full_within`; zero: the time left is not judged | 6h |
| `hub_store_growth_over`, more than zero | 30m |

Growth is the change of the use over the last `hub_store_growth_over`, as bytes in an hour. The
watcher judges the time left, and works out `hours_left`, by the growth before any rounding.
`growth_bytes_per_hour` is that growth rounded up to a whole byte, so a store that grows, however
slowly, has at least 1.
Until the watcher has figures for that long, also after a restart, `growth_bytes_per_hour` is
absent, and the time left raises no alarm and ends none. Figures that cannot be read also
do neither. `hours_left` is there only where the store grows, in whole hours rounded down: 0
is less than an hour.

The schema cannot say these, so the reader checks them: `largest` has at most three streams,
largest first, and the second share is above the first, with the default for an absent row. A
watcher that finds rules with shares in another order takes both defaults. The `reader-bad`
examples show each.

**The version.** v9 stands alone, as [the version rule](#when-a-version-goes) asks: it has
each kind of v8, with the same fields, meaning and reader checks (the three sections on v6, v7
and v8 above), and refers to no older version. No unit writes v7 or v8, so the hub holds
neither: where the rollouts above have a unit read or write one of them, it takes v9, in the
order below.

**Rollout.** v2, v4, v6 and v9 stand side by side for a time, by the exception beside the
version rule. Each step is installed before the next one lands.

1. Both readers take v9, with the reader checks of every kind, beside v2, v4 and v6 for
   replay of what the hub still holds. State (hgl-ai#8426) and the notifier (hgl-ai#8415) do so
   now and name neither v7 nor v8, so four versions are named across all `unit.toml`.
   Both v9 readers must be installed before the watcher provides or writes v9 in step 2.
2. The watcher writes v9 and no other version (hgl-ai#8452), also for a stall recovered from
   its outbox, and reports `hub_store` (hgl-ai#8402). Its `provides` has v9 and keeps v2, v4
   and v6. A kind whose own rollout is not done is not reported yet.
3. 14 days after step 2 the last v2, v4 and v6 have left the stream. Then, by hgl-ai#8518,
   State and the notifier drop them from `consumes`, after them the watcher from `provides`,
   and the next contracts change deletes each version that no `unit.toml` names.

Before step 2 too:

- The watcher's card (`design/v3/3-contracts.md`) lists the monitor port under Reads and this
  stall under Guarantees, and its Never allows the defaults above (hgl-ai#8417).
- A row of `urgent` in `doc.rules` names `hub_store` with the level `critical`, in the
  defaults and in the rules in force (hgl-ai#8416). Without it the alarm goes to the digest
  alone.

What deploy makes of this order:

- It holds a watcher that drops a version from `provides` while an installed or kept reader
  consumes it. So in step 3 `provides` loses a version after the readers do, and that roll can
  wait until no reader keeps a version from before.
- No version of the watcher may provide v9 before step 1 is installed on every host. Once one
  that does is wanted, deploy holds each reader of v9 until that watcher is installed, and the
  watcher would go first. Until then nobody provides v9, which holds no reader.
- To go back from step 2, a new version of the watcher writes the older versions again and
  keeps v9 in `provides`. The 14 days start again once v9 alone is written.

## Programs of landed main in a turn

An implementor or a reviewer can run programs of its repository that were built from landed main (hgl-ai#7877).
`turn_programs` in `doc.rules.v2` names them, and no code names a repository or a tool.

It takes from a kept resource (`resource.v1`) the tar and its digest, and has a record of its own.
A resource's key names its inputs and no commit, a change's build can fill the store where its inputs are main's, and its producer has no network.
An author has to know the commit, and nothing that a change's build wrote may reach another's turn.

**The builder** writes `doc.builder.program.v1`, one document for a repository, platform and name.

- It looks at the tip of the configured primary's `refs/heads/main` at each `evt.lander.landed` of the repository, at its own start, when the setting changes, and at least once in each quarter of `max_age_hours`.
  The event only says when to look. The commit comes from that branch, never from a message.
- Where the tip is `kept.main_sha` and the row's `unit`, `step`, `file` and `with` are those of `kept`, no build is needed while `kept.host` has the bytes:
  - Only the builder of `kept.host` writes `current_at` alone, and only while it has the bytes of `kept.digest`. Where it has lost them, it builds the tip again.
  - Another builder of the platform builds the tip again once `current_at` is older than half of `max_age_hours`.
- In those two cases, and wherever the tip or one of the four fields differs, it claims `trying` by revision and builds the tip: `step` and what that needs, by the recipe of that commit.
  A tip that comes meanwhile is built next, and those between are left out. Gates and Ready builds go first.
- The build has a checkout and a build directory of its own. It reads no cache, artifact or resource that a change's build can write.
- It takes no output of another build, also not of a gate or a Ready with the same tree.
- Before it writes `kept` it checks that the commit is still in that branch and not older there than the `kept` before. Else it only removes its `trying`.
- The bytes of `kept` are outside the pruning of artifacts. A builder removes bytes of its own that the document no longer names.
  Where `kept.main_sha` is no longer in main, or the row is gone, it removes `kept` and its bytes.
- It publishes no built event and no proof.
  A failure is in `failed`, with optional `failed.row` holding the `unit`, `step`, `file`,
  `with` and effective `max_age_hours` that failed (hgl-ai#8610), and `kept` stays.
  The same tip is tried again only at the periodic look or after a changed row: `failed.row`
  lets a builder tell a changed row from the one that failed at the same tip after a restart.

**The bridge** reads the rules and the document when a turn starts, for its host's platform.

- It takes `kept` only where the four fields are still the row's and `current_at` is not older than `max_age_hours`.
- It fetches by `req.builder.program.v1`, checks size and digest, and unpacks into a directory named by the digest. It refuses a link, a special file and a path that climbs.
  A later turn uses the same directory. It goes when no turn uses it and no document names it.
- It has no right to `req.builder.artifact`, so it can fetch no change's build.
- Whatever is missing, too old, refused or late, the turn starts, and its row in `request.programs` has `missing`.

**Roles** gives the turn read access to `dir`.

- Roles makes one directory for the turn, which the turn cannot write, with one entry for each row that is there, called `name`. It comes last on PATH, so that it hides no other command.
  No directory of a tar is on PATH. So a file of `with`, or any other file beside a program, is never a command, also not where another row has its name and is missing.
  Examples: `turn-programs-companion-has-the-name-of-a-row` in `doc.rules.v2`, and the two `programs-companion-…` in `cmd.roles.turn.v3`.
- An entry starts `dir`/`file` by that path, with the arguments as given, so the program finds its `with` at the same relative places.
- Where the name is on PATH already, roles makes no entry and says so.
- The program runs inside the turn's own cap. Its HOME, caches and temporary files are in the turn's folder.
- The prompt has one line for each row: the name, what it is for, the first 12 digits of the commit, the age, and that the author's own change is not in it. For one with `missing` it has the name and the reason.

Order of the parts: these contracts, rules (hgl-ai#7884), the builder (hgl-ai#7881), the cards of `design/v3/3-contracts.md` (hgl-ai#7892), roles (hgl-ai#7882), the bridge (hgl-ai#7883), and then the setting.
A rules from before its part refuses the key. Its part also keeps the key to the owner and the operator, and refuses two rows with one `name`, which would share one document.
Before the bridge's part no request has `programs`. A roles from before its part ignores the field.

## Rights follow the names

A unit publishes `evt.<unit>.>`, writes `doc.<unit>.>`, and nothing else.
`contracts/<unit>/hub.toml` (`file.hub.v1`) names the unit's identity, who may send
each `req.<unit>.<name>` ("Who may ask what", page 3), and each exception:
`evt.roles.>` is published by the bridges, and a unit that writes a note says so.
`contracts/common/hub.toml` has the streams and the operator's identity, and names
once, for every unit, who sends `req.<unit>.health` (deploy, the operator) and
`req.<unit>.override` (the operator), so no unit's `hub.toml` repeats them. No file
lists every unit.

**Read rights** of a unit are not in `hub.toml`: it reads what the `consumes` of its
`unit.toml` lists. The hub's layout, which **install** applies, makes each unit's
rights from both files: what it writes from its names and its `hub.toml`, what it
reads from its `unit.toml`. An `access` row with `r` adds a read, and the layout keeps
it whatever `consumes` lists. The forge's `receiver` needs that: it has an identity but
no `unit.toml`, so `contracts/receiver/hub.toml` lists its reads. Once the layout gives
each identity only its own reads (#2479), a landing by the rules that binds a stream with
no row is refused; an override binds none. Only the notifier consumes `evt.receiver.report`,
to tell a person. No unit decides anything by `evt.receiver.*` or `doc.receiver.*`, and
no landing attempt binds them.

**Identities.** A unit has one hub identity, or, where it runs on every work host,
one for each host, such as `bridge.<host>`. `sender` names it, and the hub checks
it.

A request can name the host whose instance it is for. One that names a host goes
to that instance and to no other. One that names none goes to one instance,
whichever takes it first. Where that instance finds that the work is another
host's, it passes the request on, whole and under its id, with that host named,
and the instance that it is for answers. A request is answered once, by the
instance that acts. No unit builds a subject for this, and no asker has to know
the hosts.

For a unit with an identity on each host, the instance's host is the `<host>`
in its hub identity `<identity>.<host>`. A unit with one identity takes every
request for its unit, even when the request names a host.

`per_host = true` in a unit's `hub.toml` gives it one identity for each host. The
bridge, the builder and the tester have it: `builder.<host>` and `tester.<host>`, in
the accounts `builder` and `tester`, with the same rights and request rows on each host.

- `<host>` is the host's short name: at most 32 lower-case letters, digits and `-`, not
  first a `-`. The hub proves it by the instance's own credential. It is not a vendor's
  account, a worker or a machine's display name.
- The host of a builder or a tester has at most 24 of them: `summary.v1` caps `host`
  there, so the result of a longer one is no proof (hgl-ai#4665). **install** refuses a
  longer name before it makes the identity.
- A result from such an identity states the same host in its body: `builder.lab1`
  sends `host` `lab1`. A verdict's `builder` names the build's host, which can be another.
- A reader takes the unit from the identity and never compares `sender` with a bare
  unit name. Messages from before the change keep their bare sender and stay readable.
- Linked examples: `evt.builder.built.v2` and `evt.tester.verdict.v1`
  `from-host-identity`, `req.builder.artifact.v1` `tester-host-to-build-host` (the
  tester of one host asks the builder of another), `req.builder.run.v2`
  `iterate-on-host` and `req.tester.run.v1` `custom-on-host`.

**Changing a running service to an identity for each host** is **install**'s work
(hgl-ai#2412, hgl-ai#2776), never an effect of these files alone. The old addressed
consumer, `req_<unit>~` on `_req.<unit>.>`, refuses each new one (JetStream 10100), even
when it is empty. In order:

1. Stop new requests and automatic work. Settle effects and replies. Stop the old
   instances and keep them from starting.
2. Check who owns each consumer, its filter, and that nothing is pending or
   unacknowledged. Refuse if in doubt.
3. Apply the new layout with new credentials, and withdraw the old ones.
4. Remove only the old addressed consumers. Keep the shared `req_<unit>`, the streams,
   the documents and the history.
5. Start the new instances. An old and a new reader never overlap. After an
   interruption, check again from step 2.

## Scoped landing marks

These rules are part of `landing-attempt.v6`, `landing-attempt.v7`,
`landing-attempt.v8` and `landing-attempt.v9`
(#6844). Version 5 uses the last check and refusal format below, with
the evidence requirements under Flow landing marks above.
Dispatch by `v` alone. Refuse unknown versions. For v1 through v4 every
later matching message still refuses the push, even with extra scope fields.

| Mark | Decision and checks retained |
| --- | --- |
| v6 | v1 single by rules |
| v7 `repository` | v2 repository gate, at least two members |
| v7 `waiver` | v3 gate waiver, including the waiver document and remaining proof |
| v7 `units` | v4 unit gate, including trains of one |
| v8 | v7 repository or units train with Compile group gates below |
| v9 `repository` | v7 repository checks with exactly one member (#7149) |

Check eligibility against protected settings. Refuse a downgrade, a mixed
mode or a missing proof. Keep v1 fences and individual overrides.
Each mark binds the destination `land.repo`. For v6 take `issue` and `pr`
from `land`, for v7 through v9 from **each** ordered member. The writer copies the
task used for judgement, including the PR fallback when no task was named.
The receiver checks the repository against the destination and the members
against the locked PRs and merge chain. Compare repository names without
regard to ASCII case when checking the destination, reconciling names
within a turn and comparing the turn with every member. Require complete,
unambiguous scopes consistent with all available evidence. Refuse duplicate PRs.
The Forge facts list `issues` cannot supply a missing task.

### Repository group of one

With `write_scoped` enabled, write v9 for a rules train of exactly one
member with a full repository gate and no build compiled ahead. Keep v6
for eligible individual landings and v7 `repository` for eligible groups
of two or more. Keep the existing marks for stacks and other gates.

Apply all v7 `repository` checks except the member count. The reader
must count exactly one. Verify train eligibility, repository-only targets
and effective `group_proof` of `full` from protected settings and bound
rules. Refuse a flow land step, a kept compile or a missing release pass.

1. Under the v2 locks verify the member's task against the exact risk
   record for the locked PR and head. Check its review, visit and facts.
   Require the v2 batch subject, parents `[base, head]` in that order
   and the clean merge tree. Require `base` to be old main, `tip` to be
   the member's merge and new main, and `tree` to be its tree.
2. Derive all required repository platforms independently. For each,
   prove a passing gate build and release run from the bound records.
   Both must name `tip` as head, `base` as base_sha and the exact tree.
   Any checkout_sha must equal `tip`. Check the build comparison against
   `base`, the plan, results, artifact and originals behind reuse as for
   v7. Producers alone cannot cover a platform. Refuse missing or extra
   work. A gate on the PR head fails even with the same tree.
3. Apply Evidence and Last check below. In v9 `ok/one-member.json`, a
   later turn for demo issue 7 or PR 12 refuses both refs. A turn proved
   unrelated under step 3 of Last check passes. Apply step 4 to receipts,
   Ready and build events too.

Follow Rollout and recovery below for v9 even where earlier scoped
writes are enabled. After success publish one landed event with
`previous_main` equal to `base` and both `merge_commit` and
`resulting_main` equal to `tip`. Omit `train_remaining`.

### Evidence

Bind the union of all member and gate dependencies. Use the earliest read
per subject. A later common turn bound is valid only after checking every
intervening place against all members by the rule below. Leave the other
bounds unchanged. Require exact EVT subjects, including all of these.

- `evt.roles.ready`, `evt.roles.receipt`, `evt.roles.signoff`, `evt.bridge.turn`.
  Add `evt.roles.blocked` for an architect's bar. For a designer's read
  add that subject, `evt.roles.done` and `evt.coordinator.decision`.
- `evt.forge.pr`, `evt.forge.issue`, `evt.forge.comment`, `evt.forge.review`.
  Risk can depend on issues in other repositories.
- `evt.builder.built`, `evt.builder.not_run`, `evt.tester.verdict`,
  `evt.tester.not_run`. Work IDs include originals behind reuse.

Keep the settings digest, source visits and Forge facts. Keep exact
revisions for rules including freezes, each member's risk and all
supporting build and test records including originals. Bind the whole
owner thread set so a new thread counts. Apply strict checks to every
document and set, including absences. Keep the receiver stream allowlist
and exclude filters matching receiver events or documents. Bridge seat
documents cannot fill a gap in the receiver's interval.

### Last check before the atomic update

While Git holds both refs, hold the database and all source locks through
commit or abort. Recheck the receiver, base, sources, visits, facts,
merges and applicable gate or waiver. Check the combined hub evidence
last. Any failure refuses both refs.

1. Check stream identity including `created` and coverage. Fix one EVT tail
   T for the whole decision. Refuse inconsistent identities, missing bounds
   or any `after` beyond its stream tail.
2. Read **every** EVT sequence in (minimum EVT `after`, T] in order, even
   where no bound matches. Verify stream, sequence, subject and envelope.
   Refuse a gap, wrong place, unreadable message or subject/kind mismatch.
   For each matching bound apply only sequences strictly above its own
   `after`. Refuse unknown versions of bound events and any later match
   that steps 3 and 4 do not prove to be of other work.
3. For an `evt.bridge.turn` require a bridge sender and a valid v2 or v3 turn
   body and envelope. Resolve a worker or topic task. Check every name
   in the envelope and body, including `about`, the stamped sender seat,
   body seat, task and checkout target. Repository and task names must
   agree wherever given. Include every explicit PR as well. Refuse
   conflicting, incomplete or uncertain scope. Role, phase and head alone
   prove nothing. Pass only if every named (repository, number) differs
   from **both** the task and PR of **every** member in that repository.
   A relevant reviewer turn alone refuses, even before a withdrawal receipt.
4. For any other bound event of a v5, v6, v7, v8 or v9 attempt apply the rule in
   `units/forge/README.md`, Later events (#7131). Anything uncertain refuses.
   An event that names an issue or a PR must give its repository in the
   envelope's `about`. A repository in the body alone is not enough. The body
   must pass the contract of its stated version. An issue that only a bound
   risk record's memory of seen labels names is protected too.
5. Recheck stream identity and coverage after reading, including an empty
   interval. Refuse truncation, recreation or regression. T is the EVT
   decision point. Arrivals after T have the existing race with commit.

For example, in v7 `ok/units.json`, a receipt at 4105 refuses even though
turns were read through 4110. With unchanged evidence, 200 valid turns
at 4111–4310 for unrelated tasks allow both refs to advance. Replacing
one with a turn naming PR 12, conflicting names or an unreadable place
leaves both refs unchanged. If the first relevant turn is a review for
`Demo` issue 13 at 4200, it matches `demo` issue 13. The receiver reports
`after` 4110 and `found` 4200 in `receiver-refusal.v2`.

The receipt at 4105 is one for a member, such as PR 12. A later receipt or
`evt.forge.issue` that passes step 4 does not refuse the push.

Use the line prefix `hgl-refused-v2 ` for refusals of recognized v5, v6,
v7, v8 and v9 attempts with a readable nonce. Report the first blocking EVT message
in sequence order, skipping only events that pass by steps 3 and 4. Omit
`hub` for a gap, unreadable place or lost stream. Keep `hgl-refused ` and
`receiver-refusal.v1` for earlier marks and unreadable attempts. In v1
check bounds in attempt order and report the first match after the bound.

### Rollout and recovery

Deploy readers of both refusal prefixes in the lander and log processing
before Forge emits v2. Deploy Forge receivers (#6845), the install access
window reader and all recovery readers before enabling writers (#6850).
Include restart, renewal, set-aside and recognition of
earlier landings. Keep those readers through rollback while saved attempts
or reachable marks can name these versions. Disable writers first.

Under the lease save the exact final mark and reviews before pushing,
including any advanced turn bound. A failed read, save or lease check
stops the push. On uncertainty verify the primary, fence late attempts
and settle from Git against the entire saved mark and exact merge chain.
Never infer success from the nonce or tip alone. Never push a prefix or
replay an uncertain push. Only after confirmed success resume landed
events in order with the original IDs, once per member.

## Compile group gates

Only a rules train can use this proof (#7597, #7606). Resolve
`doc.rules.v2` at its exact KV revision as in #7605. Use
`lander.group_proof.REPO`, else the protected service default for
that repository, else `full`. Both lander and receiver must have the
same trusted defaults and train eligibility. Refuse ambiguous settings,
unknown values or unavailable rules. An absent key within the rules
document can inherit. A missing document cannot authorize compilation.

For `full` keep the existing marks and gates. Require the passing release
verdict, including after a kept compile. Neither `proof: compiled` on a
pack nor the compilation below supplies that verdict. Keep Ready,
individual landings, overrides, waivers and release work unchanged.

### Selection and execution

For `compile`, use `req.builder.compile.v1` for each required pair.
This applies both ahead and on demand. Ahead changes scheduling only.
It cannot add quick checks or reserve a pack on this path. At rules
publication and again at dispatch check the effective settings, including
inherited values. At both checks refuse `compile` for any repository
where a flow row with a `land` step can apply. Such a row requires v5.
Require a train and a valid nonempty compile plan on every required
platform. Only full gates using kept packs require a test executable
producer for compile ahead.

1. Derive the normal train's repository platforms or union of unit and
   platform pairs from every member as for v7. Keep changes undone later.
   Read the activated build recipe at published base, never step roles
   from the proposed change. Use the usual build revision (first 63 bits
   of SHA-256 of the recipe bytes, big endian). Check out the exact staged
   tip descended from base and verify its clean tree against the request.
2. Apply the gate's OS, architecture, command availability and trigger
   filters, including `train` alongside `pull-request` and the ordinary
   repository trigger comparison. Take full path coverage. Select every
   applicable `compile = "build"` or `"suites"` producer in recipe order.
   For unmarked steps the builder, lander and receiver use one reviewed
   command list in the kit, including the digests of pinned scripts.
   The lander puts SHA-256 of the exact list bytes in `classifier`.
   Each participant compares it with its own copy before using the plan.
   Refuse a mismatch with the reason `compile command list differs`.
   Verify script bytes against the list before execution.
   Never infer a producer from a step name alone. Refuse an unclassified
   Cargo or compile/build/pack candidate.
3. Include transitive step prerequisites once in recipe order. A check
   runs only as a prerequisite. Keep tool, source and SDK requirements.
   Refuse unavailable or unclassified dependencies, unreviewed resources,
   empty selection or any selected command that runs tests. Do not add
   packing, built-in checks or test steps. A producer may itself emit an
   archive. Require neither a test inventory nor a release plan.
   In `group-build-only.json` the train runs `generate` then `build`.
   The `build-only.json` examples of `req.builder.compile.v1`,
   `evt.builder.compiled.v1`, `doc.builder.compile-receipt.v1` and
   `landing-attempt.v8` pair with
   `doc.builder.compile.v1.examples/ok/with-publish-bound.json` at
   revision 870 (`after` 4000, original `seq` 4001) to show the
   corresponding passing exchange. Keep the published
   `doc.builder.compile.v1.examples/ok/build-only.json` unchanged as
   readable legacy data without `publish_bound`, which cannot prove a
   compile gate.

Only the lander sends the request. Bind `env.about` to the repository,
tip, last PR and its task as for a train build. Use the ordinary build
acceptance reply with the id. Save the request before sending. Keep one
id per job across placement and redelivery, refuse conflicting reuse.
Publish `evt.builder.progress.v1` under the job id during compilation.
Before publishing `evt.builder.compiled.v1`, read EVT stream state and
persist create-only `doc.builder.compile.v1` by job id with a fresh,
unique `event.env.id` and `publish_bound` (`created`, `after`). After
publishing the exact stored event, write create-only
`doc.builder.compile-receipt.v1` at
`doc.builder.compile-receipt.<event_id>` for every outcome (`pass`,
`fail` and `not-run`). Recover publication and receipt creation as under
First-publication receipt below. State clears progress for that job on
every compiled outcome.
Report the actual executed rows. A failed command ends in `fail`.
After acceptance, `not-run` requires a reason and a `not_run_cause`.

- `invalid-request` means a refused plan, including a missing producer.
  Stop that configuration and alarm once. Do not retry it unchanged.
- `ended` means interrupted execution, including a builder restart.
- `no-builder` means no builder can serve the requested platform.

Only `invalid-request` stops and alarms. For either other cause the
lander may ask again with a fresh id. Only a complete pass carries proof.
No tester starts or issues a verdict for this event. Neither a kept gate
nor a named program request can use this record.

### First-publication receipt

`doc.builder.compile-receipt.v1` (key `doc.builder.compile-receipt.<event_id>`)
durably ties each `evt.builder.compiled.v1` event and job to its original
EVT sequence across EVT retention gaps (#8726). Together with create-only
`doc.builder.compile.<job_id>`, it enforces a one-to-one mapping between
`job_id` and `event_id`.

- **Writer:** only the executing builder (`builder.<host>`, matching
  `doc.builder.compile.<job_id>` `event.body.host` and `event.env.sender`).
  Write create-only (`doc_create`), once; never update or delete.
- **Readers:** the Forge receiver verifies the receipt directly from
  `KV_doc_builder` under the bound `KV_doc_builder` stream identity; the
  builder checks it before recovery; the lander may read it before citing
  a compile pass (skipping replays and replacing `unproved` jobs with a
  fresh job id). No change to `hub.toml` is needed: builder already writes
  `doc.builder.>` and reads `EVT`, receiver already reads `KV_doc_builder`
  and `EVT` by sequence, and lander gains read access via `unit.toml`.
- **Continuity and certification (normal write and recovery):** both
  normal publication and recovery certify original publication by one
  rule, requiring `publish_bound` (`created`, `after`) on
  `doc.builder.compile.<job_id>` to prove continuity with the original
  publication attempt. Missing `publish_bound` (unknown origin) or EVT
  stream recreation (`now.created != publish_bound.created`) never
  certifies `proved`—even when the replacement EVT stream is intact from
  sequence 1 and `publish` returns `duplicate: false`. For example, a
  pass can land on stream A at 5, lose its acknowledgement, and retry on
  replacement stream B at 9 after a failure at B:7; B holds no earlier
  copy, so continuity with A is unprovable. On recreation or missing
  `publish_bound`, record `status: "unproved"` (for example,
  `doc.builder.compile-receipt.v1.examples/ok/unproved-evt-recreated.json`),
  refuse any citation of that job, and require a fresh job id.
- **Certifying a candidate sequence `S`:** after publishing the exact
  stored event on the normal path (or after recovery publishes when no
  earlier copy was found), first check whether
  `doc.builder.compile-receipt.<event_id>` already exists (verify
  matching `(job_id, event_id, host, compile_rev)` and keep an existing
  `proved` or `unproved` receipt without overwriting). Otherwise require
  `publish_bound` present (`floor = publish_bound.after`,
  `C = publish_bound.created`), current EVT `created == C`, `S > floor`,
  and `first_seq <= floor + 1`. Scan `evt.builder.compiled` in ascending
  order across `(floor, S]` while checking for interior deletions and
  matching `env.id == event_id` or `body.job.id == job_id`. This prevents
  a delayed writer that resumes after recovery published at 5 (and
  crashed before writing the receipt) from certifying a post-window
  republication at 9 over a failure at 7 once 5 expires.
  - If an interior deletion precedes any match, or `created != C`, or
    `first_seq > floor + 1`, or `publish_bound` is absent, create the
    receipt with `status: "unproved"` and a concise `reason`; never
    certify `proved`. If `publish` returned `duplicate: true`, confirm
    the exact saved event is retained in EVT before settling delivery
    (keeping delivery pending to retry with the same `env.id` if the
    duplicate place was deleted).
  - Otherwise let `S_orig` be the earliest match in `(floor, S]` with
    `(floor, S_orig]` intact. Verify exact stored event equality
    (`env.fixed()` and `body` equal) at `S_orig` and at every subsequent
    match in `(S_orig, S]` (including `S`). If any match has conflicting
    content, alarm and create `status: "unproved"` (never `proved`).
  - Re-verify EVT `created == C` and intact `(floor, S_orig]` after
    reading, then create `doc.builder.compile-receipt.<event_id>`
    create-only (`doc_create`) with `status: "proved"`, `job_id`,
    `event_id`, `host`, `compile_rev`, `evt_created: C` and
    `seq: S_orig`. On `Conflict`, accept only an identical `proved`
    receipt at `S_orig` or an existing matching `unproved` receipt;
    never overwrite or delete.
- **Lost-receipt recovery:** when `doc.builder.compile.<job_id>` has an
  unsettled publication or receipt obligation (for example, crash after
  persist or after publication and before receipt creation), check
  `doc.builder.compile-receipt.<event_id>` first:
  - If `status: "proved"` is present, verify matching
    `(job_id, event_id, host, compile_rev)` and stop without
    republishing, then settle recovery.
  - If `status: "unproved"` is present, verify matching
    `(job_id, event_id, host, compile_rev)` and keep the receipt
    permanently `unproved` (never overwrite or delete it). While terminal
    delivery has not yet been confirmed, ensure idempotent delivery of
    the exact saved `evt.builder.compiled.v1` with the same `env.id`
    before settling recovery so state always clears progress
    (`design/v3/3-contracts.md`, What holds for every contract, points 5
    and 7): skip publish only if `fetch(event_id)` already finds the
    exact saved event retained (alarming on conflicting content);
    otherwise publish with the same `env.id`. If `publish` returns
    `duplicate: true`, confirm via `read_at(place)` (or `fetch(event_id)`)
    that the exact saved event is actually retained in EVT (alarming on
    conflicting content); a duplicate acknowledgement for a deleted place
    stores no event, so if missing, do not settle—keep delivery pending
    and retry with the same `env.id`, leaving the receipt permanently
    `unproved`.
  - If the receipt is absent, retry on transient hub errors without
    writing any receipt. If `publish_bound` is absent, EVT `created`
    differs from `publish_bound.created`, or `first_seq > floor + 1`,
    create the `unproved` receipt first, then run the `unproved` delivery
    confirmation above before settling recovery.
    Otherwise scan `evt.builder.compiled` from `floor + 1` through `tail`
    in ascending order checking for interior deletions:
    1. If `env.id == event_id` or `body.job.id == job_id` is found at
       earliest `S_orig` with `(floor, S_orig]` intact, run the exact
       match/conflict check and `proved` receipt creation at `S_orig`
       above without republishing, then settle recovery.
    2. If an interior deletion precedes any match, create the `unproved`
       receipt first, then run the `unproved` delivery confirmation
       above before settling recovery.
    3. If the scan reaches `tail` with no match and `(floor, tail]`
       intact, publish the exact saved event with the same `env.id` to
       obtain `S` and certify `S` by the single rule above. Settle
       recovery once `proved` is written at `S_orig`; if certification
       writes `unproved`, settle only after confirming a non-duplicate
       store or retained exact event for a `duplicate: true` reply
       (keeping delivery pending to retry with the same `env.id` if the
       duplicate place is missing).

### Receiver and recovery

Write `landing-attempt.v8` for compile trains only. Keep the v7 checks
under Scoped landing marks, including mode, membership, review, settings,
merge chain, evidence bounds, last locked check, atomic update and
recovery. Publish `train_remaining` for each remaining suffix as in v7.
Replace only the full gate proof as follows.

- Require the mark's `rules_rev` to equal both the `$KV.doc_rules.rules`
  bound and the current revision. Read it from the bound stream and
  independently verify train eligibility and effective `compile` for
  the destination. Recheck the bound under locks before moving either ref.
  Each job retains its dispatch revision, which cannot exceed the mark's.
  A rules change requires a fresh mark. If `compile` still applies, cite
  the original jobs again where all work inputs still match. For example,
  `ok/later-rules.json` at revision 32 cites the job dispatched at 31.
  A switch to `full` ends use of those jobs.
- Both lander and receiver recompute selection above. Require exactly one
  row per required pair, including `repository` on each required platform.
  Bind `evt.builder.compiled` in addition to the v7 subjects and each
  exact `$KV.doc_builder.compile.<id>` revision. Read distinct original
  EVT places through the bound. Verify subject, version, proved builder
  identity for the host, envelope, immutable create-only
  `doc.builder.compile.<id>` matching the stored event and lander request,
  and unique job and event ids.
- Verify each cited place `C` against `doc.builder.compile-receipt.<event_id>`
  in `KV_doc_builder` under the bound `KV_doc_builder` stream identity,
  rechecking under the Forge landing locks. Require a create-only PUT
  with no later revision or deletion, valid `doc.builder.compile-receipt.v1`,
  `status: "proved"`, matching `job_id`, `event_id`, `host`,
  `compile_rev` equal to the bound `$KV.doc_builder.compile.<id>` revision,
  `evt_created` equal to the bound `EVT` stream `created`, and `seq == C`.
  Require `doc.builder.compile.<id>` to carry `publish_bound` with
  `publish_bound.created == receipt.evt_created` and
  `receipt.seq > publish_bound.after` (refusing missing `publish_bound`
  or a recreated EVT stream such as
  `doc.builder.compile-receipt.v1.examples/reader-bad/recreated-evt-stream.json`).
  Refuse missing, modified, deleted, `unproved`, mismatched or
  conflicting receipts, and refuse if any retained event in
  `[first_seq, C)` shares `event_id` or `job_id`.
- An expired prefix (`first_seq <= C`) or interior deletion strictly
  before `C` does not refuse a fresh job whose receipt proves `seq == C`.
  Require continuous intact EVT coverage (no expiry past `C`, no interior
  deletions, no stream recreation) across `[C, bound.after]` and through
  the locked tail `T` in Last check: refuse any gap that may conceal
  superseding work. Within `(C, bound.after]`, allow an exact identical
  replay of a cited pass (`env.fixed()` and `body` equal) and refuse any
  conflicting reuse of `event_id` or `job_id`. Refuse any other
  conflicting or superseding `evt.builder.compiled` in `(C, bound.after]`
  unless an immutable `proved` receipt and matching immutable
  `doc.builder.compile.<job_id>` (with matching `publish_bound.created`
  and `seq > publish_bound.after`) prove it is an exact identical replay
  of an event originally published on the same `evt_created` strictly
  before `C`. A replay can never become the original: for an expired
  pass at 5 (`doc.builder.compile-receipt.v1.examples/ok/expired-original.json`,
  job `20261231-120000-aa0005`, event `compiled-train-14-pass-5`, host
  `lab1`, revision 865), a failure at 7 and an identical replay at 9, a
  mark citing `compiled: 9` (binding
  `$KV.doc_builder.compile.20261231-120000-aa0005` at revision 865 and
  `evt.builder.compiled` `after: 10`) is refused because the receipt
  fixes the original at 5. If
  the receipt was lost before 5 expired, citing 9 is likewise refused
  either when the receipt is absent or when it is replaced by a matching
  `unproved` receipt for the same job, event `compiled-train-14-pass-5`,
  host `lab1` and revision 865 (replacing only `status`, `evt_created`
  and `seq` in `expired-original.json` with `status: "unproved"` and a
  `reason`, in the shape of `ok/unproved-coverage-lost.json`). Citing 5
  is refused because 5 is unretained and 7 supersedes it.
- Match all routing and job fields including base, tip, Git tree, pair
  (write `aarch64` as `arm64` in the mark), recipe revision and purpose.
  Require pass with exactly the expected ordered passing rows. Reject
  omissions, extras, repeats, skips, jobs marked `reused`, superseded work, prefix
  results and mixed proofs. A predicted job counts only if it proves
  the exact final inputs. Never interpret an older mark as compile.

Deploy hub rights, the same kit command list to all three participants,
the Forge receiver reader for `doc.builder.compile-receipt.v1`, builder
support writing `publish_bound` and `doc.builder.compile-receipt.v1`
(including lost-receipt recovery), the state reader for
`evt.builder.compiled`, and all mark and recovery readers in separate
changes before enabling `landing-attempt.v8` writers and `compile` rules
on affected hubs. Refuse unsupported versions, unproved positions and
missing evidence. Never fall back to a weaker gate.

## Stall keys, overdue waits and cleared events

`evt.watcher.stall.v10` stands alone with no reference to earlier versions (hgl-ai#8944). It
keeps every kind of v9 unchanged, requires `key` on every stall so a reader can correlate
repeats and endings, and adds `wait_overdue` for overdue `wait.v1` records (`Overdue` and
`Wait` in `kit/src/wait.rs`).

- **`wait_overdue`:** key `wait:<unit>:<item>`, where `<unit>` matches `unit` and `<item>` is
  the item part of `doc.<unit>.wait.<item>` (`task.<repo>.<issue>`, `pull.<repo>.<pr>`,
  `message.<id>`, `pass.<repo>`). Three causes: `unnamed` (no wait record past
  `stall_limits.wait.unnamed`; `on`, `says`, `owed_by`, `until` and `way` absent), `late`
  (`until` passed by more than `stall_limits.wait.grace`), and `old` (`now - since` past
  `stall_limits.wait.oldest`). `late` and `old` require `on`, `owed_by` and `until`, and take
  optional `says` and `way` from the wait record.
- **`evt.watcher.cleared.v1`:** published by the watcher when a stall's `key` leaves its
  active ledger. Carries `key`, `event` (the `env.id` of the last stall event for that key)
  and `at` (UTC). No hub rights change is needed (`watcher` publishes `evt.watcher.>`).

**Rollout.** `evt.watcher.stall.v9` already has readers (`state`, `notifier`) and its writer
(`watcher`), and `evt.watcher.stall` stands under the version exception of hgl-ai#8414
(hgl-ai#8518). Follow [When a version goes](#when-a-version-goes): readers take v10 and
`evt.watcher.cleared.v1` before the watcher writes them, and old stall versions drop once the
hub holds none (or under an explicit ruling before adding a fifth version to `unit.toml`).

## Coordinator's hand

`doc.coordinator.hand.v1` is one document (`doc.coordinator.hand`) written by the coordinator
from its own `in_hand` and `waits_for_owner` rules (`units/coordinator/src/cap.rs`,
hgl-ai#8944). Readers read it fresh instead of recomputing tasks in hand from seat documents.

- Fields: `at` (UTC), optional `limit` (`tasks_in_hand` in force; `0` pauses new assignments;
  absent when unset), `in_hand` and `waiting_for_owner`.
- Both task lists are sorted by `(repo, issue)`, name each task at most once and are disjoint
  (reader checks). `in_hand` may temporarily exceed `limit` when a task resumes from waiting
  for the owner or when `tasks_in_hand` is lowered.
- No hub rights change is needed (`coordinator` writes `doc.coordinator.>`).

## Deploy's unit conclusion

`doc.deploy.unit.v1` (key `doc.deploy.unit.<unit>`, `<unit>` in `key-token.v1` form) is the
deploy service's rollout conclusion for one unit across its target hosts (hgl-ai#8944).
Readers read it fresh instead of recomputing rollout state from `doc.deploy.set` and
`doc.deploy.host.*`.

- Fields: `unit` (matches key), `at` (UTC), optional `wanted` (commit SHA), `state`
  (`rolled`, `rolling`, `waiting`, `stalled`, `blocked`), optional `reason`, `way` and
  `order`, and `hosts` (by host name, carrying `installed`, `wanted`, `state`, `reason`,
  `way` and `order`).
- `rolled` requires `wanted` at the unit level and forbids `reason`, `way` and `order` at
  both unit and host level; `stalled` and `blocked` require `reason`; a `rolling` host
  requires `order`.
- No hub rights change is needed (`deploy` writes `doc.deploy.>`). `units/deploy/src/unit_plan.rs`
  currently uses the same `doc.deploy.unit.` prefix for internal plan storage; the deploy
  writer task reconciles the two before publishing `doc.deploy.unit.v1`.
