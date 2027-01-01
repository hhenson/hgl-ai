//! An account whose allowance comes back is an event of no task (#2994). A
//! task that is refused while N and its repository have room is listed with
//! each account and model that its usage held back then. The watcher follows
//! the usage documents and the times at which a stop ends. Once one of those
//! can be used again it publishes one decision, which the coordinator
//! consumes in EVT order and offers the room by. A task that is refused again
//! is listed anew, so the same refusal is never tried twice for one reset.
//!
//! The same document keeps which logins are signed out (#3917): usage keeps
//! the last good figures of such a login, and they do not show it.
//!
//! A turn can end on a spent allowance long before the next reading shows it
//! (#4135). Until a reading from after that turn, its account counts as spent.
use crate::evt::{At, Origin};
use crate::{Binding, Rules, Task, UsageRecord};
use anyhow::Result;
use futures::{FutureExt, StreamExt};
use hgl_ai_kit::{Doc, Hub, HubError, Revision, Time, clock::parse_stamp};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) const WAITS: &str = "doc.coordinator.allowances";
pub(crate) const ACCOUNTS: &str = "doc.usage.account.";
const RULES: &str = "doc.rules.rules";
pub(crate) const RULE: &str = "allowance-reset";
/// Why a login that is signed out gets no worker. A person must sign in.
pub(crate) const SIGNED_OUT: &str = "signed-out";

/// One login of a host. Another host can have one of the same name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Login {
    pub host: String,
    pub login: String,
}

impl From<&Binding> for Login {
    fn from(binding: &Binding) -> Self {
        Self {
            host: binding.host.clone(),
            login: binding.account.clone().unwrap_or_default(),
        }
    }
}

/// What a bridge read of a login.
pub(crate) struct Reading {
    pub login: Login,
    /// The document of its figures, where it is signed in.
    pub account: Option<String>,
}

/// A model on an account, as the mix offers it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Offered {
    pub account: String,
    pub model: String,
}

/// What usage held back when a task was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Short {
    /// The event of that try. It names the one wake.
    pub at: u64,
    pub spent: BTreeSet<Offered>,
    /// The refused stage offers that held this task back for an allowance,
    /// keyed by worker role. Kept distinct from the fleet-wide `spent` wake
    /// list so only this task's own refused offers retain priority across a
    /// reset.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waiting: BTreeMap<String, BTreeSet<Offered>>,
}

pub(crate) type Listed = BTreeMap<Task, Short>;
pub(crate) type Waiting = BTreeMap<Task, BTreeMap<String, BTreeSet<Offered>>>;

/// The list, and the usage documents that the bridges' readings go to. A
/// document that is not written yet is in no listing of the hub, so its name
/// comes from the reading's event, whichever of the two is first.
#[derive(Clone, Default, PartialEq)]
struct Known {
    waits: Listed,
    accounts: BTreeSet<String>,
    logins: BTreeMap<Login, Signed>,
    /// Older documents named no host. Keep their cutoffs until later readings.
    ran_out: BTreeMap<String, String>,
    /// The last quota end by the host of the turn and its login.
    ran_out_by_host: BTreeMap<String, BTreeMap<String, String>>,
}

/// A login's account and the event that first observed or last changed it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Signed {
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_origin: Option<Origin>,
    signed_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    initial: bool,
}

impl Signed {
    fn undated(&self) -> bool {
        self.origin.is_none() || (self.observed.is_some() && self.observed_origin.is_none())
    }

    fn date(&mut self, state: &hgl_ai_kit::StreamState, saved: Time) {
        let date = |seq| Origin::legacy(state, seq, Some(saved));
        if let Some(seq) = self.observed {
            self.observed_origin.get_or_insert_with(|| date(seq));
        }
        // A change cannot be younger than its last observation.
        let origin = if self.observed_origin == Some(Origin::GONE) {
            Origin::GONE
        } else {
            date(self.at)
        };
        self.origin.get_or_insert(origin);
    }

    fn change(&self) -> At {
        At::of(self.at, self.origin)
    }

    fn last(&self) -> At {
        match self.observed {
            Some(seq) => At::of(seq, self.observed_origin),
            None => self.change(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    waits: Vec<Wait>,
    #[serde(default)]
    accounts: BTreeSet<String>,
    #[serde(default)]
    logins: Vec<Kept>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ran_out: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ran_out_by_host: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    login: Login,
    #[serde(flatten)]
    signed: Signed,
}

#[derive(Serialize, Deserialize)]
struct Wait {
    #[serde(flatten)]
    task: Task,
    #[serde(flatten)]
    short: Short,
}

impl Known {
    fn from_saved(saved: Saved) -> Self {
        let waits = saved.waits.into_iter().map(|w| (w.task, w.short));
        let logins = saved.logins.into_iter().map(|k| (k.login, k.signed));
        Self {
            waits: waits.collect(),
            accounts: saved.accounts,
            logins: logins.collect(),
            ran_out: saved.ran_out,
            ran_out_by_host: saved.ran_out_by_host,
        }
    }

    async fn read(hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        Self::from_doc(hub, hub.doc_get(WAITS).await?).await
    }

    // Persist the inference while the old places are still beyond today's
    // tail. Later readings may see a longer EVT and a newer document date.
    async fn from_doc(hub: &dyn Hub, mut doc: Option<Doc>) -> Result<(Self, Option<Revision>)> {
        while let Some(mut d) = doc {
            if d.is_deleted() {
                return Ok((Self::default(), Some(d.revision)));
            }
            let mut saved = Saved::deserialize(&d.value)?;
            let mut revision = d.revision;
            if saved.logins.iter().any(|k| k.signed.undated()) {
                // The watcher and dispatch can see the same revision at
                // different EVT tails. Serialize from the first tail read
                // through its CAS so a later inference cannot win the race.
                // Already dated documents never take this lock.
                static MIGRATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
                let _migration = MIGRATION.lock().await;
                let state = hub.stream_state("evt.forge.pr").await?;
                for (i, kept) in saved.logins.iter_mut().enumerate() {
                    if kept.signed.undated() {
                        kept.signed.date(&state, d.created);
                        // Leave all other fields, including unknown ones, intact.
                        let raw = &mut d.value["logins"][i];
                        raw["origin"] = serde_json::to_value(kept.signed.origin)?;
                        if kept.signed.observed.is_some() {
                            raw["observed_origin"] =
                                serde_json::to_value(kept.signed.observed_origin)?;
                        }
                    }
                }
                match hub.doc_update(WAITS, d.value, revision).await {
                    Ok(written) => revision = written,
                    Err(HubError::Conflict { .. }) => {
                        doc = hub.doc_get(WAITS).await?;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            return Ok((Self::from_saved(saved), Some(revision)));
        }
        Ok((Self::default(), None))
    }

    fn signed_out(&self) -> BTreeSet<Login> {
        let out = self.logins.iter().filter(|(_, s)| !s.signed_in);
        out.map(|(login, _)| login.clone()).collect()
    }

    /// Order every observation, and advance the account revision only on a change.
    fn hear(&mut self, reading: &Reading, at: At) {
        let signed_in = reading.account.is_some();
        self.accounts.extend(reading.account.clone());
        match self.logins.get_mut(&reading.login) {
            Some(old) if at.newer(&old.last()) => {
                if old.signed_in != signed_in
                    || (old.account.is_some() && old.account != reading.account)
                {
                    *old = Signed {
                        at: at.seq,
                        origin: at.origin,
                        observed: None,
                        observed_origin: None,
                        signed_in,
                        account: reading.account.clone(),
                        initial: false,
                    };
                } else {
                    old.observed = Some(at.seq);
                    old.observed_origin = at.origin;
                    if old.account.is_none() {
                        old.account.clone_from(&reading.account);
                    }
                }
            }
            None => {
                self.logins.insert(
                    reading.login.clone(),
                    Signed {
                        at: at.seq,
                        origin: at.origin,
                        observed: None,
                        observed_origin: None,
                        signed_in,
                        account: reading.account.clone(),
                        initial: true,
                    },
                );
            }
            _ => (),
        }
    }
}

/// The document of an account's reading.
pub(crate) fn account(runtime: &str, account: &str) -> String {
    format!("{ACCOUNTS}{runtime}.{account}")
}

/// Record that an account has readings, and whether its login is signed in.
/// A sign-in or account change offers work again, including on redelivery.
pub(crate) async fn heard(hub: &dyn Hub, reading: &Reading, at: At) -> Result<bool> {
    let known = update(hub, |known| known.hear(reading, at)).await?;
    let signed = known.logins.get(&reading.login);
    Ok(signed.is_some_and(|s| s.signed_in && !s.initial && s.change().same_place(&at)))
}

/// The logins whose newest reading says that they are signed out.
pub(crate) async fn signed_out(hub: &dyn Hub) -> Result<BTreeSet<Login>> {
    Ok(Known::read(hub).await?.0.signed_out())
}

/// The logins that are signed out, and the refused stage offers each task
/// waits for an allowance on (from the same document).
pub(crate) async fn state(hub: &dyn Hub) -> Result<(BTreeSet<Login>, Waiting)> {
    let (known, _) = Known::read(hub).await?;
    Ok((known.signed_out(), waiting(known.waits)))
}

/// Also read each login's account state revision for refused offers.
pub(crate) async fn admission_state(
    hub: &dyn Hub,
) -> Result<(BTreeSet<Login>, Waiting, LoginChanges)> {
    let (known, _) = Known::read(hub).await?;
    let changes = known
        .logins
        .iter()
        .filter(|(_, signed)| !signed.initial)
        .map(|(login, signed)| (login.clone(), signed.change()))
        .collect();
    Ok((known.signed_out(), waiting(known.waits), changes))
}

pub(crate) type LoginChanges = BTreeMap<Login, At>;

#[cfg(test)]
#[test]
fn unchanged_observation_orders_delayed_account_changes() {
    let mut known = Known::default();
    let mut reading = Reading {
        login: Login {
            host: "host-a".into(),
            login: "claude-a".into(),
        },
        account: Some("account-a".into()),
    };
    known.hear(&reading, At::of(10, None));
    known.hear(&reading, At::of(30, None));
    reading.account = Some("account-b".into());
    known.hear(&reading, At::of(20, None));
    reading.account = None;
    known.hear(&reading, At::of(25, None));
    let signed = &known.logins[&reading.login];
    assert_eq!(signed.account.as_deref(), Some("account-a"));
    assert_eq!(signed.at, 10);
    assert_eq!(signed.observed, Some(30));
    known.hear(&reading, At::of(40, None));
    assert!(known.signed_out().contains(&reading.login));
    assert_eq!(known.logins[&reading.login].at, 40);
}

fn waiting(waits: Listed) -> Waiting {
    waits
        .into_iter()
        .filter(|(_, short)| !short.waiting.is_empty())
        .map(|(task, short)| (task, short.waiting))
        .collect()
}

/// Whether this turn is over and its allowance ran out. The bridge states it as
/// `ended`: only an outcome `failed` has the phase of that name.
pub(crate) fn spent_by(turn: &serde_json::Value) -> bool {
    matches!(turn["phase"].as_str(), Some("ended" | "failed")) && turn["outcome"] == "quota"
}

/// Record that this turn of any seat ended on a spent allowance, if it did.
pub(crate) async fn ran_out(hub: &dyn Hub, turn: &serde_json::Value) -> Result<()> {
    let (Some(host), Some(login), Some(ended)) = (
        turn["host"].as_str(),
        turn["account"].as_str(),
        turn["ended_at"].as_str(),
    ) else {
        return Ok(());
    };
    if !spent_by(turn) || parse_stamp(ended).is_none() {
        return Ok(());
    }
    update(hub, |known| {
        let logins = known.ran_out_by_host.entry(host.into()).or_default();
        let at = logins.entry(login.into()).or_default();
        // The stamps have one width, so their text orders them.
        if at.as_str() < ended {
            *at = ended.into();
        }
    })
    .await?;
    Ok(())
}

/// A reading may serve more than its writer. Check the login that would
/// take the turn, once its reading has been selected.
#[derive(Debug)]
pub(crate) struct Cutoffs {
    by_host: BTreeMap<String, BTreeMap<String, String>>,
    legacy: BTreeMap<String, String>,
}

impl Cutoffs {
    pub(crate) fn spent(&self, host: &str, login: &str, collected: Time) -> bool {
        let local = self.by_host.get(host).and_then(|m| m.get(login));
        local
            .max(self.legacy.get(login))
            .and_then(|at| parse_stamp(at))
            .is_some_and(|ended| collected <= ended)
    }
}

/// Attach the current quota ends to this snapshot only.
pub(crate) async fn since_turns(
    hub: &dyn Hub,
    mut usage: Vec<UsageRecord>,
) -> Result<Vec<UsageRecord>> {
    let (known, _) = Known::read(hub).await?;
    let cutoffs = Arc::new(Cutoffs {
        by_host: known.ran_out_by_host,
        legacy: known.ran_out,
    });
    for r in &mut usage {
        r.cutoffs = Some(cutoffs.clone());
    }
    Ok(usage)
}

/// Record what this task waits for, or that it waits for no allowance.
pub(crate) async fn set(hub: &dyn Hub, task: &Task, short: Option<&Short>) -> Result<()> {
    update(hub, |known| {
        match short {
            Some(short) => known.waits.insert(task.clone(), short.clone()),
            None => known.waits.remove(task),
        };
    })
    .await?;
    Ok(())
}

/// Record what every task waits for, in one write: the watcher looks again
/// after each.
pub(crate) async fn replace(hub: &dyn Hub, all: &Listed) -> Result<()> {
    update(hub, |known| known.waits.clone_from(all)).await?;
    Ok(())
}

/// Gives what is kept after the edit.
async fn update(hub: &dyn Hub, edit: impl Fn(&mut Known)) -> Result<Known> {
    loop {
        let (before, revision) = Known::read(hub).await?;
        let mut known = before.clone();
        edit(&mut known);
        if known == before {
            return Ok(known);
        }
        let after = known.clone();
        let waits = known.waits.into_iter();
        let logins = known.logins.into_iter();
        let value = serde_json::to_value(Saved {
            waits: waits.map(|(task, short)| Wait { task, short }).collect(),
            accounts: known.accounts,
            logins: logins
                .map(|(login, signed)| Kept { login, signed })
                .collect(),
            ran_out: known.ran_out,
            ran_out_by_host: known.ran_out_by_host,
        })?;
        let written = match revision {
            Some(r) => hub.doc_update(WAITS, value, r).await,
            None => hub.doc_create(WAITS, value).await,
        };
        match written {
            Ok(_) => return Ok(after),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Publish a wake if a listed task can use an account again. One wake offers
/// the room to every task that waits, so give no more than one for each look.
/// Gives the time at which the next stop ends by itself.
async fn look(hub: &dyn Hub, known: &Known, kept: &crate::Kept) -> Result<Option<Time>> {
    let waits = &known.waits;
    if waits.is_empty() {
        return Ok(None);
    }
    // Rules that change offer the room by their own event.
    let rules = hub.doc_get(RULES).await?;
    let Some(rules) = rules.and_then(|d| serde_json::from_value::<Rules>(d.value).ok()) else {
        return Ok(None);
    };
    let reading = crate::dispatch::Reading::new(kept, crate::Tuning::default());
    let usage = reading.usage(hub).await?;
    let now = hub.clock().now();
    let out = known.signed_out();
    for (task, short) in waits {
        let mut spent = short.spent.iter();
        let Some(o) = spent.find(|o| rules.usable(o, &usage, &out, now)) else {
            continue;
        };
        let id = format!("allowance-{}-{}", short.at, crate::review::scope(task));
        // This one is out already, for another task's reset or before a stop.
        if hub.fetch(&id).await?.is_some() {
            continue;
        }
        let why = format!("{} on {} can be used again", o.model, o.account);
        crate::wake::once(hub, task, id, short.at, RULE, "again", why).await?;
        break;
    }
    Ok(rules.usage_dispatch.next_release(&usage, now))
}

/// Look once at what is listed now.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    let (known, _) = Known::read(hub).await?;
    look(hub, &known, &crate::Kept::default()).await.map(drop)
}

/// Follow the list and, while a task is on it, the usage documents. As in
/// `wake`, each look follows the opened watches, and a restart resumes from the
/// list.
pub(crate) async fn watch(hub: Arc<dyn Hub>, kept: crate::Kept) -> Result<()> {
    let mut lists = hub.doc_watch(WAITS).await?;
    let clock = hub.clock();
    let (mut known, _) = Known::read(hub.as_ref()).await?;
    let mut accounts = None;
    loop {
        if known.waits.is_empty() {
            accounts = None;
        } else if accounts.is_none() {
            accounts = Some(hub.doc_watch_all(ACCOUNTS).await?);
        }
        // One look serves every change that is here already.
        if let Some(docs) = &mut accounts {
            while let Some(doc) = docs.next().now_or_never() {
                let Some(doc) = doc else { return Ok(()) };
                doc?;
            }
        }
        let next = look(hub.as_ref(), &known, &kept).await?;
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        let account = async {
            match &mut accounts {
                Some(docs) => docs.next().await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            doc = lists.next() => {
                let Some(doc) = doc else { return Ok(()) };
                known = Known::from_doc(hub.as_ref(), Some(doc?)).await?.0;
            }
            doc = account => {
                let Some(doc) = doc else { return Ok(()) };
                doc?;
            }
            () = due => (),
        }
    }
}
