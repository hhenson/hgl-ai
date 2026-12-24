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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    takeover: Option<Claim>,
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
    format!("doc.bridge.recovery.{}", seat::name_of(seat))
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
    pub fn claimant(&self, at: Revision) -> Option<&str> {
        self.takeover
            .as_ref()
            .filter(|claim| claim.revision == at)
            .map(|claim| claim.host.as_str())
    }

    pub fn owner<'a>(&'a self, value: &'a Value, at: Option<Revision>) -> Option<&'a str> {
        if value.get("serving").is_some() || value["bindings"].is_array() {
            return bindings::holder(value);
        }
        self.retirement
            .as_ref()
            .filter(|claim| at.is_some_and(|at| at > claim.revision))
            .map(|claim| claim.host.as_str())
    }
}

pub(super) fn claimed_value(seat: &Value, host: &str) -> Value {
    let mut value = seat.clone();
    let fields = value.as_object_mut().unwrap();
    fields.remove("retired");
    fields.remove("retiring");
    fields.insert("serving".into(), json!(host));
    value
}

// Seal the source revision in the same journal that confirms replay. The
// claimant must then use that exact revision for its seat CAS.
pub(super) async fn fence_claim(bus: &Bus, seat: &Doc, host: &str) -> Result<Option<String>> {
    let key = key(&seat.name);
    loop {
        let old = bus.hub.doc_get(&key).await?;
        let mut journal = decode(&old)?;
        if bus
            .hub
            .doc_get(&seat.name)
            .await?
            .is_none_or(|live| live.revision != seat.revision)
        {
            return Ok(None);
        }
        if let Some(claimant) = journal.claimant(seat.revision) {
            return Ok(Some(claimant.into()));
        }
        journal.takeover = Some(Claim {
            host: host.into(),
            revision: seat.revision,
        });
        let previous = old.map(|doc| doc.revision);
        match bus
            .put(&key, serde_json::to_value(journal)?, previous)
            .await
        {
            Ok(_) => return Ok(Some(host.into())),
            Err(kit::HubError::Conflict { .. }) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) async fn owner(
    bus: &Bus,
    seat: &str,
    value: &Value,
    at: Option<Revision>,
) -> Result<Option<String>> {
    if value.get("serving").is_some() || value["bindings"].is_array() {
        return Ok(bindings::holder(value).map(str::to_owned));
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
        if let Some(claimant) = journal.claimant(live.revision) {
            // Complete an interrupted claim using the reserved seat revision.
            // The contender already checked that this value fits.
            match bus
                .put(
                    &seat.name,
                    claimed_value(&live.value, claimant),
                    Some(live.revision),
                )
                .await
            {
                Ok(_) | Err(kit::HubError::Conflict { .. }) => anyhow::bail!("seat changed"),
                Err(error) => return Err(error.into()),
            }
        }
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
    // Keep an earlier confirmed attempt visible during a retry. A claim
    // seals the journal before changing the seat, fencing either CAS.
    let revision = update(bus, seat, Change::Propose(id)).await?;
    update(bus, seat, Change::Confirm(id, revision)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::{PLAYED_HOST, Player};

    #[tokio::test(start_paused = true)]
    async fn replay_completes_an_interrupted_claim() {
        let contracts = ["../../contracts".into()];
        let p = Player::new(&contracts).unwrap();
        let holder = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&contracts).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            kin: Default::default(),
            link: None,
        };
        let key = "doc.bridge.seat.control.desk";
        let value = json!({"seat":{"kind":"control","name":"desk"},
            "serving":PLAYED_HOST,"asks":[],"events":[{"id":"pending"}]});
        let revision = holder.hub.doc_create(key, value.clone()).await.unwrap();
        let record = Record {
            name: key.into(),
            revision: Some(revision),
            value,
            writing: None,
        };
        let successor = Bus {
            hub: p.connect("bridge.second"),
            ..holder.clone()
        };
        let seat = successor.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(
            fence_claim(&successor, &seat, "second").await.unwrap(),
            Some("second".into())
        );
        // The successor stops before writing the seat. Replay finishes the
        // claim and loses authority over the draft.
        assert!(authorize(&holder, &record, "pending").await.is_err());
        let live = holder.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(live.value, claimed_value(&record.value, "second"));
        assert!(read(&holder, key).await.unwrap().attempts.is_empty());
    }
}
