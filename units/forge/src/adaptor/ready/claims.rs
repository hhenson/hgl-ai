//! The tasks in hand: each saved create claim. The settings decide which
//! Ready is taken. A claim is followed also after its row has left them.
use super::{BINDINGS, ForgejoForge, Hub, Ingress, Intent, Result, provider, retry};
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
    branch: String,
}

#[derive(Default)]
pub(in crate::adaptor) struct Claims(Mutex<BTreeMap<String, Claim>>);

impl Claims {
    fn rows(&self) -> MutexGuard<'_, BTreeMap<String, Claim>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn add(&self, key: &str, intent: &Intent) {
        let claim = Claim {
            key: key.to_owned(),
            repository: intent.repository.clone(),
            branch: intent.branch.clone(),
        };
        self.rows().insert(key.to_owned(), claim);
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
    pub(in crate::adaptor) async fn branch_tip(&self, repo: &ForgejoForge) -> Result<String> {
        provider::tip(repo, &self.branch).await
    }

    async fn read(&self, hub: &dyn Hub) -> Result<Option<Intent>> {
        let doc = hub.doc_get(&self.key).await.map_err(|_| retry())?;
        doc.map(|doc| serde_json::from_value(doc.value).map_err(|_| retry()))
            .transpose()
    }

    /// The PR of this claim, verified or only reported.
    pub(in crate::adaptor) async fn bound(&self, hub: &dyn Hub) -> Result<Option<u64>> {
        let intent = self.read(hub).await?;
        Ok(intent.and_then(|intent| intent.pr.or(intent.created)))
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
