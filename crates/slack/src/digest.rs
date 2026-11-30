//! Outbound-only delivery of console-generated status digests.

use anyhow::Result;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{Feed, StreamMsg};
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
        let (text, blocks) = render(&batch, through, &self.console_origin);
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
            },
            None,
        )
        .await?;
        Ok(())
    }
}

/// Short reports use their actual length. Longer reports share the remaining
/// Markdown budget so every preview can link to its original.
fn report_sections(batch: &Digest, through: DateTime<Utc>) -> Vec<(u64, String)> {
    let mut reports: Vec<_> = batch
        .reports
        .iter()
        .take(digest::REPORTS)
        .map(|report| {
            let at = parse_stamp(&report.at).unwrap_or(through);
            let heading = format!("{} UTC\n\n", at.format("%d %b %H:%M"));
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

fn render(batch: &Digest, through: DateTime<Utc>, console: &str) -> (String, Vec<Value>) {
    let title = format!("Status digest · {} UTC", through.format("%d %b %H:%M"));
    let mut text = String::new();
    let mut blocks = Vec::new();
    section(&mut text, &mut blocks, &title);

    for (seq, markdown) in report_sections(batch, through) {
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
                &digest::preview(&decision.preview, 360),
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
    blocks.push(interaction::console_link(&format!("{console}/")));
    (text, blocks)
}

fn fallback(text: &mut String, part: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    pulldown_cmark_escape::escape_html_body_text(text, part).expect("writing to a string");
}

fn section(text: &mut String, blocks: &mut Vec<Value>, part: &str) {
    fallback(text, part);
    blocks.extend(interaction::text_blocks(part));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_at_slacks_limit_stays_intact() {
        let prefix = "01 Jan 00:00 UTC\n\n";
        let body = "z".repeat(digest::MARKDOWN_LIMIT - prefix.len());
        let batch: Digest = serde_json::from_value(json!({
            "v": digest::VERSION, "through": 0, "reports": [{"at": "", "seq": 1, "body": body}],
            "questions": [], "decisions": [], "more_questions": 0, "more_decisions": 0, "more_reports": 0
        })).unwrap();
        let reports = report_sections(&batch, DateTime::UNIX_EPOCH);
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
            report_sections(&batch, DateTime::UNIX_EPOCH)[0]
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
        let (fallback, blocks) = render(&batch, DateTime::UNIX_EPOCH, "https://console.example");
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
}
