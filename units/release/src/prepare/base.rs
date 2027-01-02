//! `base REPO COMMIT TAG` of `override.release.v4` (hgl-ai#4985): the operator says which landing
//! GitHub's last tag stands for, where the unit does not guess.
//!
//! `doc.release.base.REPO` has the word in force, the landing that the open run counts from, and
//! what came of each request. A run, a word and each delivery of one compete for its revision,
//! also those of two processes in a roll:
//!
//! - A word reads it before it reads the run. So it is refused beside an open run, or the run
//!   finds it there.
//! - A run writes the landing before its first step, and counts from that one to its end. It
//!   stops where the word or the forge's `main` says another by then.
//! - A request has one outcome here, a refusal too, before the kit records it.
//!
//! No other unit reads it.

use std::sync::PoisonError;

use anyhow::{Context as _, Result};
use hgl_ai_kit::{
    Hub, HubError,
    clock::utc_stamp,
    hub::Revision,
    key_token,
    way::{Outcome, Record as Recorded},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Preparer;
use crate::{
    cut::{self, From, Unknown, View},
    list::Entry,
    redact::line,
    reviews,
    run::{self, Run},
    sources::wrong,
};

/// A tag of GitHub, the commit that it is on there, and the landing that it stands for.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Stands {
    pub tag: String,
    pub on: String,
    pub commit: String,
}

/// The operator's last word.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Said {
    #[serde(flatten)]
    stands: Stands,
    request: String,
    /// The request's place in the hub's order.
    seq: u64,
    at: String,
}

/// What a run counts from, by its id and its start.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pin {
    #[serde(flatten)]
    stands: Stands,
    run: String,
    started_at: String,
}

/// What came of a request that the kit has not recorded yet.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Decided {
    request: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    said: Option<Said>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<Pin>,
    #[serde(default)]
    decided: Vec<Decided>,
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

impl Held {
    async fn read(hub: &dyn Hub, repo: &str) -> Result<Self> {
        let repo = key_token(repo).map_err(anyhow::Error::msg)?;
        let key = format!("doc.release.base.{repo}");
        let doc = hub.doc_get(&key).await?;
        let revision = doc.as_ref().map(|doc| doc.revision);
        // Without it the tag stalls the start as before, and the same way says it anew. An open
        // run is held against its own landings.
        let record = doc.map(|doc| serde_json::from_value(doc.value).ok());
        let record = record.map(|record| {
            record.unwrap_or_else(|| {
                tracing::warn!(%key, "it cannot be read, so nothing in it counts");
                Record::default()
            })
        });
        Ok(Self {
            key,
            record: record.unwrap_or_default(),
            revision,
        })
    }

    /// Write it over the revision that was read. `false`: another wrote it since.
    async fn save(&self, hub: &dyn Hub) -> Result<bool> {
        let value = json!(self.record);
        let went = match self.revision {
            Some(revision) => hub.doc_update(&self.key, value, revision).await,
            None => hub.doc_create(&self.key, value).await,
        };
        match went {
            Ok(_) => Ok(true),
            Err(HubError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// What the kit recorded of a request. From then on it answers by that.
async fn recorded(hub: &dyn Hub, id: &str) -> Result<Option<Result<(), String>>> {
    let doc = hub.doc_get(&format!("doc.release.override.{id}")).await?;
    let record = doc.and_then(|doc| serde_json::from_value::<Recorded>(doc.value).ok());
    Ok(record.map(|record| match record.outcome {
        Outcome::Done => Ok(()),
        Outcome::Refused => Err(record.refusal.unwrap_or_default()),
    }))
}

/// Whether `id` already has an outcome in `record` or in the kit's override record.
async fn already_decided(
    hub: &dyn Hub,
    record: &Record,
    id: &str,
) -> Result<Option<Result<(), String>>> {
    if let Some(row) = record.decided.iter().rev().find(|row| row.request == id) {
        return Ok(Some(row.refused.clone().map_or(Ok(()), Err)));
    }
    recorded(hub, id).await
}

impl Preparer {
    /// [`cut::view`] for a start, with what the operator said and the revision of
    /// `doc.release.base.REPO` that was read.
    pub(super) async fn view_with_rev(
        &self,
        r: &Entry,
        abandoned: &[String],
    ) -> Result<(View, Option<Revision>)> {
        let held = Held::read(self.hub.as_ref(), &r.repo).await?;
        let view = self.look(r, None, abandoned, &held.record).await?;
        Ok((view, held.revision))
    }

    /// The current revision of `doc.release.base.REPO`, without reading the forge or GitHub.
    pub(super) async fn base_revision(&self, repo: &str) -> Result<Option<Revision>> {
        Ok(Held::read(self.hub.as_ref(), repo).await?.revision)
    }

    /// [`cut::view`] for a start, with what the operator said.
    pub(super) async fn view(&self, r: &Entry, abandoned: &[String]) -> Result<View> {
        Ok(self.view_with_rev(r, abandoned).await?.0)
    }

    /// [`cut::view`] for an open run, from the landing that it counts from.
    pub(super) async fn view_of(&self, r: &Entry, run: &Run) -> Result<View> {
        let abandoned: Vec<_> = run.abandoned.iter().map(|a| a.version.clone()).collect();
        match (&run.since, self.hold(r, run).await?) {
            (Some(since), Some(stands)) => {
                let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
                let from = From::Fixed(&stands);
                cut::view(forge, github, r, Some(&since.tag), &abandoned, from).await
            }
            _ => self.view(r, &abandoned).await,
        }
    }

    /// Where it is not known which landing the tag stands for, `health` says so until a look
    /// finds that it is.
    async fn look(
        &self,
        r: &Entry,
        since: Option<&str>,
        abandoned: &[String],
        record: &Record,
    ) -> Result<View> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let from = From::Tag(record.said.as_ref().map(|said| &said.stands));
        let went = cut::view(forge, github, r, since, abandoned, from).await;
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

    /// Fix the landing that an open run counts from, once. `None`: it is a first release. A run
    /// that lists other landings than those after it is wrong: a word came as it started, or
    /// `main` got a landing that the tag could stand for as well.
    pub(super) async fn hold(&self, r: &Entry, run: &Run) -> Result<Option<Stands>> {
        let Some(since) = &run.since else {
            return Ok(None);
        };
        let tag = &since.tag;
        let scheme = cut::scheme(r)?;
        let version = r.how.version_of(tag);
        if version.and_then(|v| scheme.parts(v)).is_none() {
            let why = format!("the saved tag {tag} is not a release version");
            return Err(wrong(why));
        }
        let check = |on: &str| {
            if on != since.commit {
                return Err(wrong(format!(
                    "GitHub's tag {tag} was on {} when the run started, and is on {on} now",
                    since.commit
                )));
            }
            Ok(())
        };
        let abandoned: Vec<_> = run.abandoned.iter().map(|a| a.version.clone()).collect();
        loop {
            let mut held = Held::read(self.hub.as_ref(), &r.repo).await?;
            let own = held.record.run.as_ref().filter(|pin| {
                pin.run == run.id && pin.started_at == run.started_at && pin.stands.tag == since.tag
            });
            if let Some(pin) = own {
                check(&pin.stands.on)?;
                let on = self.github.tagged(&r.repo, tag).await;
                let on = on.with_context(|| format!("GitHub's tag {tag} cannot be read"))?;
                check(&on.commit)?;
                return Ok(Some(pin.stands.clone()));
            }
            let view = self.look(r, Some(tag), &abandoned, &held.record).await?;
            let stands = view
                .stands()
                .ok_or_else(|| wrong("the run has no last release"))?;
            check(&stands.on)?;
            let next = view.next().map(|landing| &landing.commit);
            if let Some(first) = run.changes.first()
                && next != Some(&first.commit)
            {
                return Err(wrong(format!(
                    "the run lists what landed from {} on, and GitHub's tag {tag} stands for the \
                     landing {} by now",
                    first.commit, stands.commit
                )));
            }
            held.record.run = Some(Pin {
                stands: stands.clone(),
                run: run.id.clone(),
                started_at: run.started_at.clone(),
            });
            if held.save(self.hub.as_ref()).await? {
                // Only the winner of the base revision may discard landing evidence.
                self.prune_reviews(&r.repo, &view).await;
                return Ok(Some(stands));
            }
        }
    }

    pub(super) async fn prune_reviews(&self, repo: &str, view: &View) {
        let out = view.released().iter().map(|l| l.commit.as_str()).collect();
        let before = self.now() - self.figures().keep_receipts;
        if let Err(e) = reviews::prune(self.hub.as_ref(), repo, &out, before).await {
            tracing::warn!(%repo, why = %line(&format!("{e:#}")), "old rows are left");
        }
    }

    /// Take away the rows of what is out in a repository that `serves` does not name, once for each
    /// tick: no run of it does. Nothing waits for this.
    pub(super) async fn prune_unserved(&self, r: &Entry) {
        let repo = r.repo.as_str();
        {
            let mut unserved = self.unserved.lock().unwrap_or_else(PoisonError::into_inner);
            if !unserved.remove(repo) {
                return;
            }
        }
        let prune = async {
            let hub = self.hub.as_ref();
            // A run that is open, or cannot be read, may still need them.
            let run = self.run(repo).await?;
            let over = run.as_ref().is_none_or(|run| run.state.over());
            if !over || !reviews::any(hub, repo).await? {
                return Ok(());
            }
            let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
            let held = Held::read(hub, repo).await?;
            let from = From::Tag(held.record.said.as_ref().map(|said| &said.stands));
            // The tag of one that was abandoned can still be there, and nothing of it is out.
            let abandoned = run.iter().flat_map(|run| &run.abandoned);
            let abandoned: Vec<_> = abandoned.map(|a| a.version.clone()).collect();
            let view = cut::view(forge, github, r, None, &abandoned, from).await?;
            self.prune_reviews(repo, &view).await;
            anyhow::Ok(())
        };
        if let Err(e) = prune.await {
            tracing::warn!(%repo, why = %line(&format!("{e:#}")), "old rows are left");
        }
    }

    /// What was already decided on the hub for this `override base` request, without touching
    /// the forge or GitHub.
    pub(crate) async fn base_decided(
        &self,
        repo: &str,
        id: &str,
    ) -> Result<Option<Result<(), String>>> {
        let hub = self.hub.as_ref();
        let held = Held::read(hub, repo).await?;
        already_decided(hub, &held.record, id).await
    }

    /// Decide and record `word` if it needs no forge or GitHub reads (already decided, or refused
    /// by the release list, request order, or an open run). `None`: external reads are needed.
    pub(crate) async fn base_fast(&self, word: &Word<'_>) -> Result<Option<Result<(), String>>> {
        self.decide_base(word, false).await
    }

    /// Take the operator's word, or say why not. Either is written down before it is said, so
    /// each delivery of the request says the same. An error is the hub's, and the request is to
    /// come again: what became of it is not known.
    pub async fn base(&self, word: &Word<'_>) -> Result<Result<(), String>> {
        self.decide_base(word, true)
            .await
            .map(|outcome| outcome.expect("base with external reads always decides"))
    }

    /// Shared decision loop for `base` and `base_fast`. External reads run without holding the
    /// repository's turn; the final revalidation and write take the turn and re-check both
    /// `doc.release.base.REPO` and `doc.release.run.REPO`.
    async fn decide_base(
        &self,
        word: &Word<'_>,
        read_external: bool,
    ) -> Result<Option<Result<(), String>>> {
        let (hub, repo) = (self.hub.as_ref(), word.repo);
        loop {
            // Before the run is read, and before what the kit recorded: a request leaves this
            // document only after that.
            let held = Held::read(hub, repo).await?;
            if let Some(outcome) = already_decided(hub, &held.record, word.id).await? {
                return Ok(Some(outcome));
            }
            let (fast, run_rev) = self.weigh_fast(word, &held.record, read_external).await?;
            let judged = match fast {
                FastBase::Refused(why) => Err(why),
                FastBase::NeedsExternal => return Ok(None),
                FastBase::Check(r, abandoned) => {
                    if !read_external {
                        return Ok(None);
                    }
                    let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
                    match cut::on(forge, github, r, &abandoned, word.tag, word.commit).await {
                        Err(e) if e.is::<HubError>() => return Err(e),
                        Err(e) => Err(format!("{e:#}. Nothing was changed: ask again")),
                        Ok(judged) => judged,
                    }
                }
            };
            let judged = judged.map_err(|why| line(&why));
            let _turn = self.take(repo).await;
            let mut latest = Held::read(hub, repo).await?;
            if let Some(outcome) = already_decided(hub, &latest.record, word.id).await? {
                return Ok(Some(outcome));
            }
            let latest_run = run::of(hub, repo).await?.map(|doc| doc.revision);
            if latest.revision != held.revision || latest_run != run_rev {
                continue;
            }
            let mut open = Vec::new();
            for row in std::mem::take(&mut latest.record.decided) {
                if recorded(hub, &row.request).await?.is_none() {
                    open.push(row);
                }
            }
            open.push(Decided {
                request: word.id.to_owned(),
                refused: judged.as_ref().err().cloned(),
            });
            latest.record.decided = open;
            if let Ok(on) = &judged {
                latest.record.said = Some(Said {
                    stands: Stands {
                        tag: word.tag.to_owned(),
                        on: on.clone(),
                        commit: word.commit.to_owned(),
                    },
                    request: word.id.to_owned(),
                    seq: word.seq,
                    at: utc_stamp(self.now()),
                });
            }
            if !latest.save(hub).await? {
                continue;
            }
            if judged.is_ok() {
                tracing::info!(%repo, id = %word.id, tag = %word.tag, commit = %word.commit,
                    "what a tag stands for, by the operator");
                // Both sides were read now, so what kept a run from starting before is past.
                let mut unknown = self.unknown.lock().unwrap_or_else(PoisonError::into_inner);
                unknown.remove(repo);
                let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
                trouble.remove(repo);
                drop((unknown, trouble));
                self.wake_starts(repo);
            }
            return Ok(Some(judged.map(drop)));
        }
    }

    /// Pre-checks that need no forge or GitHub reads (unless `read_external` is true for an open
    /// run whose publication state requires checking the forge), together with the revision of
    /// `doc.release.run.REPO` that was read.
    async fn weigh_fast(
        &self,
        word: &Word<'_>,
        record: &Record,
        read_external: bool,
    ) -> Result<(FastBase<'_>, Option<Revision>)> {
        let repo = word.repo;
        let doc = run::of(self.hub.as_ref(), repo).await?;
        let run_rev = doc.as_ref().map(|d| d.revision);
        let r = match self.released(repo) {
            Ok(r) => r,
            Err(why) => return Ok((FastBase::Refused(why), run_rev)),
        };
        if let Some(said) = record.said.as_ref().filter(|said| said.seq > word.seq) {
            return Ok((
                FastBase::Refused(format!(
                    "a later request, {}, said what {} stands for",
                    said.request, said.stands.tag
                )),
                run_rev,
            ));
        }
        let mut abandoned = Vec::new();
        if let Some(doc) = doc {
            match &doc.run {
                Ok(run) if run.state.over() => {
                    abandoned.extend(run.abandoned.iter().map(|a| a.version.clone()));
                }
                _ => {
                    let checks_forge = !run::is_tagged_on_forge(repo, &doc.value)
                        && (run::forge_tag_step(repo, &doc.value).is_some()
                            || doc
                                .run
                                .as_ref()
                                .is_ok_and(|run| run.state == run::State::Publishing)
                            || (doc.run.is_err() && run::may_have_tag(&doc.value)));
                    if !read_external && checks_forge {
                        return Ok((FastBase::NeedsExternal, run_rev));
                    }
                    return Ok((
                        FastBase::Refused(self.open_run_refusal(repo, &doc).await?),
                        run_rev,
                    ));
                }
            }
        }
        Ok((FastBase::Check(r, abandoned), run_rev))
    }
}

enum FastBase<'a> {
    Refused(String),
    NeedsExternal,
    Check(&'a Entry, Vec<String>),
}
