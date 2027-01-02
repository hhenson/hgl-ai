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
CREATE TABLE IF NOT EXISTS coverage_gap(stream TEXT, subject TEXT, gap INTEGER, PRIMARY KEY(stream,subject));";

/// The statement that keeps one event of the stream made at this time.
pub(super) type Row = fn(&str, &Message) -> Result<String>;

#[derive(Deserialize)]
struct Position {
    seq: u64,
}

#[derive(Deserialize)]
struct GapRow {
    gap: u64,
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

pub(super) fn gap_after(saved: u64, prior: Option<u64>, first: u64) -> u64 {
    let mut gap = match prior {
        Some(g) => g,
        // An older index row without gap tracking cannot prove continuous
        // coverage through `saved`.
        None if saved > 0 => saved.max(first - 1),
        None => 0,
    };
    if first > saved.saturating_add(1) {
        gap = gap.max(first - 1);
    }
    gap
}

fn gap_sql(stream: &str, subject: &str, gap: u64) -> String {
    format!(
        "INSERT INTO coverage_gap VALUES('{stream}','{subject}',{gap})
         ON CONFLICT(stream,subject) DO UPDATE SET gap=max(gap,excluded.gap);"
    )
}

fn read_gap(db: &mut Database, stream: &str, subject: &str) -> Result<Option<u64>> {
    let mut rows: Vec<GapRow> = db.rows(&format!(
        "SELECT gap FROM coverage_gap WHERE stream='{stream}' AND subject='{subject}';"
    ))?;
    Ok(rows.pop().map(|r| r.gap))
}

/// Publish each complete retained interval in one transaction. Expiry only
/// advances the lower edge. Concurrent hooks can extend the same interval
/// without regressing its end. A timeout leaves completed chunks.
pub(super) async fn extend(source: &Reader, b: &Bound, db: &mut Database, row: Row) -> Result<()> {
    extend_inner(source, b, db, row, false).await?;
    Ok(())
}

/// Like [`extend`], and returns the highest EVT sequence not continuously
/// covered from sequence 1 (0 when every sequence through `b.after` was
/// scanned with no prefix gap and no interior deletions).
pub(super) async fn extend_checked(
    source: &Reader,
    b: &Bound,
    db: &mut Database,
    row: Row,
) -> Result<u64> {
    extend_inner(source, b, db, row, true).await
}

async fn extend_inner(
    source: &Reader,
    b: &Bound,
    db: &mut Database,
    row: Row,
    track_gap: bool,
) -> Result<u64> {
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
    let prior = if track_gap {
        read_gap(db, &stream, subject)?
    } else {
        None
    };
    let mut gap = if track_gap {
        gap_after(saved, prior, first)
    } else {
        0
    };
    let mut record_gap = track_gap && prior != Some(gap);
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
        // this floor. Interior deletions fail `coverage` before commit.
        let first = source.coverage(b, after).await?;
        if track_gap && first > after.saturating_add(1) {
            gap = gap.max(first - 1);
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
        return Ok(0);
    }
    if record_gap {
        let gap_stmt = gap_sql(&stream, subject, gap);
        db.text(&format!("BEGIN IMMEDIATE;\n{gap_stmt}\nCOMMIT;"))?;
    }
    Ok(read_gap(db, &stream, subject)?.unwrap_or(gap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_tracks_cold_starts_and_expiry_without_losing_warm_coverage() {
        // Cold start at sequence 1 has no gap; at sequence 7 has gap through 6.
        assert_eq!(gap_after(0, None, 1), 0);
        assert_eq!(gap_after(0, None, 7), 6);
        // Warm continuous index keeps gap=0 when older sequences expire behind `saved`.
        assert_eq!(gap_after(7, Some(0), 7), 0);
        assert_eq!(gap_after(7, Some(0), 8), 0);
        // An idle expiry past `saved + 1` opens a gap.
        assert_eq!(gap_after(7, Some(0), 9), 8);
        // Existing gaps never shrink.
        assert_eq!(gap_after(9, Some(6), 7), 6);
        // Legacy coverage row without gap tracking fails closed through `saved`.
        assert_eq!(gap_after(7, None, 1), 7);
    }
}
