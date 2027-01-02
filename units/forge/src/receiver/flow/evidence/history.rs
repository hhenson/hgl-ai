//! Keep immutable EVT positions and delivery identities in private state.
//! Only retained originals can supply evidence and are read from the leader.
use super::*;
use crate::receiver::{facts::Database, index};
use futures::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use std::time::Duration;

const EVENTS_TABLE: &str = "CREATE TABLE IF NOT EXISTS events(stream TEXT, subject TEXT, repo TEXT, pr INTEGER, seq INTEGER, id TEXT, digest TEXT, PRIMARY KEY(stream,subject,repo,pr,seq))";

fn row(stream: &str, msg: &Message) -> Result<String> {
    let seq = msg.place.seq;
    ensure!(msg.env.sender == "forge", "invalid Forge event at {seq}");
    let about = msg.env.about.as_ref().context("missing Forge address")?;
    let repo = about.repo.as_ref().context("missing Forge repository")?;
    let pr = about.pr.context("missing Forge PR")?;
    Ok(format!(
        "INSERT OR IGNORE INTO events VALUES('{stream}','{}','{}',{pr},{seq},'{}','{}');",
        msg.env.kind,
        hex::encode(repo),
        hex::encode(&msg.env.id),
        index::digest(msg)?
    ))
}

#[derive(Deserialize)]
struct Original {
    seq: u64,
    variants: u64,
}

// Record::finish creates doc.forge.seen.<id> once, after publishing.
// Its EVT sequence can precede both retention and the first local scan.
async fn original(source: &Reader, forge: &Bound, id: &str, seq: u64, first: u64) -> Result<bool> {
    let mut receipt = forge.clone();
    receipt.subject = format!("$KV.doc_forge.seen.{id}");
    let (revision, _, bytes) = source
        .next_value(&receipt, 1)
        .await?
        .with_context(|| format!("missing Forge delivery receipt for {id} at {seq}"))?;
    receipt.after = revision;
    source.unchanged(&[receipt]).await?;
    let value: Value = serde_json::from_slice(&bytes)?;
    let at = value
        .as_u64()
        .or_else(|| value["seq"].as_u64())
        .context("invalid Forge delivery receipt")?;
    ensure!(
        at > 0 && (at == seq || at < first),
        "Forge receipt for {id} expected original at {at}, received {seq}"
    );
    Ok(at == seq)
}

pub(super) async fn snapshots(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    repo: &str,
    members: &[Value],
    file: &Path,
) -> Result<(bool, BTreeMap<u64, Message>)> {
    let tables = format!("{}{EVENTS_TABLE}", index::COVERAGE);
    let mut db = Database::at(file, &tables, Duration::from_millis(250))?;
    let pr_bound = bounds
        .iter()
        .find(|b| b.subject == PR)
        .context("missing PR bound")?;
    let subjects = bounds
        .iter()
        .filter(|b| matches!(b.subject.as_str(), PR | REVIEW));
    for b in subjects.clone() {
        index::extend(source, b, &mut db, row).await?;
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
    if retained > 1 {
        let forge = bounds
            .iter()
            .find(|b| b.stream == "KV_doc_forge")
            .context("missing Forge stream identity")?;
        events = stream::iter(events)
            .map(|(seq, msg)| async move {
                let keep = original(source, forge, &msg.env.id, seq, retained).await?;
                Ok::<_, anyhow::Error>(keep.then_some((seq, msg)))
            })
            .buffer_unordered(16)
            .try_filter_map(|item| async move { Ok(item) })
            .try_collect()
            .await?;
    }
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
    use hgl_ai_kit::landing::{Change, Transition, Visit};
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
        // A close ends the snapshot, but the risk visit still names the
        // last push if the PR reopens at that same verified head.
        let same_reopen = order.closed() && kind == "pull-request-opened" && order.head() == head;
        match order.observe(change) {
            Transition::Merged => bail!("PR already merged"),
            Transition::Closed => latest = None,
            Transition::Start => {
                latest = None;
                anchored = required.is_none() || (same_reopen && anchored);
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
