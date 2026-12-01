//! Console-generated Slack batches (OWN-1, OWN-9).

use hgl_ai_proto::SLACK_DIGEST_PREFIX;
use serde::{Deserialize, Serialize};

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
    let mut text = hgl_ai_proto::redact::redact(text);
    if let Some((end, _)) = text.char_indices().nth(limit) {
        text.truncate(end);
        text.push('…');
    }
    text
}

pub fn subject(team: &str, channel: &str) -> String {
    format!("{SLACK_DIGEST_PREFIX}.{team}.{channel}")
}

pub fn is_subject(subject: &str) -> bool {
    subject
        .strip_prefix(SLACK_DIGEST_PREFIX)
        .is_some_and(|tail| tail.starts_with('.'))
}

/// One persisted batch is also the checkpoint for the next round.
#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
pub struct Report {
    pub seq: u64,
    pub at: String,
    pub body: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Question {
    pub id: String,
    pub title: String,
}
