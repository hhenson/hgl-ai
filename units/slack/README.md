# Slack

The v3 Slack face of the owner channel (`design/v3/3-contracts.md`, **console and slack**).
Shows the owner's threads (`doc.owner.thread.*`) and the latest status report
(`doc.notifier.report`) in Slack, and sends the owner's replies, conversation starts,
closes and answers to unit **owner** via `req.owner.answer` (v2).

- Provides nothing of its own; the kit serves `req.slack.health` and `req.slack.override`
  (`skip`, `unskip`).
- Consumes `doc.owner.thread.v1`, `doc.notifier.report.v1`, `doc.rules.v2`,
  `req.owner.answer.v2`, `req.owner.find.v1` and `find-result.v1`.
- Keeps its own delivery receipts, thread mappings, native origins, permalinks and
  startup status under `doc.slack.*`, which no other unit reads.
- Commands: `hgl-ai slack serve`, `health`, `override skip|unskip MESSAGE --reason ...`.

The health command reads the local Slack settings and asks the running service
for its checks using the operator credential from `[hub]`.

## Configuration

The unit reads only `[slack]` of the host file (`HGL_AI_HOST_FILE`), with `[slack.hub]`
holding the hub URL and NKey seed path:

```toml
[slack]
team = "T..."
channel = "C..."
design_channel = "C..."    # optional; app mentions here address the architect
status_channel = "C..."    # optional; outbound-only status digests
user = "U..."
handle = "Owner"
api_base = "https://slack.example/api"
permalink_origins = [".slack.example"]
console_url = "https://console.example"
timezone = "UTC"
secret_dir = "/path/to/secrets"  # optional; defaults to the host file's directory

[slack.hub]
url = "nats://hub.example"
credential = "~/example/slack.nk"
```

`slack-app.token` (`xapp-...`) and `slack-bot.token` (`xoxb-...`) live in `secret_dir` as
regular mode-0600 files owned by the service user.

## Live operating settings

Slack reads the `slack` section of `doc.rules.rules` as it starts new work.
Removing a key restores its fallback. An invalid section leaves the last
usable values in effect and appears in Slack's document health check.
An operation already waiting keeps its deadline.

| Key | Fallback | Applies to |
| --- | --- | --- |
| `answer_seconds` | Local value, or 15 seconds | Unit owner reply |
| `timezone` | Local value, or UTC | Digest and terminal thread timestamps |
| `delivery_timeout` | 45 seconds | A document delivery attempt |
| `healthy` | 60 seconds | Session age before retry backoff resets |
| `retry_after` | 30 seconds | Recovery of a pending post or edit |
| `reconnect_cap` | 120 seconds | Backoff ceiling before a Slack Retry-After or recovery deadline |
| `web_timeout` | 10 seconds | Slack Web API requests and Socket Mode handshakes |
| `wait` | 300 seconds | Reply to the operator's `slack override` command |
| `text_limit` | 40,000 | Incoming owner text in characters and outgoing top-level escaped text in bytes, subject to message-specific limits |

Workspace identity, recipients, endpoints, trusted permalink origins, Slack
tokens and hub credentials come from local configuration. The digest's section
counts, Markdown and block caps, option buttons, quote cap and recovery clock
skew have no live keys in this contract.

## Source in v2

Copied, not linked, from v2 at `main` commit `96f595fd`:

- `crates/slack/src/lib.rs` -> `src/lib.rs` (put behind `doc.owner.thread.*` and `req.owner.answer` v2)
- `crates/slack/src/interaction.rs` -> `src/interaction.rs`
- `crates/slack/src/web.rs` -> `src/web.rs`
- `crates/slack/src/digest.rs` -> `src/digest.rs` (put behind `doc.notifier.report`)
- `crates/slack/src/retry.rs` -> `src/retry.rs`
- `crates/hgl-ai/src/cmd/slack.rs` -> `src/program.rs`
- `crates/config/src/slack.rs` -> `src/settings.rs` (with `OwnerTimeZone` from `crates/config/src/owner.rs`)

Not carried: the pre-check of an answer with `fold` in `publish_action` (unit **owner**
refuses invalid actions in its reply to `req.owner.answer`).

## Tests

- `cargo test --locked` runs the unit tier (`tests/hgl_ai_slack`) and the contract tests
  (`tests/contracts`).
- From the repository root, `sh ci/v3-gate.sh --integration --hub slack` runs
  `integration.toml`. The `integration` target starts the real program on a live
  JetStream hub. The `integration_engine` target exercises the adapter against
  local HTTP and WebSocket servers.
