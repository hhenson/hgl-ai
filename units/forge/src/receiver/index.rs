//! Index the immutable places of an EVT subject in private state. Each read goes
//! on where the last one ended, so one that timed out is not done again.
use super::{
    facts::Database,
    hub::{Bound, Reader},
};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_kit::{Message, Place, hub::EVENTS};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// How far each subject is indexed. It goes before the caller's own table.
pub(super) const COVERAGE: &str = "CREATE TABLE IF NOT EXISTS coverage(stream TEXT, subject TEXT, seq INTEGER, PRIMARY KEY(stream,subject));";

/// The statement that keeps one event of the stream made at this time.
pub(super) type Row = fn(&str, &Message) -> Result<String>;

#[derive(Deserialize)]
struct Position {
    seq: u64,
}

/// What a later delivery of the same event repeats.
pub(super) fn digest(msg: &Message) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        msg.env.fixed(),
        &msg.body,
    ))?)))
}

async fn range(source: &Reader, b: &Bound, mut start: u64, end: u64, row: Row) -> Result<String> {
    let stream = b.created.to_rfc3339();
    let mut sql = String::new();
    while start <= end {
        let Some((seq, subject, data)) = source.next_value(b, start).await? else {
            break;
        };
        if seq > end {
            break;
        }
        let msg = Message::decode(&data, Place::new(EVENTS, seq))
            .ok()
            .with_context(|| format!("invalid envelope at {seq}"))?;
        ensure!(msg.env.kind == subject, "wrong event subject at {seq}");
        sql.push_str(&row(&stream, &msg)?);
        sql.push('\n');
        start = seq.checked_add(1).context("invalid EVT place")?;
    }
    Ok(sql)
}

/// Publish each complete retained interval in one transaction. Expiry only
/// advances the lower edge. Concurrent hooks can extend the same interval
/// without regressing its end. A timeout leaves completed chunks.
pub(super) async fn extend(source: &Reader, b: &Bound, db: &mut Database, row: Row) -> Result<()> {
    let stream = b.created.to_rfc3339();
    let subject = b.subject.as_str();
    ensure!(
        subject.starts_with("evt.")
            && subject
                .bytes()
                .all(|c| c.is_ascii_lowercase() || matches!(c, b'.' | b'_')),
        "unexpected indexed subject"
    );
    let rows: Vec<Position> = db.rows(&format!(
        "SELECT seq FROM coverage WHERE stream='{stream}' AND subject='{subject}';"
    ))?;
    let saved = rows.first().map_or(0, |p| p.seq);
    let first = source.coverage(b, saved).await?;
    let mut after = saved.max(first - 1);
    while after < b.after {
        let end = b.after.min(after.saturating_add(2048));
        // Disjoint searches avoid a round trip per historical event in series.
        let width = (end - after).div_ceil(64);
        let batches: Vec<String> = stream::iter((after + 1..=end).step_by(width as usize))
            .map(|start| {
                let last = end.min(start.saturating_add(width - 1));
                range(source, b, start, last, row)
            })
            .buffer_unordered(64)
            .try_collect()
            .await?;
        // A message missed because it aged out while scanning is below
        // this floor. Never query the index for that lost prefix.
        let first = source.coverage(b, after).await?;
        db.text(&format!(
            "BEGIN IMMEDIATE;
             {}INSERT INTO coverage VALUES('{stream}','{subject}',{end})
             ON CONFLICT(stream,subject) DO UPDATE SET seq=max(seq,excluded.seq);
             COMMIT;",
            batches.concat()
        ))?;
        after = end.max(first - 1);
    }
    Ok(())
}
