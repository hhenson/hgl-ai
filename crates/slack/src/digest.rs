//! Outbound-only delivery of console-generated status digests.

use anyhow::Result;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{Feed, StreamMsg};
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_owner::check_id;
use hgl_ai_owner::digest::{self, Digest};
use hgl_ai_proto::{SLACK_STATUS_FEED, parse_stamp};
use serde_json::{Value, json};

use crate::{Adapter, Backoff, Marker, Post, interaction, pause};

impl Adapter<'_> {
    pub(crate) async fn status_loop(&self) {
        let Some(channel) = self.cfg.status_channel.as_deref() else {
            return;
        };
        let mut retry = Backoff::default();
        while let Err(e) = self.web.verify_channel(channel).await {
            pause(&mut retry, Some(e), "Slack status channel").await;
        }
        self.outbound_loop(Some(channel)).await;
    }

    pub(crate) async fn open_status_feed(&self, channel: &str) -> Result<Feed> {
        let subject = digest::subject(&self.cfg.team, channel);
        Ok(self
            .bus
            .owner_feed(SLACK_STATUS_FEED, vec![subject])
            .await?)
    }

    pub(crate) async fn deliver_digest(&self, channel: &str, message: &StreamMsg) -> Result<()> {
        if message.subject != digest::subject(&self.cfg.team, channel) {
            return Ok(());
        }
        let Ok(batch) = serde_json::from_slice::<Digest>(&message.payload) else {
            tracing::warn!(seq = message.seq, "unreadable Slack digest");
            return Ok(());
        };
        let Some(through) = DateTime::from_timestamp(batch.through, 0) else {
            return Ok(());
        };
        if batch.v != digest::VERSION || batch.is_empty() {
            return Ok(());
        }
        let (text, blocks) = render(&batch, through, &self.console_origin, self.timezone);
        // Posted without blocks when Slack permanently refuses them: the console
        // keeps every report the digest could not fit or format.
        let fallback = format!("{text}\n\nFull digest: {}/", self.console_origin);
        let event = format!("status-{}-{channel}-{}", self.cfg.team, batch.through);
        let key = format!("{}.{}.digest.{}", self.cfg.team, channel, batch.through);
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
            None,
        )
        .await?;
        Ok(())
    }
}

/// Short reports use their actual length. Longer reports share the remaining
/// Markdown budget so every preview can link to its original.
fn report_sections(
    batch: &Digest,
    through: DateTime<Utc>,
    timezone: OwnerTimeZone,
) -> Vec<(u64, String)> {
    let mut reports: Vec<_> = batch
        .reports
        .iter()
        .take(digest::REPORTS)
        .map(|report| {
            let at = parse_stamp(&report.at).unwrap_or(through);
            let heading = format!("{}\n\n", timezone.format(at));
            let body = digest::preview(&report.body, digest::MARKDOWN_LIMIT);
            (report.seq, format!("{heading}{body}"))
        })
        .collect();

    let mut lengths: Vec<_> = reports
        .iter()
        .map(|(_, text)| text.chars().count())
        .collect();
    lengths.sort_unstable();
    let mut remaining = digest::MARKDOWN_LIMIT;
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

struct Blocks {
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
        self.items
            .push(interaction::console_link(&format!("{console}/")));
        self.items
    }
}

fn overflow_note(console: &str) -> Value {
    json!({ "type": "section", "text": {
        "type": "mrkdwn",
        "text": format!("… more in the console: <{console}/|Open in console>"),
        "verbatim": true,
    }})
}

fn render(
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
            .map(|s| digest::preview(s, 120))
            .collect::<Vec<_>>()
            .join("\n");
        section(
            &mut text,
            &mut blocks,
            &format!("Preferred train order\n{rows}"),
        );
    }

    for (seq, markdown) in report_sections(batch, through, timezone) {
        fallback(&mut text, &digest::preview(&markdown, 512));
        blocks.push(json!({ "type": "markdown", "text": markdown }));
        blocks.push(interaction::console_link(&format!(
            "{console}/#status-{seq}"
        )));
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
        for decision in batch.decisions.iter().take(digest::DECISIONS) {
            section(
                &mut text,
                &mut blocks,
                &digest::preview(&timezone.line(&decision.preview), 360),
            );
            if check_id(&decision.thread).is_ok() {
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
    if !batch.decisions.is_empty() {
        blocks.push(interaction::console_link(&format!("{console}/#decisions")));
    }
    if !batch.questions.is_empty() {
        section(&mut text, &mut blocks, "Open p2 questions");
        for question in batch.questions.iter().take(digest::QUESTIONS) {
            section(
                &mut text,
                &mut blocks,
                &digest::preview(&question.title, 200),
            );
            if check_id(&question.id).is_ok() {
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
        blocks.push(interaction::console_link(&format!("{console}/questions")));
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
            "v": digest::VERSION, "through": 0, "reports": [], "decisions": [],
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
            "v": digest::VERSION, "since": start.timestamp(), "through": end.timestamp(),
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
        let body = "z".repeat(digest::MARKDOWN_LIMIT - prefix.len());
        let batch: Digest = serde_json::from_value(json!({
            "v": digest::VERSION, "through": 0, "reports": [{"at": "", "seq": 1, "body": body}],
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        })).unwrap();
        let reports = report_sections(&batch, DateTime::UNIX_EPOCH, OwnerTimeZone::default());
        assert_eq!(reports[0].1.chars().count(), digest::MARKDOWN_LIMIT);
        assert!(reports[0].1.ends_with(&body));
    }

    #[test]
    fn short_reports_leave_room_for_a_longer_report_in_full() {
        let body = "z".repeat(9000);
        let batch: Digest = serde_json::from_value(json!({
            "v": digest::VERSION, "through": 0,
            "reports": [{"at": "", "seq": 1, "body": body}, {"at": "", "seq": 2, "body": "ok"}],
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        })).unwrap();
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
        let reports: Vec<_> = (1..=digest::REPORTS)
            .map(|seq| json!({ "at": "", "seq": seq, "body": body }))
            .collect();
        let batch: Digest = serde_json::from_value(json!({
            "v": digest::VERSION, "through": 0, "reports": reports,
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        })).unwrap();
        let (fallback, blocks) = render(
            &batch,
            DateTime::UNIX_EPOCH,
            "https://console.example",
            serde_json::from_str("\"Asia/Dubai\"").unwrap(),
        );
        let mut total = 0;
        for i in 0..digest::REPORTS {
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
        let reports: Vec<_> = (1..=digest::REPORTS)
            .map(|seq| json!({ "at": "20261129T234000Z", "seq": seq, "body": body }))
            .collect();
        let decisions: Vec<_> = (1..=digest::DECISIONS)
            .map(|i| json!({ "thread": format!("q-{i:08}"), "preview": "decision ".repeat(200) }))
            .collect();
        let questions: Vec<_> = (1..=digest::QUESTIONS)
            .map(|i| json!({ "id": format!("q-{i:08}"), "title": "question ".repeat(200) }))
            .collect();
        let train: Vec<_> = (0..30)
            .map(|i| format!("train {i}: {}", "x".repeat(200)))
            .collect();
        let batch: Digest = serde_json::from_value(json!({
            "v": digest::VERSION, "through": 0,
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
        assert!(markdown <= digest::MARKDOWN_LIMIT);
        assert!(!text.is_empty() && text.chars().count() <= crate::SLACK_TEXT_LIMIT);
    }
}
