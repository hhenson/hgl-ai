//! Outbound-only delivery of status digests from `doc.notifier.report`
//! (`doc.notifier.report.v1`). Moved from v2's `crates/slack/src/digest.rs` and
//! `crates/owner/src/digest.rs`.

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::redact::redact;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::model::check_id;
use crate::retry::Backoff;
use crate::settings::OwnerTimeZone;
use crate::web::{ApiError, Marker};
use crate::{Adapter, DELIVERY_TIMEOUT, HEALTHY, Post, interaction, pause, schema};

/// The document written by unit notifier.
pub const REPORT_DOC: &str = "doc.notifier.report";

/// Version 2 carries only structured decision previews.
pub const VERSION: u32 = 2;

// At these window limits the digest fits in one Slack message (50 blocks).
pub const REPORTS: usize = 6;
/// Slack counts the text of every native Markdown block against one message limit.
pub const MARKDOWN_LIMIT: usize = 12_000;
pub const DECISIONS: usize = 6;
pub const QUESTIONS: usize = 8;

/// Redact before clipping so a preview cannot expose the prefix of a credential.
pub fn preview(text: &str, limit: usize) -> String {
    let mut text = redact(text);
    if let Some((end, _)) = text.char_indices().nth(limit) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// `doc.notifier.report.v1` fields rendered to Slack.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Digest {
    pub v: u32,
    /// Inclusive start of the window in Unix seconds, absent on older batches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    /// Exclusive end of the report and question window, in Unix seconds.
    pub through: i64,
    pub reports: Vec<Report>,
    pub decisions: Vec<Decision>,
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub train: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<(usize, usize)>,
    pub more_reports: usize,
    pub more_decisions: usize,
    pub more_questions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Decision {
    pub thread: String,
    pub preview: String,
}

impl Digest {
    pub fn is_empty(&self) -> bool {
        self.reports.is_empty()
            && self.decisions.is_empty()
            && self.questions.is_empty()
            && self.train.is_empty()
            && self.conflicts.is_none_or(|(conflicts, _)| conflicts == 0)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Report {
    pub seq: u64,
    pub at: String,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Question {
    pub id: String,
    pub title: String,
}

impl Adapter {
    pub(crate) async fn status_loop(&self) {
        let Some(channel) = self.cfg.status_channel.as_deref() else {
            return;
        };
        let mut retry = Backoff::default();
        while let Err(e) = self.web.verify_channel(channel).await {
            pause(&mut retry, Some(e), "Slack status channel").await;
        }
        let mut retries = Backoff::default();
        loop {
            let started = Instant::now();
            let result = self.drain_status(channel).await;
            if started.elapsed() >= HEALTHY {
                retries = Backoff::default();
            }
            pause(&mut retries, result.err(), "Slack status report").await;
        }
    }

    pub(crate) async fn drain_status(&self, channel: &str) -> Result<()> {
        let mut watch = self.hub.doc_watch(REPORT_DOC).await?;
        let mut retries = Backoff::default();
        while let Some(doc) = watch.next().await {
            let doc = doc?;
            if doc.is_deleted() || doc.value.is_null() {
                continue;
            }
            let _unit = self.quiesce.unit().await;
            let delivery = timeout(DELIVERY_TIMEOUT, self.deliver_digest(channel, &doc.value))
                .await
                .context("Slack digest delivery timed out")
                .and_then(|result| result);
            if let Err(error) = delivery {
                if ApiError::permanent(&error) {
                    tracing::error!(
                        revision = doc.revision.0,
                        "Slack digest delivery refused permanently; continuing: {error}"
                    );
                    retries = Backoff::default();
                } else {
                    let delay = retries.delay(Some(&error));
                    tracing::warn!(
                        revision = doc.revision.0,
                        ?delay,
                        "Slack digest delivery pending: {error}"
                    );
                    drop(_unit);
                    sleep(delay).await;
                    return Err(error);
                }
            } else {
                retries = Backoff::default();
            }
        }
        Ok(())
    }

    pub(crate) async fn deliver_digest(&self, channel: &str, value: &Value) -> Result<()> {
        if !schema::accepts("doc.notifier.report.v1", value) {
            tracing::warn!("unreadable Slack digest: not doc.notifier.report.v1");
            self.record_refused(REPORT_DOC, true);
            return Ok(());
        }
        self.record_refused(REPORT_DOC, false);
        let Ok(batch) = serde_json::from_value::<Digest>(value.clone()) else {
            tracing::warn!("unreadable Slack digest");
            return Ok(());
        };
        let Some(through) = DateTime::from_timestamp(batch.through, 0) else {
            return Ok(());
        };
        if batch.v != VERSION || batch.is_empty() {
            return Ok(());
        }
        let (text, blocks) = render(&batch, through, &self.console_origin, self.timezone);
        // Posted without blocks when Slack permanently refuses them: the console
        // keeps every report the digest could not fit or format.
        let fallback = if self.console_origin.is_empty() {
            text.clone()
        } else {
            format!("{text}\n\nFull digest: {}/", self.console_origin)
        };
        let event = format!("status-{}-{channel}-{}", self.cfg.team, batch.through);
        let key = format!(
            "doc.slack.{}.{}.digest.{}",
            self.cfg.team, channel, batch.through
        );
        let marker = Marker {
            event,
            question: "status".into(),
            state_event: None,
        };
        self.post_once(
            &key,
            marker,
            Post {
                channel,
                parent: None,
                text: &text,
                blocks: &blocks,
                fallback: &fallback,
            },
        )
        .await?;
        Ok(())
    }
}

/// Short reports use their actual length. Longer reports share the remaining
/// Markdown budget so every preview can link to its original.
pub fn report_sections(
    batch: &Digest,
    through: DateTime<Utc>,
    timezone: OwnerTimeZone,
) -> Vec<(u64, String)> {
    let mut reports: Vec<_> = batch
        .reports
        .iter()
        .take(REPORTS)
        .map(|report| {
            let at = parse_stamp(&report.at).unwrap_or(through);
            let heading = format!("{}\n\n", timezone.format(at));
            let body = preview(&report.body, MARKDOWN_LIMIT);
            (report.seq, format!("{heading}{body}"))
        })
        .collect();

    let mut lengths: Vec<_> = reports
        .iter()
        .map(|(_, text)| text.chars().count())
        .collect();
    lengths.sort_unstable();
    let mut remaining = MARKDOWN_LIMIT;
    for (i, len) in lengths.into_iter().enumerate() {
        let share = remaining / (reports.len() - i);
        if len > share {
            for (_, text) in &mut reports {
                if text.chars().count() > share {
                    text.truncate(text.char_indices().nth(share - 1).unwrap().0);
                    text.push('…');
                }
            }
            break;
        }
        remaining -= len;
    }
    reports
}

/// Slack rejects a message with more than 50 blocks. One slot is reserved for
/// the console link; when content has to be left out, the slot before it says so.
const SLACK_BLOCKS: usize = 50;

pub struct Blocks {
    items: Vec<Value>,
    overflow: bool,
}

impl Blocks {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            overflow: false,
        }
    }

    fn push(&mut self, block: Value) {
        if self.items.len() < SLACK_BLOCKS - 1 {
            self.items.push(block);
        } else {
            self.overflow = true;
        }
    }

    fn finish(mut self, console: &str) -> Vec<Value> {
        if self.overflow {
            self.items.pop();
            self.items.push(overflow_note(console));
        }
        if !console.is_empty() {
            self.items
                .push(interaction::console_link(&format!("{console}/")));
        }
        self.items
    }
}

fn overflow_note(console: &str) -> Value {
    if console.is_empty() {
        return json!({
            "type": "section",
            "text": { "type": "plain_text", "text": "… more in the console" }
        });
    }
    json!({ "type": "section", "text": {
        "type": "mrkdwn",
        "text": format!("… more in the console: <{console}/|Open in console>"),
        "verbatim": true,
    }})
}

pub fn render(
    batch: &Digest,
    through: DateTime<Utc>,
    console: &str,
    timezone: OwnerTimeZone,
) -> (String, Vec<Value>) {
    let end = timezone.format(through);
    let title = match batch
        .since
        .and_then(|since| DateTime::from_timestamp(since, 0))
    {
        Some(start) => format!("Status digest · {} to {end}", timezone.format(start)),
        None => format!("Status digest · through {end}"),
    };
    let mut text = String::new();
    let mut blocks = Blocks::new();
    section(&mut text, &mut blocks, &title);

    if let Some((conflicts, checked)) = batch.conflicts {
        section(
            &mut text,
            &mut blocks,
            &format!("PRs conflicting with main: {conflicts} of {checked} checked"),
        );
    }

    if !batch.train.is_empty() {
        let rows = batch
            .train
            .iter()
            .take(30)
            .map(|s| preview(s, 120))
            .collect::<Vec<_>>()
            .join("\n");
        section(
            &mut text,
            &mut blocks,
            &format!("Preferred train order\n{rows}"),
        );
    }

    for (seq, markdown) in report_sections(batch, through, timezone) {
        fallback(&mut text, &preview(&markdown, 512));
        blocks.push(json!({ "type": "markdown", "text": markdown }));
        if !console.is_empty() {
            blocks.push(interaction::console_link(&format!(
                "{console}/#status-{seq}"
            )));
        }
    }
    if batch.more_reports > 0 {
        section(
            &mut text,
            &mut blocks,
            &format!("{} more status reports in the console", batch.more_reports),
        );
    }
    if !batch.decisions.is_empty() {
        section(&mut text, &mut blocks, "Decisions");
        for decision in batch.decisions.iter().take(DECISIONS) {
            section(
                &mut text,
                &mut blocks,
                &preview(&timezone.line(&decision.preview), 360),
            );
            if !console.is_empty() && check_id(&decision.thread).is_ok() {
                blocks.push(interaction::console_link(&format!(
                    "{console}/t/{}",
                    decision.thread
                )));
            }
        }
    }
    if batch.more_decisions > 0 {
        section(
            &mut text,
            &mut blocks,
            &format!("{} more entries in the decision log", batch.more_decisions),
        );
    }
    if !batch.decisions.is_empty() && !console.is_empty() {
        blocks.push(interaction::console_link(&format!("{console}/#decisions")));
    }
    if !batch.questions.is_empty() {
        section(&mut text, &mut blocks, "Open p2 questions");
        for question in batch.questions.iter().take(QUESTIONS) {
            section(&mut text, &mut blocks, &preview(&question.title, 200));
            if !console.is_empty() && check_id(&question.id).is_ok() {
                blocks.push(interaction::console_link(&format!(
                    "{console}/t/{}",
                    question.id
                )));
            }
        }
    }
    if batch.more_questions > 0 {
        section(
            &mut text,
            &mut blocks,
            &format!("{} more p2 questions", batch.more_questions),
        );
        if !console.is_empty() {
            blocks.push(interaction::console_link(&format!("{console}/questions")));
        }
    }
    (text, blocks.finish(console))
}

fn fallback(text: &mut String, part: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    pulldown_cmark_escape::escape_html_body_text(text, part).expect("writing to a string");
}

/// `text_blocks` splits at 2,900 characters, so every section stays inside
/// Slack's 3,000-character text limit.
fn section(text: &mut String, blocks: &mut Blocks, part: &str) {
    fallback(text, part);
    for block in interaction::text_blocks(part) {
        blocks.push(block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_renders_preferred_order_as_plain_text() {
        let batch: Digest = serde_json::from_value(json!({
            "v": VERSION, "through": 0, "reports": [], "decisions": [],
            "questions": [], "train": ["alpha #7: ready", "alpha #3: waiting-review"],
            "conflicts": [1, 3],
            "more_reports": 0, "more_decisions": 0, "more_questions": 0
        }))
        .unwrap();
        let (text, blocks) = render(
            &batch,
            DateTime::UNIX_EPOCH,
            "https://console.example.com",
            OwnerTimeZone::default(),
        );
        assert!(text.contains("PRs conflicting with main: 1 of 3 checked"));
        assert!(text.contains("alpha #7: ready\nalpha #3: waiting-review"));
        assert_eq!(blocks[2]["text"]["type"], "plain_text");
    }

    #[test]
    fn digest_renders_window_reports_and_decisions_in_owner_zone() {
        let start = parse_stamp("20261129T220000Z").unwrap();
        let end = parse_stamp("20261130T010000Z").unwrap();
        let mut stored = json!({
            "v": VERSION, "since": start.timestamp(), "through": end.timestamp(),
            "reports": [{ "seq": 7, "at": "20261129T234000Z", "body": "**Landed** repo#1." }],
            "decisions": [{ "thread": "q-00000001", "preview": "20261129T234000Z q-00000001 Owner: Proceed" }],
            "questions": [], "more_reports": 0, "more_decisions": 0, "more_questions": 0,
        });
        let batch: Digest = serde_json::from_value(stored.clone()).unwrap();
        let dubai = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        let console = "https://console.example.com";
        let (text, blocks) = render(&batch, end, console, dubai);
        let window = "Status digest · 2026-11-30 02:00 +04:00 to 2026-11-30 05:00 +04:00";
        let report = "2026-11-30 03:40 +04:00\n\n**Landed** repo#1.";
        assert!(text.starts_with(window));
        assert_eq!(blocks[0]["text"]["text"], window);
        assert_eq!(blocks[1], json!({ "type": "markdown", "text": report }));
        assert!(text.contains(report));
        assert!(text.contains("2026-11-30 03:40 +04:00 q-00000001 Owner: Proceed"));
        assert_eq!(serde_json::to_value(batch).unwrap(), stored);

        stored.as_object_mut().unwrap().remove("since");
        let legacy = serde_json::from_value(stored).unwrap();
        let (text, _) = render(&legacy, end, console, OwnerTimeZone::default());
        assert!(text.starts_with("Status digest · through 2026-11-30 01:00 UTC\n"));
        assert!(text.contains("2026-11-29 23:40 UTC\n\n**Landed** repo#1."));
    }

    #[test]
    fn report_at_slacks_limit_stays_intact() {
        let prefix = "1970-01-01 00:00 UTC\n\n";
        let body = "z".repeat(MARKDOWN_LIMIT - prefix.len());
        let batch: Digest = serde_json::from_value(json!({
            "v": VERSION, "through": 0, "reports": [{"at": "", "seq": 1, "body": body}],
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        }))
        .unwrap();
        let reports = report_sections(&batch, DateTime::UNIX_EPOCH, OwnerTimeZone::default());
        assert_eq!(reports[0].1.chars().count(), MARKDOWN_LIMIT);
        assert!(reports[0].1.ends_with(&body));
    }

    #[test]
    fn short_reports_leave_room_for_a_longer_report_in_full() {
        let body = "z".repeat(9000);
        let batch: Digest = serde_json::from_value(json!({
            "v": VERSION, "through": 0,
            "reports": [{"at": "", "seq": 1, "body": body}, {"at": "", "seq": 2, "body": "ok"}],
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        }))
        .unwrap();
        assert!(
            report_sections(&batch, DateTime::UNIX_EPOCH, OwnerTimeZone::default())[0]
                .1
                .ends_with(&body)
        );
    }

    #[test]
    fn native_markdown_survives_as_text_and_fits_the_combined_slack_limit() {
        let raw =
            "## Landed\n\n**ready** <!channel> <script> [bad](javascript:void) \"blocks\": []";
        let body = format!("{raw}\n\ntoken=synthetic-secret\n\n{}", "📌".repeat(12_000));
        let reports: Vec<_> = (1..=REPORTS)
            .map(|seq| json!({ "at": "", "seq": seq, "body": body }))
            .collect();
        let batch: Digest = serde_json::from_value(json!({
            "v": VERSION, "through": 0, "reports": reports,
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        }))
        .unwrap();
        let (fallback, blocks) = render(
            &batch,
            DateTime::UNIX_EPOCH,
            "https://console.example",
            serde_json::from_str("\"Asia/Dubai\"").unwrap(),
        );
        let mut total = 0;
        for i in 0..REPORTS {
            let report = &blocks[1 + 2 * i];
            assert_eq!(report["type"], "markdown");
            let markdown = report["text"].as_str().unwrap();
            assert!(markdown.contains(raw));
            assert!(markdown.contains("[redacted]"));
            assert!(!markdown.contains("synthetic-secret"));
            assert!(markdown.ends_with('…'));
            total += markdown.chars().count();
            let link = blocks[2 + 2 * i]["text"]["text"].as_str().unwrap();
            assert!(link.contains(&format!("https://console.example/#status-{}|", i + 1)));
        }
        assert!(total <= 12_000);
        assert!(fallback.contains("&lt;!channel&gt;"));
        assert!(!fallback.contains("synthetic-secret"));
    }

    #[test]
    fn oversized_digest_stays_within_slack_limits_and_links_the_overflow() {
        let body = format!("## Landed\n\n{}", "word 📌 ".repeat(4_000));
        let reports: Vec<_> = (1..=REPORTS)
            .map(|seq| json!({ "at": "20261129T234000Z", "seq": seq, "body": body }))
            .collect();
        let decisions: Vec<_> = (1..=DECISIONS)
            .map(|i| json!({ "thread": format!("q-{i:08}"), "preview": "decision ".repeat(200) }))
            .collect();
        let questions: Vec<_> = (1..=QUESTIONS)
            .map(|i| json!({ "id": format!("q-{i:08}"), "title": "question ".repeat(200) }))
            .collect();
        let train: Vec<_> = (0..30)
            .map(|i| format!("train {i}: {}", "x".repeat(200)))
            .collect();
        let batch: Digest = serde_json::from_value(json!({
            "v": VERSION, "through": 0,
            "reports": reports, "decisions": decisions, "questions": questions,
            "train": train, "conflicts": [2, 9],
            "more_reports": 3, "more_decisions": 2, "more_questions": 4,
        }))
        .unwrap();
        let console = "https://console.example.com";
        let (text, blocks) = render(
            &batch,
            DateTime::UNIX_EPOCH,
            console,
            OwnerTimeZone::default(),
        );
        assert!(blocks.len() <= SLACK_BLOCKS, "{} blocks", blocks.len());
        assert_eq!(
            blocks.last(),
            Some(&interaction::console_link(&format!("{console}/")))
        );
        assert!(blocks.iter().any(|block| {
            block["text"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("more in the console"))
        }));
        let mut markdown = 0;
        for block in &blocks {
            match block["type"].as_str().unwrap() {
                "section" => {
                    let part = block["text"]["text"].as_str().unwrap();
                    assert!(!part.is_empty());
                    assert!(
                        part.chars().count() <= 3_000,
                        "{} chars",
                        part.chars().count()
                    );
                }
                "markdown" => markdown += block["text"].as_str().unwrap().chars().count(),
                kind => panic!("unexpected block {kind}"),
            }
        }
        assert!(markdown <= MARKDOWN_LIMIT);
        assert!(!text.is_empty() && text.chars().count() <= crate::SLACK_TEXT_LIMIT);
    }
}
