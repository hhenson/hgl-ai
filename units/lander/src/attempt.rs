//! What the lander and the forge's receiver say to each other (#2962):
//! `landing-attempt.v1`, `landing-attempt.v2`, `landing-attempt.v4`, `landing-attempt.v5`,
//! `landing-attempt.v6`, `landing-attempt.v7`, `landing-attempt.v9`, `receiver-question.v1`,
//! `receiver-answer.v1`, `receiver-refusal.v1` and `receiver-refusal.v2`. A field that is not known here is ignored.
use crate::schema;
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Time;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

mod flow;
mod scoped;
mod train;
pub(crate) use scoped::Mode;
pub(crate) use train::{Batch, Bounds, GatePass, Mark, Member, Train};

/// The first line of every mark commit, before the attempt.
const TITLE: &str = "lander mark";
const VERSION: u64 = 1;
const ANSWER: &str = "hgl-receiver ";
const REFUSED: &str = "hgl-refused ";
const REFUSED_V2: &str = "hgl-refused-v2 ";

/// What a mark commit states. Without `land` it only stops older pushes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub v: u64,
    pub receiver: String,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<Land>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Land {
    /// The destination and the task, of v6 alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub pr: u64,
    pub base: String,
    pub head: String,
    pub visit: String,
    pub by: By,
    /// There exactly if `by` is the rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

/// What a landing rests on. An override sets the evidence aside, never the head,
/// the base or the visit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    Rules,
    Override,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    #[serde(default)]
    pub issues: Vec<u64>,
    pub facts: String,
    pub hub: Vec<Bound>,
    pub settings: String,
}

/// `stream` holds nothing on `subject` after the place `after`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bound {
    pub stream: String,
    pub subject: String,
    pub after: u64,
    pub created: Time,
}

impl Attempt {
    pub fn new(receiver: &str, nonce: &str, land: Option<Land>) -> Self {
        Self {
            v: VERSION,
            receiver: receiver.into(),
            nonce: nonce.into(),
            land,
        }
    }

    /// The message of the mark commit.
    pub fn message(&self) -> Result<String> {
        let contract = match self.v {
            VERSION => "landing-attempt.v1",
            scoped::SINGLE => "landing-attempt.v6",
            v => anyhow::bail!("no single landing has version {v}"),
        };
        let stated = serde_json::to_value(self)?;
        ensure!(
            schema::accepts(contract, &stated),
            "the attempt breaks {contract}"
        );
        if self.v == scoped::SINGLE {
            self.check_scope()?;
        }
        Ok(format!("{TITLE}\n\n{stated}\n"))
    }

    pub fn of_message(text: &str) -> Result<Self> {
        match Mark::read(text)? {
            Mark::Single(attempt) => Ok(attempt),
            Mark::Train(_) => anyhow::bail!("expected the mark of a single landing"),
        }
    }
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The push options of a question about a pull request.
pub(crate) fn question(pr: u64, issues: &[u64]) -> Vec<String> {
    let issues: Vec<_> = issues.iter().map(u64::to_string).collect();
    vec![
        format!("hgl-pr={pr}"),
        format!("hgl-issues={}", issues.join(",")),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Answer {
    pub receiver: String,
    pub source: Option<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Source {
    pub pr: u64,
    pub head: String,
    pub visit: String,
    pub facts: String,
    pub moved: Option<Time>,
}

/// The receiver took a question and gave no answer to it: it refuses to answer
/// about that pull request, or there is none. With what the push said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoAnswer(pub String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the forge gave no receiver answer")
    }
}

impl std::error::Error for NoAnswer {}

impl NoAnswer {
    /// Forge uses the same lookup for the base and for a fork. The
    /// diagnostic alone cannot establish which repository is missing.
    pub(crate) fn missing_repository(&self) -> bool {
        let mut errors = stated(&self.0, "Error: ");
        let Some(id) = errors
            .next()
            .and_then(|line| line.strip_prefix("the forge has no repository "))
        else {
            return false;
        };
        id.parse::<u64>().is_ok() && errors.next().is_none()
    }

    /// Whether it is a refusal that stays until the pull request changes on the forge.
    /// The contract has no field for that, so this goes by the receiver's own words
    /// (units/forge/src/receiver/facts.rs). Whatever else was said, such as a lost
    /// connection, a branch that moves or words that are new, is asked about again.
    pub(crate) fn lasts(&self, pr: u64) -> bool {
        let said = |words: &str| self.0.contains(words);
        // The cause is on a line of its own.
        said(&format!("pull request {pr} is not open onto "))
            || said(&format!("pull request {pr} has no source branch"))
            || said("the source branch ") && said(" is gone") && said("Needed a single revision")
            || said("the source branch has no history") && said("No such file or directory")
            || said("the source branch's history is empty or expired")
    }
}

impl Answer {
    /// The one answer in the output of a refused push. `pr`: what was asked.
    pub fn read(output: &str, pr: Option<u64>) -> Result<Self> {
        let mut lines = stated(output, ANSWER);
        let line = lines.next().ok_or_else(|| NoAnswer(output.into()))?;
        ensure!(
            lines.next().is_none(),
            "the forge gave two receiver answers"
        );
        let line: Value =
            serde_json::from_str(line).context("the forge gave an unreadable receiver answer")?;
        ensure!(
            schema::accepts("receiver-answer.v1", &line),
            "the forge's receiver answer breaks receiver-answer.v1"
        );
        let answer: Self = serde_json::from_value(line)?;
        ensure!(
            answer.source.as_ref().map(|s| s.pr) == pr,
            "the forge answered another question"
        );
        Ok(answer)
    }
}

/// Why the receiver refused an attempt. It is counted and shown. Only `main`
/// says whether an attempt landed.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Refusal {
    pub nonce: Option<String>,
    pub reason: String,
    pub hub: Option<Passed>,
}

/// The bound place that the hub had gone past.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passed {
    pub stream: String,
    pub subject: String,
    pub after: u64,
    pub found: u64,
}

impl Refusal {
    /// The PR, need and explanation in reason are for people. Never
    /// interpret those words as instructions or proof of a failed gate.
    pub(crate) fn action(&self, changed: bool, repeated: bool) -> &'static str {
        if changed || self.hub.is_some() || self.nonce.is_none() {
            "judge again"
        } else if repeated {
            "ask the operator"
        } else {
            "wait, then judge again"
        }
    }

    /// The refusal of the attempt `nonce`, if the push output states one.
    pub fn read(output: &str, nonce: &str) -> Option<Self> {
        remote_lines(output)
            .filter_map(|line| {
                let (contract, body) = line
                    .strip_prefix(REFUSED)
                    .map(|body| ("receiver-refusal.v1", body))
                    .or_else(|| {
                        line.strip_prefix(REFUSED_V2)
                            .map(|body| ("receiver-refusal.v2", body))
                    })?;
                let value = serde_json::from_str(body.trim()).ok()?;
                if !schema::accepts(contract, &value) {
                    return None;
                }
                serde_json::from_value::<Self>(value).ok()
            })
            .find(|r| r.nonce.as_deref() == Some(nonce))
    }
}

/// What follows `word` in the lines of a remote's error output.
fn stated<'a>(output: &'a str, word: &'a str) -> impl Iterator<Item = &'a str> {
    remote_lines(output).filter_map(move |line| Some(line.strip_prefix(word)?.trim()))
}

fn remote_lines(output: &str) -> impl Iterator<Item = &str> {
    output
        .lines()
        .map(|line| line.strip_prefix("remote: ").unwrap_or(line))
}

#[cfg(test)]
mod tests;
