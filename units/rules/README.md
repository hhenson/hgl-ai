# rules

The Linux service owns `doc.rules.rules`. Start it with `serve` and its
`[rules.hub]` settings. Commands use the caller's identity.

```text
hgl-ai rules show [--revision N]
hgl-ai rules set KEY JSON --reason TEXT [--by NAME] [--thread ID] [--if-revision N]
hgl-ai rules set --request FILE
hgl-ai rules log
hgl-ai rules revert N --reason TEXT [--by NAME] [--thread ID] [--if-revision N]
hgl-ai hold set (--host HOST | --seat SEAT ... | --all | --covers JSON) --reason TEXT [--by NAME] [--until STAMP]
hgl-ai hold clear (ID ... | --host HOST | --seat SEAT ... | --all) [--by NAME] [--reason TEXT]
hgl-ai hold list
```

A value is JSON. Use null to remove it. A request file holds the body of
`req.rules.set.v1`. A stale conditional write exits 3. The owner channels
are console, slack and operator. Only they may change `runbook`, `seat`,
`context`, `screen_rules`, `review`, an account's host, user or runtime,
`fleet.bridge_hosts` or `fleet.owner_only`. The controller may not name
those keys. Its field edits, replacements and reverts must leave their
effective values unchanged. Review rows compare in full because even an
empty selector can name a group. Elsewhere absent, null and empty maps
are equal at any depth, screen rules compare with their defaults, bridge seats are
sets, and an absent `owner_only` is the default list. Deploy can set
a roll-back pin and manage its own restart holds. A bridge stamps the
controller role. Holds expire on scheduler ticks.

The document's revision is the bucket sequence. A journal reserves each
change by compare-and-set. On restart or retry the writer finishes the
pending document, immutable archive, event and request receipt before
taking another edit. `doc.rules.archive.rN` retains the document and event
beyond the bucket history. Login reports are ordered by event position.

## Review history

Set `review` as JSON or edit `review.reviewers.NAME`. Every edit and
revert checks the whole resulting policy. Older documents may omit it.

For #2410 and #2658, read `doc.rules.rules` and its positive revision N.
Require a rules-authored `evt.rules.changed.v1` naming N (event ID
`rules-rev-N`). Rules publishes it only after archiving the change.
Read `doc_get_at("doc.rules.rules", N)` and require the same revision and
entire document. Validate `doc.rules.v2` and the review rows. Missing,
unreadable or inconsistent evidence leaves required review unproved.
Recheck current rules before dispatch and judge again if N changed.
Consumers need no access to the journal or archive format.

## Source

Copied from v2 `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (#2390).
The hold types and command, fleet checks, seat and duration checks, screen
rules, runbook, usage policy, schedule and timer checks come from proto,
config and the CLI. The bus revision check, runbook archive and capability
decision line now cover the entire document. The initial limits and urgent
events come from the v2 values in the fleet contract example. The embedded
schema reader follows the state unit. No v2 package is linked.

The mix replaces pools and capability cells (#2445). Control seats use
account and model rows. The bridge supplies login observations. The
scheduler owns firing and the notifier owns delivery.

Review rows (#2900) come from v2 `0cb43f9d704156dfccfe040feea0f391d7b18663`,
`crates/proto/src/review_policy.rs` and `review_facts.rs`. Carried strict
types, closed values, `Policy::validate`, both dated fixtures and their
tests, malformed rows, and revision agreement cases. The JSON schema
replaces TOML shape checks. Rules already owns versioning and attribution,
so the separate PolicyDoc envelope, TOML parser limits and storage key
tests stay in v2. Receipt facts, glob matching and judging belong to
the consumers.
