//! The watcher that keeps `doc.coordinator.place.<seat>` true for each standing role, beside
//! the decisions. It needs no account of any role, so it moves the controller too. The
//! document is written first. Then the event and the note go out, both made from it, and
//! `untold` says until then that they may be missing.
use super::{CONTROLLER, Now, PREFIX, Record, Roles, Row, Spot, asks, spots};
use crate::{
    Kept, Live, Login, Pool, Rules, Snapshot, UsageRecord, accounts, allowance, dispatch,
    watcher::{Look, Watcher},
};
use anyhow::{Context, Error, Result, bail, ensure};
use hgl_ai_kit::{Draft, Hub, HubError, Revision, Seat, Time};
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
    let look = || -> Look<'_> { Box::pin(look(hub, kept, tuning)) };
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
        let rules = serde_json::from_value(doc.value.clone())?;
        Ok(Self {
            roles: Roles::read(&doc.value, &rules, doc.revision.0),
            rules,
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

    /// The places of the role, each with its account: `Roles` has checked the list.
    pub fn spots(&self, row: &Row) -> Vec<Spot> {
        spots(&self.pool(), row)
    }

    pub fn now<'a>(&self, row: &'a Row, spots: &'a [Spot]) -> Now<'a> {
        Now {
            spots,
            margins: self.roles.margins,
            at: self.now,
            rules: self.roles.revision,
            role: &row.role,
        }
    }

    /// A document that newer rules decided is not judged by these: they may lack the place
    /// that it was pinned to. Then the rules are read again, as after any other conflict.
    pub fn judge(&self, record: &Record) -> Result<()> {
        let expected = self.roles.revision;
        if record.rules > expected {
            let key = dispatch::RULES.into();
            return Err(HubError::Conflict { key, expected }.into());
        }
        Ok(())
    }

    /// Whether the document of this key is of a role that has a row to serve by.
    fn has(&self, name: &str) -> bool {
        let mut rows = self.roles.rows.iter();
        rows.any(|r| key(&r.name).is_ok_and(|key| key == name))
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
    load_key(hub, &key(seat)?).await
}

async fn load_key(hub: &dyn Hub, key: &str) -> Result<Option<At>> {
    let Some(doc) = hub.doc_get(key).await? else {
        return Ok(None);
    };
    let record = serde_json::from_value(doc.value);
    let record = record.with_context(|| format!("{key} cannot be read"))?;
    Ok(Some((record, doc.revision)))
}

/// The document of the role as it was `found`, made if there was none. It is not read
/// again: one that came since is a conflict, and may have what the caller looked for.
pub(super) async fn current(
    hub: &dyn Hub,
    facts: &Facts,
    row: &Row,
    found: Option<At>,
) -> Result<At> {
    match found {
        Some(at) => Ok(at),
        None => {
            let spots = facts.spots(row);
            store(hub, None, Record::start(row, &facts.now(row, &spots))).await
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
            // An ask that comes again is answered as before. This document says how only
            // while it has the ask and the number that the ask got.
            if let Some(asked) = &old.asked
                && (new.asked.as_ref() != Some(asked) || new.number != old.number)
            {
                asks::keep(hub, &asked.request, json!({"number":old.number})).await?;
            }
            hub.doc_update(&key, value, *revision).await?
        }
        None => hub.doc_create(&key, value).await?,
    };
    Ok((new, revision))
}

/// Publish what may not be out yet, each once by its id, and then say that it is. Where the
/// rules name no one controller, the note stays owed and this fails.
pub(super) async fn tell(hub: &dyn Hub, rules: &Rules, at: At) -> Result<At> {
    if at.0.untold.is_empty() {
        return Ok(at);
    }
    let controller = dispatch::control(rules, CONTROLLER);
    // A note to the controller of its own place would only start a turn there.
    let own = matches!(&controller, Some(Seat::Control { name }) if *name == at.0.seat);
    let own = own || at.0.role == CONTROLLER;
    for tell in &at.0.untold {
        let (id, event, text) = at.0.event(*tell);
        if hub.fetch(&id).await?.is_none() {
            hub.publish(event).await?;
        }
        if let Some(controller) = controller.as_ref().filter(|_| !own) {
            note(hub, controller, &at.0.seat, &id, text).await?;
        }
    }
    if controller.is_none() && !own {
        bail!("the rules name no one controller, who is still to be told of its place");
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
    let found = load(hub, &row.name).await?;
    let mut at = current(hub, facts, row, found).await?;
    for _ in 0..WRITES {
        // At once, also where what follows fails: the next role counts it there.
        facts.serves(&at.0);
        facts.judge(&at.0)?;
        at = tell(hub, &facts.rules, at).await?;
        let spots = facts.spots(row);
        let Some(next) = at.0.next(&facts.now(row, &spots)) else {
            return Ok(());
        };
        at = store(hub, Some(&at), next).await?;
    }
    facts.serves(&at.0);
    tell(hub, &facts.rules, at).await.map(drop)
}

/// Tell what is still owed of a role that has no row to serve by any more.
async fn left_over(hub: &dyn Hub, facts: &Facts, key: &str) -> Result<()> {
    let Some(at) = load_key(hub, key).await? else {
        return Ok(());
    };
    // By newer rules it can have a row, and another controller to tell.
    facts.judge(&at.0)?;
    tell(hub, &facts.rules, at).await.map(drop)
}

/// Whether another writer was first, so that the same can go well with what is there now.
fn overtaken(e: &Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Conflict { .. }))
}

/// One thing of a look, which holds up no other.
enum Part {
    /// By its key, a document that may have no row to serve by.
    Left(String),
    Seat(String),
}

impl Part {
    async fn run(&self, hub: &dyn Hub, facts: &mut Facts) -> Result<()> {
        match self {
            Self::Left(key) if facts.has(key) => Ok(()),
            Self::Left(key) => left_over(hub, facts, key).await,
            Self::Seat(seat) => match facts.roles.of(seat).cloned() {
                Some(row) => settle(hub, facts, &row).await,
                None => Ok(()),
            },
        }
    }

    /// Do it, again where another writer was first. Gives its fault. After a failure the
    /// facts are read again: a write that failed can be there all the same, and the next
    /// part counts it.
    async fn done(
        &self,
        hub: &dyn Hub,
        (kept, tuning): (&Kept, &Live),
        facts: &mut Facts,
    ) -> Result<Option<String>> {
        let mut tries = WRITES;
        loop {
            let Err(e) = self.run(hub, facts).await else {
                return Ok(None);
            };
            *facts = Facts::read(hub, dispatch::Reading::new(kept, tuning.get())).await?;
            tries -= 1;
            if tries == 0 || !overtaken(&e) {
                let (Self::Left(name) | Self::Seat(name)) = self;
                return Ok(Some(format!("{name}: {e:#}")));
            }
        }
    }
}

/// Look at each role once. Gives the time at which one can change with no event.
async fn look(hub: &dyn Hub, kept: &Kept, tuning: &Live) -> Result<Option<Time>> {
    let mut facts = Facts::read(hub, dispatch::Reading::new(kept, tuning.get())).await?;
    let mut faults = Vec::new();
    for key in hub.doc_keys(PREFIX).await? {
        let part = Part::Left(key);
        faults.extend(part.done(hub, (kept, tuning), &mut facts).await?);
    }
    let wrong = facts.roles.wrong.iter();
    faults.extend(wrong.map(|why| format!("standing: {why}")));
    let rows = facts.roles.faults.iter();
    faults.extend(rows.map(|(seat, why)| format!("the row {seat}: {why}")));
    let seats: Vec<_> = facts.roles.rows.iter().map(|r| r.name.clone()).collect();
    for seat in seats {
        let part = Part::Seat(seat);
        faults.extend(part.done(hub, (kept, tuning), &mut facts).await?);
    }
    ensure!(faults.is_empty(), "{}", faults.join("; "));
    Ok(facts.pool().next_turn())
}
