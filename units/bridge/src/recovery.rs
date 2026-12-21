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
    pub attempts: BTreeMap<String, Claim>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Claim {
    pub host: String,
    pub revision: Revision,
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

// Check the seat after reading the journal. A new owner either replaces a
// competing journal CAS, or the sender sees the new claim before publishing.
// Keep one journal per seat, retaining entries only for drafts still pending.
async fn update(bus: &Bus, seat: &Record, event: Option<&str>) -> Result<Revision> {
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
        let previous = old.as_ref().map(|doc| doc.revision);
        let revision = previous.unwrap_or(Revision(0));
        if let Some(id) = event {
            ensure!(
                events::pending_row(&live.value, id).is_some(),
                "event no longer pending"
            );
            journal.attempts.insert(
                id.into(),
                Claim {
                    host: host.into(),
                    revision,
                },
            );
        } else {
            journal.retirement = Some(Claim {
                host: host.into(),
                revision: live.revision,
            });
        }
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
    update(bus, seat, None).await?;
    Ok(())
}

pub(super) async fn authorize(bus: &Bus, seat: &Record, id: &str) -> Result<Revision> {
    update(bus, seat, Some(id)).await
}
