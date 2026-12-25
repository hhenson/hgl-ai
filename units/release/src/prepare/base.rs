//! `base REPO COMMIT TAG` of `override.release.v3` (hgl-ai#4985): the operator says which landing
//! GitHub's last tag stands for, where the unit does not guess. It is kept in
//! `doc.release.base.REPO`, each with its tag and with the commit that the tag was on, and counts
//! for those alone. No other unit reads it.

use std::sync::PoisonError;

use anyhow::Result;
use hgl_ai_kit::{Hub, clock::utc_stamp, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Preparer;
use crate::{
    cut::{self, Unknown, View},
    list::Entry,
    run,
};

/// What one request said.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Said {
    pub tag: String,
    /// The commit that the tag was on, on GitHub.
    pub on: String,
    /// The landing that it stands for.
    pub commit: String,
    request: String,
    /// The request's place in the hub's order.
    seq: u64,
    at: String,
}

/// The last one of a tag is in force.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Record {
    said: Vec<Said>,
}

/// The request, by its envelope and its item.
pub struct Word<'a> {
    pub id: &'a str,
    pub seq: u64,
    pub repo: &'a str,
    pub commit: &'a str,
    pub tag: &'a str,
}

struct Held {
    key: String,
    record: Record,
    revision: Option<Revision>,
}

async fn read(hub: &dyn Hub, repo: &str) -> Result<Held> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    let key = format!("doc.release.base.{repo}");
    let doc = hub.doc_get(&key).await?;
    let revision = doc.as_ref().map(|doc| doc.revision);
    // Without it the tag stalls the start as before, and the same way says it anew.
    let record = doc.map(|doc| serde_json::from_value(doc.value).ok());
    let record = record.map(|record| {
        record.unwrap_or_else(|| {
            tracing::warn!(%key, "it cannot be read, so nothing in it counts");
            Record::default()
        })
    });
    Ok(Held {
        key,
        record: record.unwrap_or_default(),
        revision,
    })
}

impl Preparer {
    /// [`cut::view`] with what the operator said. Where it is not known which landing the tag
    /// stands for, `health` says so until a look finds that it is.
    pub(super) async fn view(
        &self,
        r: &Entry,
        since: Option<&str>,
        abandoned: &[String],
    ) -> Result<View> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let said = read(self.hub.as_ref(), &r.repo).await?.record.said;
        let went = cut::view(forge, github, r, since, abandoned, &said).await;
        let mut unknown = self.unknown.lock().unwrap_or_else(PoisonError::into_inner);
        match &went {
            Ok(_) => {
                unknown.remove(&r.repo);
            }
            Err(e) => {
                if let Some(of) = e.downcast_ref::<Unknown>() {
                    unknown.insert(r.repo.clone(), (of.to_string(), of.command()));
                }
            }
        }
        went
    }

    /// Take the operator's word. The inner error says why not, and nothing was written then. The
    /// outer one is of a read or of the hub.
    pub async fn base(&self, word: &Word<'_>) -> Result<Result<(), String>> {
        let _busy = self.busy.lock().await;
        let (hub, repo) = (self.hub.as_ref(), word.repo);
        let r = match self.released(repo) {
            Ok(r) => r,
            Err(why) => return Ok(Err(why)),
        };
        let mut held = read(hub, repo).await?;
        let said = &held.record.said;
        // Done before its answer was lost.
        if !said.iter().any(|s| s.request == word.id) {
            let later = |s: &&Said| s.tag == word.tag && s.seq > word.seq;
            if let Some(later) = said.iter().rfind(later) {
                return Ok(Err(format!(
                    "a later request, {}, said what {} stands for",
                    later.request, word.tag
                )));
            }
            let mut abandoned = Vec::new();
            if let Some(doc) = run::of(hub, repo).await? {
                match &doc.run {
                    Ok(run) if run.state.over() => {
                        abandoned.extend(run.abandoned.iter().map(|a| a.version.clone()));
                    }
                    // What it takes for released was fixed as it started.
                    _ => {
                        let way = run::way_past(repo, &doc.value);
                        return Ok(Err(format!(
                            "{repo} has a run that is not over: `{way}` ends it first"
                        )));
                    }
                }
            }
            let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
            let on = cut::on(forge, github, r, &abandoned, word.tag, word.commit).await?;
            let on = match on {
                Ok(on) => on,
                Err(why) => return Ok(Err(why)),
            };
            held.record.said.push(Said {
                tag: word.tag.to_owned(),
                on,
                commit: word.commit.to_owned(),
                request: word.id.to_owned(),
                seq: word.seq,
                at: utc_stamp(self.now()),
            });
            let value = json!(held.record);
            match held.revision {
                Some(revision) => hub.doc_update(&held.key, value, revision).await?,
                None => hub.doc_create(&held.key, value).await?,
            };
            tracing::info!(%repo, id = %word.id, tag = %word.tag, commit = %word.commit,
                "what a tag stands for, by the operator");
        }
        // Both reads went well, so what kept a run from starting before is past.
        let mut unknown = self.unknown.lock().unwrap_or_else(PoisonError::into_inner);
        unknown.remove(repo);
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        trouble.remove(repo);
        Ok(Ok(()))
    }
}
