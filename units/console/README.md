# Console

One page on which the owner sees what v3 does. First slice of hgl-ai#2403 (hgl-ai#3825).
It only reads: no button, no route that writes, and no message sent for the page.

- Provides nothing of its own; the kit's `health`, and `override` with `skip` and `unskip`.
- Consumes the documents in `unit.toml`. Of all but tasks and timelines the page is given
  only the fields that it shows (`SOURCES` in `src/feed.rs`).
- Commands: `hgl-ai console serve`, `health`, `override skip|unskip MESSAGE --reason ...`.

## The page

- **Tasks**, by `state`: in work, waits for a person, waits for something else, the queue,
  landed. A row has the step in words, since when, each worker as `model @ account`, the
  rounds of review and the pull request.
- **A task's timeline**, by its link: `doc.state.timeline.<repo>.<n>`, newest first. It is
  read again when the task's document changes.
- **Health**, `#health`. Each build and test run that has not ended: for how long, how long
  it usually takes, the step that runs and what was left out as not needed. No count of
  steps, since those left out are in it. Then each service on each host, as it was last
  stated.
- **Accounts**, `#accounts`: each window of each account, how much is used, when it resets
  and when it is forecast to be spent.

It derives nothing. A row is put in a group by its own fields and in the queue in the order
of `hgl-ai status`. `for: room` is in the queue and is never shown as a question to a
person. Open issues that are not labelled ready are counted, not listed. A state, a reason or
an event that this version does not know is shown as it is stated. A document that is not as
its contract has it is named on the page and not shown. Known secrets and home paths are
masked.

Missing in the documents, asked for on hgl-ai#3825:

- `doc.state.task`: the issue's `title`, which the page shows once it is there, and
  `for: room` where the coordinator parked a task for want of a free place.
- `doc.builder.build` and `doc.tester.run`: the rows of `steps` while it runs. Until then
  the step comes from the task's `progress`, and work without a task has none.
- `doc.state.host`: whether a service runs now. Deploy looks at one once, after it has
  installed it, and `units` holds only that it started, without the time.

## Live

The service follows the documents with one watch for each source and holds them in memory,
a build or a test run until it has ended.
`api/live` is one stream (server-sent events) for each open page: all there is, then each
change. A slow page is given the last of several changes. A beat comes where nothing changes.

- **The hub is lost:** the service asks it at each `hub_check_seconds`. The page says since
  when, and keeps what it had.
- **The console is lost:** no beat for three times `beat_seconds`, or the connection ended.
  The page says so and connects again by itself.

## Reach

Plain HTTP on loopback, behind the TLS proxy of the private network, as v2's console without
a certificate. **There is no sign-in yet: who reaches the proxy reads the page.** A request
must name the console in `Host`, by `url` or its loopback address, so a page of another site
cannot read it through a name of its own. All links in the page are relative, so the proxy
may give it a path.

## Settings

`[console]` of the host file. It is read again at each check of the hub, so no change needs a
restart, but for `port`. A bad value keeps the last good one of its key. The health check
`settings` shows the values in force and what is wrong.

```toml
[console]
port = PORT                                                   # required; on loopback
url = "https://console.example"                               # the proxy's name for it
issue_url = "https://forge.example/owner/{repo}/issues/{n}"   # optional
pr_url = "https://forge.example/owner/{repo}/pulls/{n}"       # optional

[console.hub]
url = "nats://hub.example"
credential = "/path/to/console.nk"
```

| `[console.tuning]` | Default | Range | |
| --- | --- | --- | --- |
| `landed_hours` | 24 | 1 to 720 | How long a task that landed is shown |
| `hub_check_seconds` | 5 | 1 to 300 | Between two checks of the hub, and before a failed read is tried again |
| `hub_answer_seconds` | 5 | 1 to 60 | How long such a check waits for the hub's answer |
| `beat_seconds` | 10 | 1 to 300 | Without a change until the page hears a beat |

## Source in v2

Looked at `7e7fb5aa4897f95bbdd8ff064d8382f447ba4eeb`.

| From | To | Changed |
| --- | --- | --- |
| The headers and the embedded files of `crates/console/src/lib.rs` | `src/web.rs` | No route of an owner action |
| The rule for `listen` in `crates/config/src/console.rs` | `src/settings.rs` | `port`: loopback alone, with no certificate of its own |
| The tokens of `crates/console/web/src/index.css` | `web/app.css` | Dark by the browser's setting |

**Not taken:** `hub.ts`, `store.ts` and `tables.ts`, by which v2's page reads the hub's
buckets itself with a viewer's key. v3 has no such key, and the documents already say what
those files join. What is left is two tables, so the page is plain files with no build step,
and the unit's gate needs no npm. The pages of hgl-ai#2403 that take input can bring v2's
React sources when they move.

From units: `redact.rs` and `schema.rs` from state; `build.rs`, `way.rs` and the shape of
`settings.rs` from the notifier.

Run `sh ci/v3-gate.sh --hub console` on Linux, and with `--integration` for the real program
on a live hub and the page's own tests, which need `node`.
