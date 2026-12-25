//! The tasks in hand: each saved create claim. A claim is followed also after
//! its worker was cleared or its repository's row has left the settings.
use super::{
    BINDINGS, Cause, ForgejoForge, Hub, Ingress, Intent, Result, Stop, hub_away, provider, refuse,
};
use crate::invalid;
use axum::http::StatusCode;
use hgl_ai_kit::{Doc, HubError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What does not change in a claim. The rest is read from the hub.
#[derive(Clone)]
pub(in crate::adaptor) struct Claim {
    key: String,
    repository: String,
    issue: u64,
    branch: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// Confirmed saved on the hub with `unsent == false`.
    Confirmed,
    /// A claim write (`doc_create` / `doc_update`) is running for this task.
    InFlight,
    /// A claim write failed and the hub could not be read back to prove whether
    /// it committed. Re-checked against the hub on any later conflict.
    Uncertain,
}

#[derive(Clone)]
struct Entry {
    claim: Claim,
    state: State,
    seq: u64,
}

#[derive(Default)]
struct Inner {
    rows: BTreeMap<String, Entry>,
    next_seq: u64,
}

enum Conflict {
    Active(u64),
    Uncertain(String, u64),
}

fn conflict(rows: &BTreeMap<String, Entry>, claim: &Claim) -> Option<Conflict> {
    let mut uncertain = None;
    for entry in rows.values() {
        if entry.claim.key != claim.key
            && entry.claim.repository == claim.repository
            && entry.claim.branch == claim.branch
        {
            match entry.state {
                State::Confirmed | State::InFlight => {
                    return Some(Conflict::Active(entry.claim.issue));
                }
                State::Uncertain => {
                    if uncertain.is_none() {
                        uncertain = Some(Conflict::Uncertain(entry.claim.key.clone(), entry.seq));
                    }
                }
            }
        }
    }
    uncertain
}

fn taken(branch: &str, issue: u64) -> Stop {
    let why = format!(
        "branch {branch} is task #{issue}'s: push this task's work to a branch of its own"
    );
    refuse(Cause::Branch, why)
}

fn finish_from_doc(
    inner: &mut Inner,
    key: &str,
    seq: u64,
    doc: std::result::Result<Option<Doc>, HubError>,
) {
    if inner.rows.get(key).is_none_or(|entry| entry.seq != seq) {
        return;
    }
    match doc {
        Ok(None) => {
            inner.rows.remove(key);
        }
        Ok(Some(doc)) => match serde_json::from_value::<Intent>(doc.value) {
            Ok(intent) if intent.unsent => {
                inner.rows.remove(key);
            }
            Ok(intent) => {
                let entry = inner.rows.get_mut(key).expect("checked");
                entry.claim = Claim::new(key, &intent);
                entry.state = State::Confirmed;
            }
            Err(_) => {
                let entry = inner.rows.get_mut(key).expect("checked");
                entry.state = State::Confirmed;
            }
        },
        Err(_) => {
            let entry = inner.rows.get_mut(key).expect("checked");
            entry.state = State::Uncertain;
        }
    }
}

#[derive(Default)]
pub(in crate::adaptor) struct Claims(Mutex<Inner>);

pub(super) struct Reservation<'a> {
    claims: &'a Claims,
    key: String,
    seq: u64,
    settled: bool,
}

impl Reservation<'_> {
    pub(super) fn confirm(mut self) {
        self.settled = true;
        let mut inner = self.claims.inner();
        if let Some(entry) = inner.rows.get_mut(&self.key)
            && entry.seq == self.seq
        {
            entry.state = State::Confirmed;
        }
    }

    pub(super) async fn release(mut self, hub: &dyn Hub, err: &HubError) {
        if matches!(err, HubError::Denied { .. } | HubError::Invalid(_)) {
            self.settled = true;
            let mut inner = self.claims.inner();
            let same = |entry: &Entry| entry.seq == self.seq;
            if inner.rows.get(&self.key).is_some_and(same) {
                inner.rows.remove(&self.key);
            }
            return;
        }
        let doc = hub.doc_get(&self.key).await;
        self.settled = true;
        let mut inner = self.claims.inner();
        finish_from_doc(&mut inner, &self.key, self.seq, doc);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let mut inner = self.claims.inner();
            if let Some(entry) = inner.rows.get_mut(&self.key)
                && entry.seq == self.seq
            {
                entry.state = State::Uncertain;
            }
        }
    }
}

impl Claims {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn add(&self, key: &str, intent: &Intent) {
        let mut inner = self.inner();
        inner.next_seq += 1;
        let seq = inner.next_seq;
        inner.rows.insert(
            key.to_owned(),
            Entry {
                claim: Claim::new(key, intent),
                state: State::Confirmed,
                seq,
            },
        );
    }

    pub(super) fn remove(&self, key: &str) {
        self.inner().rows.remove(key);
    }

    async fn resolve(&self, hub: &dyn Hub, key: &str, seq: u64) -> Result<()> {
        let doc = hub.doc_get(key).await.map_err(|_| hub_away())?;
        let mut inner = self.inner();
        let same = |entry: &Entry| entry.seq == seq && entry.state == State::Uncertain;
        if inner.rows.get(key).is_some_and(same) {
            finish_from_doc(&mut inner, key, seq, Ok(doc));
        }
        Ok(())
    }

    /// Refused if another task has claimed the branch.
    pub(super) async fn is_free(&self, hub: &dyn Hub, key: &str, intent: &Intent) -> Result<()> {
        let claim = Claim::new(key, intent);
        loop {
            let found = conflict(&self.inner().rows, &claim);
            match found {
                None => return Ok(()),
                Some(Conflict::Active(issue)) => return Err(taken(&claim.branch, issue)),
                Some(Conflict::Uncertain(other, seq)) => self.resolve(hub, &other, seq).await?,
            }
        }
    }

    /// Take the branch before the claim is saved: of two tasks at one time, only
    /// one goes on. If the write fails without saving a spent claim, releasing the
    /// reservation frees the branch again.
    pub(super) async fn begin<'a>(
        &'a self,
        hub: &dyn Hub,
        key: &str,
        intent: &Intent,
    ) -> Result<Reservation<'a>> {
        let claim = Claim::new(key, intent);
        loop {
            let found = {
                let mut inner = self.inner();
                match conflict(&inner.rows, &claim) {
                    None => {
                        inner.next_seq += 1;
                        let seq = inner.next_seq;
                        inner.rows.insert(
                            key.to_owned(),
                            Entry {
                                claim,
                                state: State::InFlight,
                                seq,
                            },
                        );
                        return Ok(Reservation {
                            claims: self,
                            key: key.to_owned(),
                            seq,
                            settled: false,
                        });
                    }
                    Some(found) => found,
                }
            };
            match found {
                Conflict::Active(issue) => return Err(taken(&claim.branch, issue)),
                Conflict::Uncertain(other, seq) => self.resolve(hub, &other, seq).await?,
            }
        }
    }

    pub(in crate::adaptor) fn of(&self, repo: &ForgejoForge) -> Vec<Claim> {
        let full = repo.full(&repo.repo);
        let inner = self.inner();
        let own = inner
            .rows
            .values()
            .filter(|entry| entry.state != State::InFlight && entry.claim.repository == full)
            .map(|entry| entry.claim.clone());
        own.collect()
    }

    // Track moves even if a lost create response delayed the binding.
    // The branch alone never authorizes a Ready publication. Two tasks can
    // have claimed one branch, and only the PR's marker tells whose it is.
    pub(in crate::adaptor) fn tracking(&self, repo: &ForgejoForge, pull: &Value) -> Vec<Claim> {
        let full = repo.full(&repo.repo);
        let local = pull["head"]["repo"]["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(&full));
        let mut claims = self.of(repo);
        claims.retain(|claim| local && pull["head"]["ref"] == claim.branch);
        claims
    }
}

impl Claim {
    fn new(key: &str, intent: &Intent) -> Self {
        Self {
            key: key.to_owned(),
            repository: intent.repository.clone(),
            issue: intent.issue,
            branch: intent.branch.clone(),
        }
    }

    pub(in crate::adaptor) async fn branch_tip(&self, repo: &ForgejoForge) -> Result<String> {
        provider::tip(repo, &self.branch, Cause::Moved).await
    }

    async fn read(&self, hub: &dyn Hub) -> Result<Option<Intent>> {
        let doc = hub.doc_get(&self.key).await.map_err(|_| hub_away())?;
        doc.map(|doc| serde_json::from_value(doc.value).map_err(|_| hub_away()))
            .transpose()
    }

    /// The PR of this claim, verified or only reported.
    pub(in crate::adaptor) async fn bound(&self, hub: &dyn Hub) -> Result<Option<u64>> {
        let intent = self.read(hub).await?;
        Ok(intent.and_then(|intent| intent.pr.or(intent.created)))
    }

    /// The PR of a create whose answer was lost, among `pulls`. It can have closed
    /// before anything read it, and then only the marker tells whose it is.
    pub(in crate::adaptor) async fn lost(
        &self,
        hub: &dyn Hub,
        pulls: &[Value],
    ) -> Result<Option<u64>> {
        let Some(intent) = self.read(hub).await?.filter(Intent::is_lost) else {
            return Ok(None);
        };
        let numbers = pulls.iter().filter_map(|pull| {
            let number = pull["number"].as_u64()?;
            intent.matches_identity(number, pull).then_some(number)
        });
        Ok(numbers.max())
    }

    /// Whether the create was sent, and nothing says which PR it made.
    pub(in crate::adaptor) async fn is_lost(&self, hub: &dyn Hub) -> Result<bool> {
        Ok(self.read(hub).await?.is_some_and(|intent| intent.is_lost()))
    }

    // A scan or sync may recover this PR before the next Ready attempt.
    // Only import the claim's observations after verifying its marker.
    pub(in crate::adaptor) async fn recover(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        pull: &Value,
    ) -> std::result::Result<Option<String>, StatusCode> {
        let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
        let Some(intent) = self.read(hub).await.map_err(unavailable)? else {
            return Ok(None);
        };
        if !intent.unsent
            && intent.pr.is_none()
            && intent.created.is_none_or(|pr| pr == number)
            && intent.matches_identity(number, pull)
        {
            if pull["state"] == "open" && pull["merged"] == false {
                intent.replay_tips(hub, repo, number, pull).await?;
            } else if pull["state"] == "closed" && intent.created == Some(number) {
                // A late sync needs the verified 201 even if no open
                // read imported the claim. Never replay tips while closed.
                return Ok(intent.empty_opening);
            }
        }
        Ok(None)
    }
}

/// Every saved claim, by its key.
pub(super) async fn saved(hub: &dyn Hub) -> crate::Result<Vec<(String, Intent)>> {
    let unread = || invalid("could not read the task bindings");
    let mut claims = Vec::new();
    for key in hub.doc_keys(BINDINGS).await.map_err(|_| unread())? {
        if let Some(doc) = hub.doc_get(&key).await.map_err(|_| unread())? {
            let intent = serde_json::from_value(doc.value).map_err(|_| unread())?;
            claims.push((key, intent));
        }
    }
    Ok(claims)
}

pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    for (key, intent) in saved(ingress.hub.as_ref()).await? {
        if !intent.unsent {
            ingress.claims.add(&key, &intent);
        }
    }
    Ok(())
}
