//! The tasks in hand: each saved create claim. A claim is followed also after
//! its worker was cleared or its repository's row has left the settings.
use super::{
    BINDINGS, Cause, ForgejoForge, Hub, Ingress, Intent, Result, hub_away, provider, refuse,
};
use crate::invalid;
use axum::http::StatusCode;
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

#[derive(Default)]
pub(in crate::adaptor) struct Claims(Mutex<BTreeMap<String, Claim>>);

impl Claims {
    fn rows(&self) -> MutexGuard<'_, BTreeMap<String, Claim>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn add(&self, key: &str, intent: &Intent) {
        self.rows().insert(key.to_owned(), Claim::new(key, intent));
    }

    /// Refused if another task has claimed the branch.
    pub(super) fn is_free(&self, key: &str, intent: &Intent) -> Result<()> {
        Claim::new(key, intent).is_free(&self.rows())
    }

    /// Take the branch before the claim is saved: of two tasks at one time, only
    /// one goes on. It stays taken if the hub's answer is lost.
    pub(super) fn reserve(&self, key: &str, intent: &Intent) -> Result<()> {
        let mut rows = self.rows();
        let claim = Claim::new(key, intent);
        claim.is_free(&rows)?;
        rows.insert(key.to_owned(), claim);
        Ok(())
    }

    pub(in crate::adaptor) fn of(&self, repo: &ForgejoForge) -> Vec<Claim> {
        let full = repo.full(&repo.repo);
        let rows = self.rows();
        let own = rows.values().filter(|claim| claim.repository == full);
        own.cloned().collect()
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

    fn is_free(&self, rows: &BTreeMap<String, Claim>) -> Result<()> {
        let other = rows.values().find(|claim| {
            claim.key != self.key
                && claim.repository == self.repository
                && claim.branch == self.branch
        });
        other.map_or(Ok(()), |other| {
            Err(refuse(
                Cause::Branch,
                format!(
                    "branch {} is task #{}'s: push this task's work to a branch of its own",
                    self.branch, other.issue
                ),
            ))
        })
    }

    pub(in crate::adaptor) async fn branch_tip(&self, repo: &ForgejoForge) -> Result<String> {
        provider::tip(repo, &self.branch, Cause::Moved).await
    }

    async fn read(&self, hub: &dyn Hub) -> Result<Option<Intent>> {
        let doc = hub.doc_get(&self.key).await.map_err(|_| hub_away())?;
        doc.map(|doc| serde_json::from_value(doc.value).map_err(|_| hub_away()))
            .transpose()
    }

    /// The PR of this claim, verified or only reported, after those of the task's
    /// ended lives.
    pub(in crate::adaptor) async fn bound(&self, hub: &dyn Hub) -> Result<Vec<u64>> {
        let Some(intent) = self.read(hub).await? else {
            return Ok(Vec::new());
        };
        let mut prs = intent.past;
        prs.extend(intent.pr.or(intent.created));
        Ok(prs)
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
        ingress.claims.add(&key, &intent);
    }
    Ok(())
}
