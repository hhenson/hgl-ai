//! `doc.release.run.<repo>` as the unit reads it. `prepare` writes it, from the start of a run to
//! its end.

use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{
    Hub,
    hub::{Revision, is_head, is_id},
    key_token, read_key_token,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{figures::Approval, list::Names, schema};

pub const PREFIX: &str = "doc.release.run.";
const CONTRACT: &str = "doc.release.run.v1";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Preparing,
    Asked,
    Publishing,
    Published,
    Declined,
    Withdrawn,
    Abandoned,
}

impl State {
    /// One of the four ends.
    pub fn over(self) -> bool {
        !matches!(self, Self::Preparing | Self::Asked | Self::Publishing)
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Asked => "asked",
            Self::Publishing => "publishing",
            Self::Published => "published",
            Self::Declined => "declined",
            Self::Withdrawn => "withdrawn",
            Self::Abandoned => "abandoned",
        }
    }
}

/// The last tag on GitHub when the run started.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Since {
    pub tag: String,
    pub commit: String,
}

/// A landing, by its headline.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Change {
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    pub title: String,
}

/// A number that is never used again.
#[derive(Clone, Debug, Deserialize)]
pub struct Abandoned {
    pub version: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Need {
    pub repo: String,
    pub names: Names,
    pub value: String,
    pub met: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofState {
    Open,
    Passed,
    Failed,
    NotRun,
    Replaced,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Proof {
    pub platform: String,
    pub state: ProofState,
    /// The release build at the cut, and the run of its whole tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// In the place of both: the commit status that the list names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<Integration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Integration {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

impl Proof {
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        self.platform == other.platform
            && self.status == other.status
            && self.integration.is_some() == other.integration.is_some()
    }

    fn valid(&self) -> bool {
        // A build can be in flight before the tester has a run.
        let passed = self.state == ProofState::Passed;
        match (&self.status, &self.integration) {
            (Some(_), Some(_)) => false,
            (Some(_), None) => self.build.is_none() && self.run.is_none(),
            (None, Some(row)) => {
                self.build.is_none() && self.run.is_none() && (!passed || row.run.is_some())
            }
            (None, None) => {
                (self.build.is_some() || self.run.is_none()) && (!passed || self.run.is_some())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Open,
    Done,
    Stopped,
    SetAside,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Step {
    pub name: String,
    pub state: StepState,
    #[serde(rename = "override")]
    pub override_id: Option<String>,
    /// When it came to this state.
    pub at: Option<String>,
    pub tries: Option<u64>,
    pub until: Option<String>,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Withdrawn {
    pub at: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub version: String,
    pub commit: String,
    pub stored_at: String,
    pub withdrawn: Option<Withdrawn>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Yes,
    NotNow,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Answer {
    pub id: String,
    pub choice: Choice,
    pub at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Stop {
    pub step: String,
    pub reason: String,
    pub command: Option<String>,
    pub at: String,
    /// Its own, which the event of it has. `None`: it is from before.
    pub id: Option<String>,
}

/// The parts of a run that this version of the unit reads.
#[derive(Clone, Debug, Deserialize)]
pub struct Run {
    pub repo: String,
    pub id: String,
    pub state: State,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub reason: Option<String>,
    pub version: Option<String>,
    pub commit: Option<String>,
    pub since: Option<Since>,
    #[serde(default)]
    pub changes: Vec<Change>,
    pub issue: Option<u64>,
    pub note: Option<String>,
    /// `None`: not read from the cut yet.
    pub needs: Option<Vec<Need>>,
    #[serde(default)]
    pub proofs: Vec<Proof>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub missing: Vec<String>,
    #[serde(rename = "override")]
    pub override_id: Option<String>,
    pub question: Option<Question>,
    pub answer: Option<Answer>,
    pub approval: Option<Approval>,
    pub stop: Option<Stop>,
    #[serde(default)]
    pub abandoned: Vec<Abandoned>,
}

impl Run {
    /// Read a document's value by its contract. An error quotes none of it.
    pub fn read(value: Value) -> Result<Self> {
        ensure!(
            schema::accepts(CONTRACT, &value),
            "it does not match {CONTRACT}"
        );
        let run: Self =
            serde_json::from_value(value).with_context(|| format!("it is not a {CONTRACT}"))?;
        ensure!(
            run.override_id.is_none() == run.missing.is_empty(),
            "missing and override disagree"
        );
        if run.state == State::Abandoned {
            ensure!(
                run.abandoned
                    .iter()
                    .any(|n| Some(&n.version) == run.version.as_ref()),
                "the abandoned version is not listed"
            );
        }
        if let Some(answer) = &run.answer {
            ensure!(run.question.is_some(), "the answer has no question");
            ensure!(
                !matches!(run.state, State::Publishing | State::Published)
                    || answer.choice == Choice::Yes,
                "the answer is not yes"
            );
        }
        for step in &run.steps {
            if step.state == StepState::SetAside {
                ensure!(
                    step.override_id.is_some(),
                    "a step was set aside without an override"
                );
                ensure!(
                    step.name.starts_with("check-")
                        || (run.override_id.is_some()
                            && matches!(
                                step.name.as_str(),
                                "proof" | "reviews" | "blockers" | "rehearsal" | "sync"
                            )),
                    "a step cannot be set aside here"
                );
            }
        }
        ensure!(
            run.proofs.iter().all(Proof::valid),
            "a proof has inconsistent evidence"
        );
        Ok(run)
    }

    pub fn step(&self, name: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.name == name)
    }

    /// Whether the step holds nothing up any more.
    pub fn done(&self, name: &str) -> bool {
        self.step(name)
            .is_some_and(|s| matches!(s.state, StepState::Done | StepState::SetAside))
    }
}

/// Whether a raw run document explicitly names another repository than `repo`.
pub fn is_foreign(repo: &str, value: &Value) -> bool {
    value["repo"].as_str().is_some_and(|of| of != repo)
}

/// The state of the `forge-tag` step in a run document of `repo`, if it has begun.
/// A document naming another repository says nothing of `repo`.
pub fn forge_tag_step<'a>(repo: &str, value: &'a Value) -> Option<&'a str> {
    if is_foreign(repo, value) {
        return None;
    }
    let steps = value["steps"].as_array()?;
    let step = steps.iter().find(|s| s["name"] == "forge-tag")?;
    Some(step["state"].as_str().unwrap_or_default())
}

/// Whether the run document of `repo` already records `forge-tag` as `done` (so the release is
/// already out on the forge and cannot be withdrawn or abandoned).
pub fn is_tagged_on_forge(repo: &str, value: &Value) -> bool {
    forge_tag_step(repo, value) == Some("done")
}

/// Whether the tag of the run can be there, by its document as it is, also where that cannot be
/// read. Such a run is abandoned and not withdrawn.
///
/// A readable run in `publishing` without a `tag` step has not attempted tagging yet, so it can
/// still be withdrawn.
pub fn may_have_tag(value: &Value) -> bool {
    let mut steps = value["steps"].as_array().into_iter().flatten();
    if steps.any(|step| step["name"] == "tag") {
        return true;
    }
    value["state"] == "publishing" && Run::read(value.clone()).is_err()
}

/// The command that ends a run whose document cannot be read, or that cannot be withdrawn.
pub fn way_past(repo: &str, value: &Value) -> String {
    if !may_have_tag(value) {
        return format!("hgl-ai release withdraw {repo}");
    }
    let version = version_of(value).unwrap_or("VERSION");
    format!("hgl-ai release abandon {repo} {version}")
}

/// The version of a run, by its document as it is, where a request can name it.
pub fn version_of(value: &Value) -> Option<&str> {
    value["version"].as_str().filter(|version| {
        let asked = json!({ "action": "abandon", "repo": "any", "version": version });
        schema::accepts("req.release.run.v1", &asked)
    })
}

/// The cut of a run, by its document as it is, where it is a valid commit hash.
pub fn commit_of(value: &Value) -> Option<&str> {
    value["commit"].as_str().filter(|commit| is_head(commit))
}

/// What a request names a run by that has no id to be named by, before the revision.
const UNREAD: &str = "unread-";

/// The id of a run, by its document as it is, where a request can name it. One that looks like
/// a revision is not taken: such a name is always the revision's, so it is no other run's.
pub fn id_of(value: &Value) -> Option<&str> {
    let id = value["id"].as_str();
    id.filter(|id| is_id(id) && !id.starts_with(UNREAD))
}

/// What a request names the run by, so that it acts on no other: its id. Where that cannot be
/// read it is the revision of its document, which rises with each write.
pub fn handle(doc: &Doc) -> String {
    match id_of(&doc.value) {
        Some(id) => id.to_owned(),
        None => format!("{UNREAD}{}", doc.revision),
    }
}

/// The name of the run's document.
pub fn key(repo: &str) -> Result<String> {
    let key = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{PREFIX}{key}"))
}

/// A run's document: as it is, at its revision, and as it reads.
pub struct Doc {
    pub value: Value,
    pub revision: Revision,
    pub run: Result<Run>,
}

/// The run of `repo`: `None`, there was none yet.
pub async fn of(hub: &dyn Hub, repo: &str) -> Result<Option<Doc>> {
    let Some(doc) = hub.doc_get(&key(repo)?).await? else {
        return Ok(None);
    };
    let run = Run::read(doc.value.clone()).and_then(|run| {
        ensure!(run.repo == repo, "it names another repository");
        Ok(run)
    });
    Ok(Some(Doc {
        value: doc.value,
        revision: doc.revision,
        run,
    }))
}

/// The repositories that have a run. A key that names none is given as it is.
pub async fn repos(hub: &dyn Hub) -> Result<Vec<Result<String, String>>> {
    let keys = hub.doc_keys(PREFIX).await?;
    let repo = |key: String| read_key_token(&key[PREFIX.len()..]).map_err(|_| key);
    Ok(keys.into_iter().map(repo).collect())
}
