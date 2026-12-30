//! Keep immutable EVT positions and delivery identities in private state.
//! Only retained originals can supply evidence and are read from the leader.
mod visit;
use super::*;
use crate::receiver::facts::Database;
use futures::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::time::Duration;

#[derive(Deserialize)]
struct Position {
    seq: u64,
}

const TABLES: &str = "CREATE TABLE IF NOT EXISTS coverage(stream TEXT, subject TEXT, seq INTEGER, PRIMARY KEY(stream,subject));
CREATE TABLE IF NOT EXISTS events(stream TEXT, subject TEXT, repo TEXT, pr INTEGER, seq INTEGER, id TEXT, digest TEXT, PRIMARY KEY(stream,subject,repo,pr,seq))";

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
        let id = hex::encode(&msg.env.id);
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&(
            msg.env.fixed(),
            msg.body,
        ))?));
        let about = msg.env.about.context("missing Forge address")?;
        let repo = hex::encode(about.repo.context("missing Forge repository")?);
        let pr = about.pr.context("missing Forge PR")?;
        writeln!(
            sql,
            "INSERT OR IGNORE INTO events VALUES('{}','{}','{repo}',{pr},{seq},'{id}','{digest}');",
            b.created.to_rfc3339(),
            subject
        )?;
        start = seq.checked_add(1).context("invalid EVT place")?;
    }
    Ok(sql)
}

// The subject is one of the two fixed Forge subjects. Publish each complete
// retained interval in one transaction. Expiry only advances the lower edge.
// Concurrent hooks can extend the same interval without regressing its end.
// A timeout leaves completed chunks.
async fn extend(source: &Reader, b: &Bound, db: &mut Database) -> Result<()> {
    let stream = b.created.to_rfc3339();
    let subject = b.subject.as_str();
    ensure!(matches!(subject, PR | REVIEW), "unexpected indexed subject");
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
            .map(|start| range(source, b, start, end.min(start.saturating_add(width - 1))))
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

#[derive(Deserialize)]
struct Original {
    seq: u64,
    variants: u64,
}

pub(super) async fn snapshots(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    repo: &str,
    members: &[Value],
    file: &Path,
) -> Result<(bool, BTreeMap<u64, Message>)> {
    let mut db = Database::at(file, TABLES, Duration::from_millis(250))?;
    let pr_bound = bounds
        .iter()
        .find(|b| b.subject == PR)
        .context("missing PR bound")?;
    let subjects = bounds
        .iter()
        .filter(|b| matches!(b.subject.as_str(), PR | REVIEW));
    for b in subjects.clone() {
        extend(source, b, &mut db).await?;
    }
    let first = source.coverage(pr_bound, 0).await?;
    let mut events = BTreeMap::new();
    for b in subjects {
        for m in members.iter().filter(|m| needs(m, "no-finding")) {
            let pr = m["pr"].as_u64().context("invalid member PR")?;
            // Group before filtering by retention. A redelivery of an
            // expired original cannot become a fresh snapshot or push.
            let positions: Vec<Original> = db.rows(&format!(
                "SELECT min(seq) AS seq, count(DISTINCT digest) AS variants
                 FROM events WHERE stream='{}' AND subject='{}'
                 AND repo='{}' AND pr={pr} AND seq<={}
                 GROUP BY id HAVING max(seq)>={first} ORDER BY min(seq);",
                b.created.to_rfc3339(),
                b.subject,
                hex::encode(repo),
                b.after
            ))?;
            ensure!(
                positions.iter().all(|p| p.variants == 1),
                "conflicting Forge deliveries for PR {pr}"
            );
            let mut reads = stream::iter(positions.into_iter().filter(|p| p.seq >= first))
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
    let retained = source.coverage(pr_bound, 0).await?;
    ensure!(
        events.keys().next().is_none_or(|seq| *seq >= retained),
        "Forge evidence expired during scan"
    );
    let mut ids = BTreeSet::new();
    ensure!(
        events.values().all(|m| ids.insert(&m.env.id)),
        "conflicting Forge event identities"
    );
    Ok((retained > 1, events))
}

// A truncated history needs a retained boundary matching the independently
// bound risk read. A head alone cannot distinguish two stays at the same SHA.
pub(super) fn current(
    events: &BTreeMap<u64, Message>,
    repo: &str,
    m: &Value,
    places: &[u64],
    required: Option<&Value>,
) -> Result<()> {
    use visit::{Change, Transition, Visit};
    let mut latest = None;
    let mut order = Visit::default();
    let mut anchored = required.is_none();
    for (&seq, msg) in events.iter().filter(|(_, msg)| addressed(msg, repo, m)) {
        let to = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
        if msg.env.kind == REVIEW {
            if anchored
                && !order.closed()
                && to == m["head"].as_str()
                && order.head().is_none_or(|h| Some(h) == to)
            {
                latest = Some((seq, &msg.body));
            }
            continue;
        }
        let kind = msg.body["kind"].as_str().context("missing PR kind")?;
        let head = to.filter(|h| hgl_ai_kit::hub::is_head(h) && h.bytes().any(|b| b != b'0'));
        let change = match kind {
            "pull-request-merged" => Change::Merged,
            "pull-request-closed" => Change::Closed,
            "pull-request-opened" => Change::Opened(head.context("missing opening head")?),
            "pull-request-synchronized" => Change::Pushed(
                head.context("missing synchronized head")?,
                msg.body["push"].as_u64().context("missing push number")?,
            ),
            _ => match head {
                Some(h) => Change::Shown(h),
                None => continue,
            },
        };
        match order.observe(change) {
            Transition::Merged => bail!("PR already merged"),
            Transition::Closed | Transition::Start => {
                latest = None;
                anchored = required.is_none();
            }
            Transition::Ignore => continue,
            Transition::Supplement => {}
        }
        if let Some(visit) = required
            && order.head() == m["head"].as_str()
            && !order.closed()
        {
            anchored |= match kind {
                "pull-request-opened" => visit["by"] == "opened" && order.push() == 0,
                "pull-request-synchronized" => {
                    visit["by"] == "push" && visit["push"] == order.push()
                }
                _ => false,
            };
        }
    }
    ensure!(anchored, "missing retained opening or push for this visit");
    let (seq, body) = latest.context("missing review snapshot for this visit")?;
    ensure!(
        places.contains(&seq) && body["blocking"] == 0,
        "expected latest snapshot {seq} with blocking 0, received {} and {places:?}",
        body["blocking"]
    );
    Ok(())
}
