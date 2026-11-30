//! Outbound-only delivery of console-generated status digests.

use anyhow::Result;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{Feed, StreamMsg};
use hgl_ai_config::OwnerTimeZone;
use hgl_ai_owner::check_id;
use hgl_ai_owner::digest::{self, Digest};
use hgl_ai_proto::{SLACK_STATUS_FEED, parse_stamp};
use serde_json::Value;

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
    let mut blocks = Vec::new();
    section(&mut text, &mut blocks, &title);

    for report in &batch.reports {
        let at = parse_stamp(&report.at).unwrap_or(through);
        let report_text = format!("{}\n{}", timezone.format(at), report.body);
        section(&mut text, &mut blocks, &report_text);
        blocks.push(interaction::console_link(&format!(
            "{console}/#status-{}",
            report.seq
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
        for decision in &batch.decisions {
            section(&mut text, &mut blocks, &timezone.line(&decision.preview));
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
        for question in &batch.questions {
            section(&mut text, &mut blocks, &question.title);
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

fn section(text: &mut String, blocks: &mut Vec<Value>, part: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(part);
    blocks.extend(interaction::text_blocks(part));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn digest_renders_window_reports_and_decisions_in_owner_zone() {
        let start = parse_stamp("20261129T220000Z").unwrap();
        let end = parse_stamp("20261130T010000Z").unwrap();
        let mut stored = json!({
            "v": digest::VERSION, "since": start.timestamp(), "through": end.timestamp(),
            "reports": [{ "seq": 7, "at": "20261129T234000Z", "body": "Landed repo#1." }],
            "decisions": [{ "thread": "q-00000001", "preview": "20261129T234000Z q-00000001 Owner: Proceed" }],
            "questions": [], "more_reports": 0, "more_decisions": 0, "more_questions": 0,
        });
        let batch: Digest = serde_json::from_value(stored.clone()).unwrap();
        let dubai = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        let console = "https://console.example.com";
        let (text, blocks) = render(&batch, end, console, dubai);
        let window = "Status digest · 2026-11-30 02:00 +04:00 to 2026-11-30 05:00 +04:00";
        assert!(text.starts_with(window));
        assert_eq!(blocks[0]["text"]["text"], window);
        assert!(text.contains("2026-11-30 03:40 +04:00\nLanded repo#1."));
        assert!(text.contains("2026-11-30 03:40 +04:00 q-00000001 Owner: Proceed"));
        assert_eq!(serde_json::to_value(batch).unwrap(), stored);

        stored.as_object_mut().unwrap().remove("since");
        let legacy = serde_json::from_value(stored).unwrap();
        let (text, _) = render(&legacy, end, console, OwnerTimeZone::default());
        assert!(text.starts_with("Status digest · through 2026-11-30 01:00 UTC\n"));
        assert!(text.contains("2026-11-29 23:40 UTC\nLanded repo#1."));
    }
}
