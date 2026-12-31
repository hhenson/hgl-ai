//! The watcher that keeps `doc.coordinator.place.<seat>` true for each standing role, beside
//! the decisions. It needs no account of any role, so it moves the controller too. The
//! document is written first. Then the event and the note go out, both made from it, and
//! `untold` says until then that they may be missing.
use super::{CONTROLLER, Now, PREFIX, Record, Roles, Row, Spot, asks, spots};
use crate::{
    Kept, Live, Login, Pool, Rules, Snapshot, UsageRecord, accounts, allowance, dispatch,
    watcher::{Look, Watcher},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, Hub, Revision, Seat, Time};
use serde_json::json;
use std::{collections::BTreeSet, convert::Infallible, sync::Arc};

/// Writes of one look at a role, at most. Few are needed, and each calls the next look.
const WRITES: usize = 4;

/// Keep the documents true. No fault of the hub or of a record ends this.
pub async fn watch_places(hub: Arc<dyn Hub>, tuning: Live, kept: Kept) -> Infallible {
    let (hub, tuning, kept) = (hub.as_ref(), &tuning, &kept);
    let watcher = Watcher {
        hub,
        tuning,
        // As for the state of the accounts, which goes by the same facts.
        names: &[dispatch::RULES, dispatch::KEY, allowance::WAITS],
        // A release leaves the choice to the next look.
        prefixes: &[allowance::ACCOUNTS, accounts::SEATS, PREFIX],
        failed: "the place of a standing role is not up to date",
    };
    let look = || -> Look<'_> { Box::pin(look(hub, dispatch::Reading::new(kept, tuning.get()))) };
    watcher.run(look).await
}

/// All that a place is chosen by.
pub(super) struct Facts {
    pub rules: Rules,
    pub roles: Roles,
    snapshot: Snapshot,
    usage: Vec<UsageRecord>,
    signed_out: BTreeSet<Login>,
    now: Time,
}

impl Facts {
    pub async fn read(hub: &dyn Hub, reading: dispatch::Reading) -> Result<Self> {
        let doc = hub.doc_get(dispatch::RULES).await?;
        let doc = doc.context("no rules document")?;
        Ok(Self {
            roles: Roles::read(&doc.value, doc.revision.0),
            rules: serde_json::from_value(doc.value)?,
            snapshot: dispatch::places(hub, reading.clone()).await?,
            usage: reading.usage(hub).await?,
            signed_out: allowance::signed_out(hub).await?,
            now: hub.clock().now(),
        })
    }

    fn pool(&self) -> Pool<'_> {
        Pool {
            rules: &self.rules,
            snapshot: &self.snapshot,
            usage: &self.usage,
            signed_out: &self.signed_out,
            now: self.now,
        }
    }

    /// The places of the role. There is at least one.
    pub fn spots(&self, row: &Row) -> Result<Vec<Spot>> {
        let spots = spots(&self.pool(), row);
        ensure!(
            !spots.is_empty(),
            "no place of its list has an account in the rules"
        );
        Ok(spots)
    }

    pub fn now<'a>(&self, spots: &'a [Spot]) -> Now<'a> {
        Now {
            spots,
            margins: self.roles.margins,
            at: self.now,
            rules: self.roles.revision,
        }
    }

    /// The role takes its place there from now on, also for the limits of the others.
    fn serves(&mut self, record: &Record) {
        let serves = &mut self.snapshot.serves;
        serves.insert(record.seat.clone(), record.offered());
    }
}

/// A document as it was read or written last.
pub(super) type At = (Record, Revision);

fn key(seat: &str) -> Result<String> {
    let token = hgl_ai_kit::key_token(seat).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{token}"))
}

pub(super) async fn load(hub: &dyn Hub, seat: &str) -> Result<Option<At>> {
    let key = key(seat)?;
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    let record = serde_json::from_value(doc.value);
    let record = record.with_context(|| format!("{key} cannot be read"))?;
    Ok(Some((record, doc.revision)))
}

/// The document of the role, made if there is none.
pub(super) async fn current(hub: &dyn Hub, facts: &Facts, row: &Row) -> Result<At> {
    match load(hub, &row.name).await? {
        Some(at) => Ok(at),
        None => {
            let spots = facts.spots(row)?;
            store(hub, None, Record::start(row, &facts.now(&spots))).await
        }
    }
}

/// Write the next document, by the revision of the one before.
pub(super) async fn store(hub: &dyn Hub, old: Option<&At>, mut new: Record) -> Result<At> {
    // The record of an override is the kit's, which writes it once this unit is done.
    let mut open = Vec::new();
    for taken in std::mem::take(&mut new.taken) {
        let record = format!("doc.coordinator.override.{}", taken.request);
        if hub.doc_get(&record).await?.is_none() {
            open.push(taken);
        }
    }
    new.taken = open;
    let key = key(&new.seat)?;
    let value = serde_json::to_value(&new)?;
    let revision = match old {
        Some((old, revision)) => {
            // An ask that ends is answered as before when it comes again.
            if let Some(asked) = &old.asked
                && new.asked.as_ref() != Some(asked)
            {
                asks::keep(hub, &asked.request, json!({"number":old.number})).await?;
            }
            hub.doc_update(&key, value, *revision).await?
        }
        None => hub.doc_create(&key, value).await?,
    };
    Ok((new, revision))
}

/// Publish what may not be out yet, each once by its id, and then say that it is.
pub(super) async fn tell(hub: &dyn Hub, rules: &Rules, at: At) -> Result<At> {
    if at.0.untold.is_empty() {
        return Ok(at);
    }
    // A note to the controller of its own place would only start a turn there.
    let controller = match at.0.role.as_str() {
        CONTROLLER => None,
        _ => dispatch::control(rules, CONTROLLER),
    };
    for tell in &at.0.untold {
        let (id, event, text) = at.0.event(*tell);
        if hub.fetch(&id).await?.is_none() {
            hub.publish(event).await?;
        }
        if let Some(controller) = &controller {
            note(hub, controller, &at.0.seat, &id, text).await?;
        }
    }
    let told = Record {
        untold: Vec::new(),
        ..at.0.clone()
    };
    store(hub, Some(&at), told).await
}

async fn note(hub: &dyn Hub, to: &Seat, seat: &str, event: &str, text: String) -> Result<()> {
    let id = format!("note-{event}");
    if hub.fetch(&id).await?.is_none() {
        let body = json!({"text":text,"event":event,"seat":seat});
        hub.send_note_to(to, Draft::new("note.place", body).id(id))
            .await?;
    }
    Ok(())
}

/// Bring one role to where the rule has it.
async fn settle(hub: &dyn Hub, facts: &mut Facts, row: &Row) -> Result<()> {
    let mut at = current(hub, facts, row).await?;
    for _ in 0..WRITES {
        at = tell(hub, &facts.rules, at).await?;
        facts.serves(&at.0);
        let spots = facts.spots(row)?;
        let Some(next) = at.0.next(&facts.now(&spots)) else {
            return Ok(());
        };
        at = store(hub, Some(&at), next).await?;
    }
    tell(hub, &facts.rules, at).await.map(drop)
}

/// Look at each role once. Gives the time at which one can change with no event.
async fn look(hub: &dyn Hub, reading: dispatch::Reading) -> Result<Option<Time>> {
    let mut facts = Facts::read(hub, reading).await?;
    let mut faults = std::mem::take(&mut facts.roles.faults);
    for row in facts.roles.rows.clone() {
        // The fault of one holds up no other.
        if let Err(e) = settle(hub, &mut facts, &row).await {
            faults.push(format!("{}: {e:#}", row.name));
        }
    }
    ensure!(faults.is_empty(), "{}", faults.join("; "));
    Ok(facts.pool().next_turn())
}
