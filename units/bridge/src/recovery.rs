//! Replay metadata stays outside the seat's JetStream value limit.
use super::*;
use kit::hub::nats::MAX_DOC_BYTES;
use serde::Serialize;

pub(super) fn seat_write_fits(value: &Value, expected: Revision) -> Result<bool> {
    // JetStream counts the header, including the decimal CAS revision.
    let header = b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: \r\n\r\n".len()
        + expected.0.checked_ilog10().unwrap_or(0) as usize
        + 1;
    Ok(serde_json::to_vec(value)?.len() <= MAX_DOC_BYTES - header)
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Journal {
    #[serde(default)]
    retirement: Option<Claim>,
    #[serde(default)]
    proposal: Option<Proposal>,
    #[serde(default)]
    pub attempts: BTreeMap<String, Claim>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Claim {
    pub host: String,
    pub revision: Revision,
}

#[derive(Deserialize, Serialize)]
struct Proposal {
    event: String,
    claim: Claim,
}

fn key(seat: &str) -> String {
    format!(
        "doc.bridge.recovery.{}",
        seat.strip_prefix(dispatch::CONTROL).unwrap()
    )
}

fn decode(doc: &Option<Doc>) -> Result<Journal> {
    doc.as_ref().map_or_else(
        || Ok(Journal::default()),
        |doc| Ok(serde_json::from_value(doc.value.clone())?),
    )
}

pub(super) async fn read(bus: &Bus, seat: &str) -> Result<Journal> {
    decode(&bus.hub.doc_get(&key(seat)).await?)
}

impl Journal {
    pub fn owner<'a>(&'a self, value: &'a Value, at: Option<Revision>) -> Option<&'a str> {
        if let Some(serving) = value.get("serving") {
            return serving.as_str();
        }
        self.retirement
            .as_ref()
            .filter(|claim| at.is_some_and(|at| at > claim.revision))
            .map(|claim| claim.host.as_str())
    }
}

pub(super) async fn owner(
    bus: &Bus,
    seat: &str,
    value: &Value,
    at: Option<Revision>,
) -> Result<Option<String>> {
    if let Some(serving) = value.get("serving") {
        return Ok(serving.as_str().map(str::to_owned));
    }
    if value["events"].as_array().is_none_or(Vec::is_empty) {
        return Ok(None);
    }
    Ok(read(bus, seat).await?.owner(value, at).map(str::to_owned))
}

#[derive(Clone, Copy)]
enum Change<'a> {
    Retire,
    Propose(&'a str),
    Confirm(&'a str, Revision),
}

// Keep one journal per seat, retaining entries only for drafts still pending.
async fn update(bus: &Bus, seat: &Record, change: Change<'_>) -> Result<Revision> {
    let key = key(&seat.name);
    let host = bus
        .hub
        .identity()
        .strip_prefix("bridge.")
        .context("wrong bridge")?;
    loop {
        let old = bus.hub.doc_get(&key).await?;
        let mut journal = decode(&old)?;
        let live = bus.hub.doc_get(&seat.name).await?.context("missing seat")?;
        ensure!(
            Some(live.revision) == seat.revision
                && journal.owner(&live.value, Some(live.revision)) == Some(host),
            "seat changed"
        );
        journal
            .attempts
            .retain(|id, _| events::pending_row(&live.value, id).is_some());
        if journal
            .proposal
            .as_ref()
            .is_some_and(|proposal| events::pending_row(&live.value, &proposal.event).is_none())
        {
            journal.proposal = None;
        }
        let previous = old.as_ref().map(|doc| doc.revision);
        let revision = match change {
            Change::Retire => {
                journal.retirement = Some(Claim {
                    host: host.into(),
                    revision: live.revision,
                });
                live.revision
            }
            Change::Propose(id) => {
                ensure!(
                    events::pending_row(&live.value, id).is_some(),
                    "event no longer pending"
                );
                let revision = previous.unwrap_or(Revision(0));
                // The holder serializes proposals under the seat record lock.
                journal.proposal = Some(Proposal {
                    event: id.into(),
                    claim: Claim {
                        host: host.into(),
                        revision,
                    },
                });
                revision
            }
            Change::Confirm(id, revision) => {
                let proposal = journal
                    .proposal
                    .take()
                    .filter(|proposal| {
                        proposal.event == id
                            && proposal.claim.host == host
                            && proposal.claim.revision == revision
                    })
                    .context("replay proposal changed")?;
                journal.attempts.insert(id.into(), proposal.claim);
                revision
            }
        };
        match bus
            .put(&key, serde_json::to_value(journal)?, previous)
            .await
        {
            Ok(_) => return Ok(revision),
            Err(kit::HubError::Conflict { .. }) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) async fn retire(bus: &Bus, seat: &Record) -> Result<()> {
    update(bus, seat, Change::Retire).await?;
    Ok(())
}

pub(super) async fn authorize(bus: &Bus, seat: &Record, id: &str) -> Result<Revision> {
    // A proposal can commit after the seat moves. Admission sees only
    // confirmed attempts, and confirmation reads the seat after the proposal
    // commits. An earlier confirmed attempt stays visible during a retry.
    let revision = update(bus, seat, Change::Propose(id)).await?;
    update(bus, seat, Change::Confirm(id, revision)).await
}
