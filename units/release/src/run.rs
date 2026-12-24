//! `doc.release.run.<repo>` as the unit reads it. The pieces that prepare and publish
//! write it (hgl-ai#4351 and after).

use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{Hub, key_token, read_key_token};
use serde::Deserialize;
use serde_json::Value;

use crate::{list::Names, schema};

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

#[derive(Clone, Debug, Deserialize)]
pub struct Need {
    pub repo: String,
    pub names: Names,
    pub value: String,
    pub met: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProofState {
    Open,
    Passed,
    Failed,
    NotRun,
    Replaced,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Proof {
    pub platform: String,
    pub state: ProofState,
    pub build: Option<String>,
    pub run: Option<String>,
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
    pub tries: Option<u64>,
    pub until: Option<String>,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Withdrawn {
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Question {
    pub id: String,
    pub withdrawn: Option<Withdrawn>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Stop {
    pub step: String,
    pub reason: String,
    pub command: Option<String>,
    pub at: String,
}

/// The parts of a run that `status` shows.
#[derive(Clone, Debug, Deserialize)]
pub struct Run {
    pub repo: String,
    pub state: State,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub reason: Option<String>,
    pub version: Option<String>,
    pub commit: Option<String>,
    pub issue: Option<u64>,
    #[serde(default)]
    pub needs: Vec<Need>,
    #[serde(default)]
    pub proofs: Vec<Proof>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub missing: Vec<String>,
    pub question: Option<Question>,
    pub stop: Option<Stop>,
}

impl Run {
    /// Read a document's value by its contract. An error quotes none of it.
    pub fn read(value: Value) -> Result<Self> {
        ensure!(
            schema::accepts(CONTRACT, &value),
            "it does not match {CONTRACT}"
        );
        serde_json::from_value(value).with_context(|| format!("it is not a {CONTRACT}"))
    }

    pub fn step(&self, name: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.name == name)
    }
}

/// The run of `repo`, with the document as it is: `None`, there was none yet.
pub async fn of(hub: &dyn Hub, repo: &str) -> Result<Option<(Value, Result<Run>)>> {
    let key = key_token(repo).map_err(anyhow::Error::msg)?;
    let Some(doc) = hub.doc_get(&format!("{PREFIX}{key}")).await? else {
        return Ok(None);
    };
    let run = Run::read(doc.value.clone()).and_then(|run| {
        ensure!(run.repo == repo, "it names another repository");
        Ok(run)
    });
    Ok(Some((doc.value, run)))
}

/// The repositories that have a run. A key that names none is given as it is.
pub async fn repos(hub: &dyn Hub) -> Result<Vec<Result<String, String>>> {
    let keys = hub.doc_keys(PREFIX).await?;
    let repo = |key: String| read_key_token(&key[PREFIX.len()..]).map_err(|_| key);
    Ok(keys.into_iter().map(repo).collect())
}
