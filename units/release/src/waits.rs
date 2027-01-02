//! What a run waits for at its proofs, reviews and blockers (hgl-ai#4352), in a document of
//! its own, `doc.release.waits.<repo>`: the causes, each with its issue, and the landing
//! that the next cut has to hold. The run's document says what is proven; this one keeps a
//! restart from asking twice. No other unit reads it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use hgl_ai_kit::{Hub, hub::Revision, key_token};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{doc, heard::Said, list::Entry, published::Compared, run::Run, sources::wrong};

const PREFIX: &str = "doc.release.waits.";
pub(crate) const REHEARSAL: &str = "rehearsal";
const ISSUES_PREFIX: &str = "doc.release.issues.";

/// Persistent per-repository history of issues seen with `release-blocker`, `bug`, or a P1
/// title, surviving across runs and updated even when no run is open. No other unit reads it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct IssueHistory {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub blockers: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub bugs: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub p1: BTreeSet<u64>,
}

impl IssueHistory {
    /// Take the labels and the title that an event of the forge names.
    pub fn take(&mut self, said: &Said) {
        let set = |of: &mut BTreeSet<u64>, is: bool| match is {
            true => of.insert(said.number),
            false => of.remove(&said.number),
        };
        match said.kind.as_str() {
            "issue-labelled" => {
                set(&mut self.blockers, said.blocker);
                set(&mut self.bugs, said.bug);
            }
            "issue-edited" | "issue-opened" => {
                if let Some(p1) = said.p1 {
                    set(&mut self.p1, p1);
                }
            }
            _ => {}
        }
    }
}

/// The per-repository issue history as read, for its next write.
pub struct HeldIssues {
    pub history: IssueHistory,
    saved: Option<(IssueHistory, Revision)>,
    key: String,
}

impl HeldIssues {
    /// Write if anything changed. Whether a write was made.
    pub async fn save(&mut self, hub: &dyn Hub) -> Result<bool> {
        let same = self
            .saved
            .as_ref()
            .is_some_and(|(was, _)| *was == self.history);
        if same || (self.saved.is_none() && self.history == IssueHistory::default()) {
            return Ok(false);
        }
        let value = json!(&self.history);
        let revision = match &self.saved {
            Some((_, revision)) => hub.doc_update(&self.key, value, *revision).await?,
            None => hub.doc_create(&self.key, value).await?,
        };
        self.saved = Some((self.history.clone(), revision));
        Ok(true)
    }
}

/// Read the persistent issue history of `repo`.
pub async fn issues_of(hub: &dyn Hub, repo: &str) -> Result<HeldIssues> {
    let key = format!(
        "{ISSUES_PREFIX}{}",
        key_token(repo).map_err(anyhow::Error::msg)?
    );
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(HeldIssues {
            history: IssueHistory::default(),
            saved: None,
            key,
        });
    };
    let history: IssueHistory = serde_json::from_value(doc.value)
        .map_err(|_| wrong(format!("{key}, the issue history, cannot be read")))?;
    Ok(HeldIssues {
        saved: Some((history.clone(), doc.revision)),
        history,
        key,
    })
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Waits {
    /// The run that they are of. Those of an earlier one count for nothing.
    pub run: String,
    /// The cut that is proven, and since when.
    pub cut: String,
    pub since: String,
    /// The landing that closed an issue of this run, or the newest one when a blocker was
    /// closed by hand: the cut is there or later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    pub causes: Vec<Cause>,
    /// How many issues each cause has had, by its key.
    pub filed: BTreeMap<String, u64>,
    pub notes: Vec<Note>,
    /// The issues to comment on. Each stays until the forge adaptor has answered, also once
    /// the run has gone on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<u64>,
    /// The rehearsal on GitHub, once every check held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rehearsal: Option<Rehearsal>,
    /// The workflows that the release waits for once its tag is there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub awaited: Vec<Awaited>,
    /// The files of the release page that were read whole and compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<Compared>,
    /// The head of the tap's pull request whose checks are waited for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tap: Option<TapHead>,
    /// Where each package is to be seen that a check found, for the event of the release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// The event that says that the release is out, so a restart sends the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<Announced>,
    /// The question of this run that was asked of the owner, so a restart sends it under the
    /// same id and withdraws it once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<AskedQuestion>,
    /// Issues that saw a potential blocker event (`issue-opened`, `issue-edited` with P1 title,
    /// or `issue-labelled` with `bug`) whose status could not be ruled out as a non-blocker; if
    /// one is closed before the tag, it is promoted to a closed blocker cause (#4524 point A).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unverified_blockers: BTreeSet<u64>,
}

/// A head of the tap's pull request, and since when its checks are waited for.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TapHead {
    pub head: String,
    pub since: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Link {
    /// The step that found it.
    pub step: String,
    pub name: String,
    pub url: String,
}

/// `evt.release.published`, written before it goes out.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Announced {
    pub event: String,
    pub body: serde_json::Value,
}

/// The question that this run asked, written before its event goes out and after it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AskedQuestion {
    pub id: String,
    pub ask_event: String,
    pub sent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdraw: Option<WithdrawEvent>,
}

/// The withdrawal of a question, written before its event goes out and after it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WithdrawEvent {
    pub event: String,
    pub reason: String,
    pub sent: bool,
}

/// The rehearsal of one cut on GitHub.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Rehearsal {
    pub cut: String,
    /// Its limit counts from here. `None`: from the next look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub flows: Vec<Flow>,
}

/// One workflow of it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Flow {
    pub workflow: String,
    pub state: Stage,
    /// No run up to this one counts. `None`: it was not looked at yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// When the unit started it, written before it does. `None`: it is to be started, unless a
    /// run is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<String>,
    /// The run that counts, with its page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// What GitHub said last, and until when it is asked again, from the first refusal on.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub why: String,
    pub until: String,
}

/// One workflow on the tag of a release: its dry run there, or the one that publishes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Awaited {
    /// `rehearsal` or `workflow`.
    pub step: String,
    pub workflow: String,
    /// Its limit counts from here.
    pub since: String,
    pub passed: bool,
    /// When the unit last asked GitHub to start it or its failed jobs, written before it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<String>,
    /// The run that counts, the last attempt of it that GitHub showed, and its page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default)]
    pub attempt: u64,
    /// `again` came, and no run was taken since. The one above only says which are older. If GitHub
    /// has it no more, the unit can start another.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
    /// Another was asked for in its place, so only a newer one counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// How often the unit had its failed jobs run again, since `again` if there was one.
    #[serde(default)]
    pub reruns: u64,
    /// GitHub refuses what the unit asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refusal>,
    /// The attempt whose failed jobs it asked for last. A later one is their run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerun_of: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Open,
    Passed,
    Failed,
}

/// One thing that is missing, which a change or an answer of the agents mends.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Cause {
    /// `proof:PLATFORM`, `review:COMMIT`, `issue:NUMBER` or `rehearsal:WORKFLOW`.
    pub key: String,
    pub step: String,
    pub what: String,
    /// Of a review: how the request for it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stands: Option<String>,
    /// The issue that asks for it, or that is itself the blocker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// The issue to file, as it was first asked: asking again is then the same write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Asked>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
    /// Of a blocker: the newest landing when it was last seen open. The closing by that one or
    /// by one before it, whenever it is heard of, is no answer to it any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_at: Option<String>,
    /// Of a blocker: the forge said that it was opened, and it was not seen open since. Which
    /// landings came before that is not known.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reopened: bool,
    /// Nothing that an agent does brings it, so the operator is told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub never: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Asked {
    /// The head named in the original review instructions, even on a later retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub key: String,
    pub title: String,
    pub body: String,
}

/// The issue of a cause holds nothing up any more.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Ended {
    pub at: String,
    pub how: How,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    Closed,
    /// It is a blocker no more, by its labels or its title. It can still be open.
    Unlabelled,
    /// It is not in the forge's answer, and no event has said why yet.
    Gone,
    /// Of a review, which has no second issue: its closing was looked into. From then on
    /// only a landing that closed it by the lander's word is a change.
    Settled,
}

/// What no issue asks for, such as a setting that only a person can put right.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Note {
    pub step: String,
    pub reason: String,
    /// What a person has to put right: the cause and what it names, as `evt.release.stopped`
    /// has them. `None`: it goes by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<(String, String)>,
    /// The last look did not come to it, so it is as one before found it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
}

impl Waits {
    /// Whether the dry run of each workflow that the list names now passed on the tag itself. The
    /// one on the branch is in `rehearsal`, and the run's document has one step for both.
    pub fn is_rehearsed_on_tag(&self, r: &Entry) -> bool {
        let passed = |name: &str| {
            let mut own = self.awaited.iter().filter(|f| f.step == REHEARSAL);
            own.any(|f| f.workflow == name && f.passed)
        };
        r.how.workflows().into_iter().all(passed)
    }

    /// Take up another cut. The issues that are open stay asked for, and what a person has to
    /// put right stays until a look finds it gone.
    pub fn take_up(&mut self, cut: &str, now: &str) {
        if self.cut != cut {
            (self.cut, self.since) = (cut.into(), now.into());
            self.notes.retain(|note| note.stop.is_some());
        }
    }
}

/// The document as it was read, for its next write.
pub struct Held {
    pub waits: Waits,
    saved: Option<(Waits, Revision)>,
    key: String,
}

fn key(repo: &str) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}",
        key_token(repo).map_err(anyhow::Error::msg)?
    ))
}

/// What the run waits for. One that has none yet, or an earlier run's, is empty.
pub async fn of(hub: &dyn Hub, run: &Run) -> Result<Held> {
    let key = key(&run.repo)?;
    let saved = match hub.doc_get(&key).await? {
        None => None,
        Some(doc) => {
            // Without it the unit could take a cut that lacks a mend. A new run begins anew.
            let waits: Waits = serde_json::from_value(doc.value)
                .map_err(|_| wrong(format!("{key}, what the run waits for, cannot be read")))?;
            Some((waits, doc.revision))
        }
    };
    let own = saved.as_ref().filter(|(waits, _)| waits.run == run.id);
    let waits = own
        .map(|(waits, _)| waits.clone())
        .unwrap_or_else(|| Waits {
            run: run.id.clone(),
            ..Waits::default()
        });
    Ok(Held { waits, saved, key })
}

/// Take away a document that cannot be read, before a new run. It is of one that is over.
pub async fn clear(hub: &dyn Hub, repo: &str) -> Result<()> {
    doc::clear_unread::<Waits>(hub, &key(repo)?).await
}

/// Where the document of the waits is now, whatever it says: another one after each write.
pub async fn revision(hub: &dyn Hub, repo: &str) -> Result<Option<Revision>> {
    let doc = hub.doc_get(&key(repo)?).await?;
    Ok(doc.map(|doc| doc.revision))
}

/// The saved `evt.release.published` event id of `run_id`, if `doc.release.waits.REPO` can be
/// read and belongs to that run. Hub errors are propagated; an unreadable document yields `None`.
pub async fn published_event(hub: &dyn Hub, repo: &str, run_id: &str) -> Result<Option<String>> {
    let Some(doc) = hub.doc_get(&key(repo)?).await? else {
        return Ok(None);
    };
    let Ok(waits) = serde_json::from_value::<Waits>(doc.value) else {
        return Ok(None);
    };
    if waits.run != run_id {
        return Ok(None);
    }
    Ok(waits.published.map(|a| a.event))
}

impl Held {
    /// Write what has changed, over the revision that was read. Whether anything had.
    pub async fn save(&mut self, hub: &dyn Hub) -> Result<bool> {
        let revision = match &self.saved {
            Some((saved, _)) if *saved == self.waits => return Ok(false),
            Some((_, revision)) => {
                hub.doc_update(&self.key, json!(self.waits), *revision)
                    .await?
            }
            None => hub.doc_create(&self.key, json!(self.waits)).await?,
        };
        self.saved = Some((self.waits.clone(), revision));
        Ok(true)
    }
}
