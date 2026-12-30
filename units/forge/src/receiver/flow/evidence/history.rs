//! Index only immutable EVT positions in the receiver's private state.
//! The index never grants a proof. Re-read every matching position from
//! the leader, including earlier deliveries needed to identify originals.
use super::*;
use crate::receiver::facts::Database;
use futures::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use std::fmt::Write;
use std::time::Duration;

#[derive(Deserialize)]
struct Position {
    seq: u64,
}

const TABLES: &str = "CREATE TABLE IF NOT EXISTS coverage(stream TEXT, subject TEXT, seq INTEGER, PRIMARY KEY(stream,subject));
CREATE TABLE IF NOT EXISTS events(stream TEXT, subject TEXT, repo TEXT, pr INTEGER, seq INTEGER, PRIMARY KEY(stream,subject,repo,pr,seq))";

async fn range(source: &Reader, b: &Bound, mut start: u64, end: u64) -> Result<String> {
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
            .context("invalid Forge envelope")?;
        ensure!(
            msg.env.kind == subject && msg.env.sender == "forge",
            "invalid Forge event at {seq}"
        );
        let about = msg.env.about.context("missing Forge address")?;
        let repo = hex::encode(about.repo.context("missing Forge repository")?);
        let pr = about.pr.context("missing Forge PR")?;
        writeln!(
            sql,
            "INSERT OR IGNORE INTO events VALUES('{}','{}','{repo}',{pr},{seq});",
            b.created.to_rfc3339(),
            subject
        )?;
        start = seq.checked_add(1).context("invalid EVT place")?;
    }
    Ok(sql)
}

// The subject is one of the two fixed Forge subjects. Publish each complete
// prefix and its positions in one transaction. Concurrent hooks can extend
// the same prefix without regressing it. A timeout leaves completed chunks.
async fn extend(source: &Reader, b: &Bound, db: &mut Database) -> Result<()> {
    let stream = b.created.to_rfc3339();
    let subject = b.subject.as_str();
    ensure!(matches!(subject, PR | REVIEW), "unexpected indexed subject");
    let rows: Vec<Position> = db.rows(&format!(
        "SELECT seq FROM coverage WHERE stream='{stream}' AND subject='{subject}';"
    ))?;
    let mut after = rows.first().map_or(0, |p| p.seq);
    source.coverage(b, after).await?;
    while after < b.after {
        let end = b.after.min(after.saturating_add(2048));
        // Disjoint searches avoid a round trip per historical event in series.
        let width = (end - after).div_ceil(64);
        let batches: Vec<String> = stream::iter((after + 1..=end).step_by(width as usize))
            .map(|start| range(source, b, start, end.min(start.saturating_add(width - 1))))
            .buffer_unordered(64)
            .try_collect()
            .await?;
        source.coverage(b, after).await?;
        db.text(&format!(
            "BEGIN IMMEDIATE;
             {}INSERT INTO coverage VALUES('{stream}','{subject}',{end})
             ON CONFLICT(stream,subject) DO UPDATE SET seq=max(seq,excluded.seq);
             COMMIT;",
            batches.concat()
        ))?;
        after = end;
    }
    Ok(())
}

pub(super) async fn snapshots(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    repo: &str,
    members: &[Value],
    file: &Path,
) -> Result<BTreeMap<u64, Message>> {
    let mut db = Database::at(file, TABLES, Duration::from_millis(250))?;
    let mut events = BTreeMap::new();
    for b in bounds
        .iter()
        .filter(|b| matches!(b.subject.as_str(), PR | REVIEW))
    {
        extend(source, b, &mut db).await?;
        for m in members.iter().filter(|m| needs(m, "no-finding")) {
            let pr = m["pr"].as_u64().context("invalid member PR")?;
            let positions: Vec<Position> = db.rows(&format!(
                "SELECT seq FROM events WHERE stream='{}' AND subject='{}'
                 AND repo='{}' AND pr={pr} AND seq<={} ORDER BY seq;",
                b.created.to_rfc3339(),
                b.subject,
                hex::encode(repo),
                b.after
            ))?;
            let mut reads = stream::iter(positions)
                .map(|p| async move { (p.seq, source.event_at(p.seq).await) })
                .buffered(16);
            while let Some((seq, result)) = reads.next().await {
                let (subject, data) = result?;
                let msg = decode(&data, seq, &subject, schemas)?;
                ensure!(
                    subject == b.subject && addressed(&msg, repo, m),
                    "wrong indexed event at {seq}"
                );
                ensure!(
                    subject != REVIEW || msg.env.about.as_ref().is_some_and(|a| a.head.is_some()),
                    "review at {seq} has no head"
                );
                events.insert(seq, msg);
            }
        }
    }
    let mut ids = BTreeMap::new();
    let mut originals = BTreeMap::new();
    for (seq, msg) in events {
        let value = (msg.env.fixed(), msg.body.clone());
        if let Some(old) = ids.insert(msg.env.id.clone(), value) {
            ensure!(
                old == (msg.env.fixed(), msg.body),
                "conflicting Forge event at {seq}"
            );
        } else {
            originals.insert(seq, msg);
        }
    }
    Ok(originals)
}

// Match Told::visit in lander. A comparison supplement preserves the
// snapshot. A new push, even to the same SHA, starts a fresh visit.
pub(super) fn current(
    events: &BTreeMap<u64, Message>,
    repo: &str,
    m: &Value,
    places: &[u64],
) -> Result<()> {
    let mut latest = None;
    let mut head: Option<&str> = None;
    let mut last = 0;
    let mut left = BTreeSet::<&str>::new();
    let mut shut = false;
    for (&seq, msg) in events.iter().filter(|(_, msg)| addressed(msg, repo, m)) {
        let to = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
        if msg.env.kind == REVIEW {
            if !shut && to == m["head"].as_str() && head.is_none_or(|h| Some(h) == to) {
                latest = Some((seq, &msg.body));
            }
            continue;
        }
        let kind = msg.body["kind"].as_str().context("missing PR kind")?;
        match kind {
            "pull-request-merged" => bail!("PR already merged"),
            "pull-request-closed" => {
                shut = true;
                latest = None;
                continue;
            }
            "pull-request-opened" if shut => {
                let to = to.context("missing reopened head")?;
                shut = false;
                left.extend(head);
                left.remove(to);
                head = Some(to);
                continue;
            }
            _ if shut => continue,
            _ => {}
        }
        let Some(to) = to else { continue };
        let moves = head != Some(to);
        let push = if kind == "pull-request-synchronized" {
            Some(msg.body["push"].as_u64().context("missing push number")?)
        } else {
            None
        };
        if push.is_some_and(|n| n < last || (moves && n == last))
            || (push.is_none() && moves && left.contains(to))
        {
            continue;
        }
        if moves {
            left.extend(head);
            left.remove(to);
            head = Some(to);
        }
        if moves || push.is_some_and(|n| n > last) {
            latest = None
        }
        last = push.unwrap_or(last);
    }
    let (seq, body) = latest.context("missing review snapshot for this visit")?;
    ensure!(
        places.contains(&seq) && body["blocking"] == 0,
        "expected latest snapshot {seq} with blocking 0, received {} and {places:?}",
        body["blocking"]
    );
    Ok(())
}
