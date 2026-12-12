//! The rule set a binding is asked to apply, and the answer's shape (hgl-ai#1751).
//!
//! The file is the draft's markdown (hgl-ai#1751, comment 56439) until the hub lists the
//! rules (slice 3). A rule starts a line as `**ID. title**`; the ids are what an answer may
//! name.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context as _, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::corpus::cut;

/// A rule-set file is at most this long.
const MAX_RULES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Action {
    Close,
    Answer,
    Review,
    Sendback,
    LandAsk,
    Batch,
    Wake,
}

impl Action {
    /// The first stage deals with the note itself, so no main-controller turn follows.
    pub(super) fn handles(self) -> bool {
        !matches!(self, Action::Batch | Action::Wake)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Verdict {
    Clean,
    Findings,
}

impl Verdict {
    pub(super) fn word(self) -> &'static str {
        match self {
            Verdict::Clean => "clean",
            Verdict::Findings => "findings",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RuleSet {
    pub text: String,
    pub ids: Vec<String>,
    /// The first 16 hex digits of the text's SHA-256: what an answer was given under.
    pub digest: String,
}

static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\*\*([A-Za-z][A-Za-z0-9_-]{0,31})\.\s").expect("regex"));

impl RuleSet {
    pub(super) fn read(path: &Path) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub(super) fn parse(text: &str) -> anyhow::Result<Self> {
        if text.len() > MAX_RULES {
            bail!("a rule set is at most {MAX_RULES} bytes");
        }
        let mut ids: Vec<String> = Vec::new();
        for c in HEADING.captures_iter(text) {
            let id = c[1].to_owned();
            if ids.contains(&id) {
                bail!("rule {id} appears twice");
            }
            ids.push(id);
        }
        if ids.is_empty() {
            bail!("no rule found: a rule starts a line as `**ID. title**`");
        }
        let text = cut(text.trim(), MAX_RULES);
        let digest = hex::encode(&Sha256::digest(text.as_bytes())[..8]);
        Ok(Self { text, ids, digest })
    }
}
