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
pub(super) const COVERAGE: &str = "\
CREATE TABLE IF NOT EXISTS coverage(stream TEXT, subject TEXT, seq INTEGER, PRIMARY KEY(stream,subject));
CREATE TABLE IF NOT EXISTS coverage_gap(stream TEXT, subject TEXT, gap INTEGER, at TEXT, PRIMARY KEY(stream,subject));";

/// The statement that keeps one event of the stream made at this time.
pub(super) type Row = fn(&str, &Message) -> Result<String>;

/// Highest EVT sequence not covered continuously from 1, with the hub time of
/// the first retained event after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Gap {
    pub seq: u64,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize)]
struct Position {
    seq: u64,
}

#[derive(Deserialize)]
struct GapRow {
    gap: u64,
    at: String,
}

impl GapRow {
    fn parse(self) -> Result<Option<Gap>> {
        if self.gap == 0 {
            return Ok(None);
        }
        let at = self.at.parse().context("invalid coverage gap time")?;
        Ok(Some(Gap { seq: self.gap, at }))
    }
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

fn gap_sql(stream: &str, subject: &str, gap: Option<Gap>) -> String {
    let (seq, at) = match gap {
        Some(g) => (g.seq, g.at.to_rfc3339()),
        None => (0, String::new()),
    };
    format!(
        "INSERT INTO coverage_gap VALUES('{stream}','{subject}',{seq},'{at}')
         ON CONFLICT(stream,subject) DO UPDATE SET
           gap=CASE WHEN excluded.gap>gap THEN excluded.gap ELSE gap END,
           at=CASE WHEN excluded.gap>gap THEN excluded.at ELSE at END;"
    )
}

fn read_gap(db: &mut Database, stream: &str, subject: &str) -> Result<Option<GapRow>> {
    let mut rows: Vec<GapRow> = db.rows(&format!(
        "SELECT gap, at FROM coverage_gap WHERE stream='{stream}' AND subject='{subject}';"
    ))?;
    Ok(rows.pop())
}

/// Publish each complete retained interval in one transaction. Expiry only
/// advances the lower edge. Concurrent hooks can extend the same interval
/// without regressing its end. A timeout leaves completed chunks.
pub(super) async fn extend(source: &Reader, b: &Bound, db: &mut Database, row: Row) -> Result<()> {
    extend_inner(source, b, db, row, false).await?;
    Ok(())
}

/// Like [`extend`], and also records whether any sequence before `b.after` was
/// missed because it expired before indexing (including on a cold start).
pub(super) async fn extend_checked(
    source: &Reader,
    b: &Bound,
    db: &mut Database,
    row: Row,
) -> Result<Option<Gap>> {
    extend_inner(source, b, db, row, true).await
}

async fn extend_inner(
    source: &Reader,
    b: &Bound,
    db: &mut Database,
    row: Row,
    track_gap: bool,
) -> Result<Option<Gap>> {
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
    let mut gap = None;
    let mut record_gap = false;
    if track_gap {
        match read_gap(db, &stream, subject)? {
            Some(row) => gap = row.parse()?,
            None if saved > 0 => {
                // An older index without gap tracking cannot prove continuous
                // coverage through `saved`.
                let missing = saved.max(first - 1);
                let boundary = missing.checked_add(1).context("invalid EVT place")?;
                let at = source.event_time(boundary).await?;
                gap = Some(Gap { seq: missing, at });
                record_gap = true;
            }
            None => {}
        }
        if first > saved.saturating_add(1) {
            let missing = first - 1;
            if gap.is_none_or(|g| missing > g.seq) {
                let at = source.event_time(first).await?;
                gap = Some(Gap { seq: missing, at });
                record_gap = true;
            }
        }
    }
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
        if track_gap && first > after.saturating_add(1) {
            let missing = first - 1;
            if gap.is_none_or(|g| missing > g.seq) {
                let at = source.event_time(first).await?;
                gap = Some(Gap { seq: missing, at });
            }
        }
        let gap_stmt = if track_gap {
            gap_sql(&stream, subject, gap)
        } else {
            String::new()
        };
        db.text(&format!(
            "BEGIN IMMEDIATE;
             {}INSERT INTO coverage VALUES('{stream}','{subject}',{end})
             ON CONFLICT(stream,subject) DO UPDATE SET seq=max(seq,excluded.seq);
             {gap_stmt}
             COMMIT;",
            batches.concat()
        ))?;
        record_gap = false;
        after = end.max(first - 1);
    }
    if !track_gap {
        return Ok(None);
    }
    if record_gap {
        let gap_stmt = gap_sql(&stream, subject, gap);
        db.text(&format!("BEGIN IMMEDIATE;\n{gap_stmt}\nCOMMIT;"))?;
    }
    match read_gap(db, &stream, subject)? {
        Some(row) => row.parse(),
        None => Ok(gap),
    }
}
