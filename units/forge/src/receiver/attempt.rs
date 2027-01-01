//! What the lander and the receiver say to each other (#2962):
//! `landing-attempt.v1`, v2, v4, v5, v6, v7 and v9, `receiver-question.v1`,
//! `receiver-answer.v1` and `receiver-refusal.v1` and v2. A field that is not known here is ignored, so what the
//! receiver must enforce comes with a new version.
use super::hub::{Bound, Passed};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;
use std::sync::LazyLock;

/// The first line of every mark, before the attempt.
const TITLE: &str = "lander mark";
const VERSION: u64 = 1;

/// What a mark commit states. Without `land` it only fences older pushes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub v: u64,
    /// The receiver's own identity, from its answer to a question.
    pub receiver: String,
    /// Makes every mark new, even with the same parent.
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<Land>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Land {
    pub pr: u64,
    pub base: String,
    pub head: String,
    /// The source branch's newest move as the answer gave it. A return to the
    /// same commit is another visit.
    pub visit: String,
    pub by: By,
    /// What the rules were judged on. There exactly if `by` is the rules: an
    /// override sets evidence aside, never the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    Rules,
    Override,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Issues whose labels the evidence used.
    #[serde(default)]
    pub issues: Vec<u64>,
    /// Digest of the forge's review, thread and label state.
    pub facts: String,
    /// Every document, set of documents and event subject that was read.
    pub hub: Vec<Bound>,
    /// SHA-256 of the landing settings file.
    pub settings: String,
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn nonce(text: &str) -> bool {
    (1..=128).contains(&text.chars().count())
}

/// Extract the nonce before dispatching on version, even on a refusal.
pub(super) fn stated(message: &str, named: impl FnOnce(&str, bool)) -> Result<Value> {
    let body = message
        .strip_prefix(TITLE)
        .and_then(|t| t.strip_prefix("\n\n"))
        .context("the mark states no attempt")?;
    super::unique::check(body.as_bytes()).context("the mark states no valid attempt")?;
    let stated: Value = serde_json::from_str(body).context("the mark states no valid attempt")?;
    if let Some(text) = stated["nonce"].as_str().filter(|n| nonce(n)) {
        named(text, matches!(stated["v"].as_u64(), Some(5..=7 | 9)));
    }
    Ok(stated)
}

impl Attempt {
    /// Read a v1 attempt (single PR or fence).
    pub fn read(message: &str, named: impl FnOnce(&str)) -> Result<Self> {
        Self::from_body(stated(message, |nonce, _| named(nonce))?)
    }

    pub(super) fn from_body(stated: Value) -> Result<Self> {
        ensure!(
            stated["v"].as_u64() == Some(VERSION),
            "the receiver does not know the version of the attempt"
        );
        let attempt: Self =
            serde_json::from_value(stated).context("the mark states no valid attempt")?;
        ensure!(attempt.valid(), "the mark states no valid attempt");
        Ok(attempt)
    }

    fn valid(&self) -> bool {
        hex(&self.receiver, 32) && nonce(&self.nonce) && self.land.as_ref().is_none_or(Land::valid)
    }

    pub fn message(&self) -> Result<String> {
        Ok(format!("{TITLE}\n\n{}\n", serde_json::to_string(self)?))
    }
}

impl Land {
    fn valid(&self) -> bool {
        self.pr > 0
            && hex(&self.base, 40)
            && hex(&self.head, 40)
            && hex(&self.visit, 64)
            && (self.by == By::Rules) == self.evidence.is_some()
            && self.evidence.as_ref().is_none_or(Evidence::valid)
    }

    pub(super) fn issues(&self) -> &[u64] {
        self.evidence.as_ref().map_or(&[], |e| &e.issues)
    }
}

impl Evidence {
    fn valid(&self) -> bool {
        !self.issues.contains(&0)
            && hex(&self.facts, 64)
            && hex(&self.settings, 64)
            && self.hub.iter().all(Bound::valid)
    }
}

/// The pull request and the issues that a question names, or none for the
/// identity alone. `option` gives the value of a push option.
pub(super) fn question(
    name: &str,
    option: impl Fn(&str) -> Option<String>,
) -> Result<Option<(u64, Vec<u64>)>> {
    let id = name.strip_prefix(super::PROBE).unwrap_or_default();
    ensure!(
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "a question's ref ends in its own ID"
    );
    let number = |text: &str| -> Result<u64> {
        ensure!(
            text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'),
            "{text:?} is not a number of the forge"
        );
        Ok(text.parse()?)
    };
    let issues = option("hgl-issues");
    let Some(pr) = option("hgl-pr") else {
        ensure!(issues.is_none(), "a question about issues names its PR");
        return Ok(None);
    };
    let issues = issues.filter(|text| !text.is_empty());
    let issues = issues.map(|text| text.split(',').map(number).collect::<Result<_>>());
    Ok(Some((
        number(&pr)?,
        issues.transpose()?.unwrap_or_default(),
    )))
}

/// The receiver's answer to a question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub receiver: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub pr: u64,
    pub head: String,
    pub visit: String,
    #[serde(
        default,
        deserialize_with = "read_moved",
        skip_serializing_if = "Option::is_none"
    )]
    pub moved: Option<String>,
    pub facts: String,
}

fn read_moved<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    static UTC_SECOND: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]Z$",
        )
        .expect("valid receiver-answer.v1 timestamp pattern")
    });
    let moved = String::deserialize(deserializer)?;
    if !UTC_SECOND.is_match(&moved) {
        return Err(de::Error::custom(
            "expected UTC to the second for source.moved",
        ));
    }
    Ok(Some(moved))
}

/// Why a push that states an attempt was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// Absent if the attempt could not be read, and then `hub` is too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub: Option<Passed>,
}

impl Refusal {
    pub(super) fn of(err: &anyhow::Error) -> Self {
        Self {
            nonce: None,
            reason: format!("{err:#}"),
            hub: err.downcast_ref().cloned(),
        }
    }

    /// As the contract has it, for the attempt `nonce`, if that was read.
    pub(super) fn stated(self, nonce: Option<&String>) -> Self {
        Self {
            nonce: nonce.cloned(),
            hub: self.hub.filter(|_| nonce.is_some()),
            ..self
        }
    }

    /// The same error again, in the process that did not check.
    pub(super) fn again(self) -> Result<()> {
        match self.hub {
            Some(passed) => Err(passed.into()),
            None => bail!("refused: {}", self.reason),
        }
    }
}

#[cfg(test)]
mod tests;
