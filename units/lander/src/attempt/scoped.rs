//! `landing-attempt.v6` and `landing-attempt.v7` name the task of each pull
//! request, so the receiver can tell a later turn of another task from one of
//! a member ("Scoped landing marks" in contracts/README.md). The receiver
//! refuses a mark that lacks one of these bounds. Check the same here, before
//! a mark is saved and again when one is recovered.
use super::*;
use crate::{builds, history, queue};
use hgl_ai_kit::hub::EVENTS;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const SINGLE: u64 = 6;
pub(super) const TRAIN: u64 = 7;

/// Which gate a v7 mark rests on. A waiver has no writer, and the receiver
/// refuses that mode, so no accepted mark has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Repository,
    Units,
}

/// The grants of the receiver (contracts/receiver/hub.toml).
const STREAMS: &[&str] = include!(concat!(env!("OUT_DIR"), "/streams.rs"));
const WORK: [&str; 2] = ["$KV.doc_builder.build.", "$KV.doc_tester.run."];

/// Whether the receiver takes a bound on this subject of this stream. It is
/// `validate_bounds` of `units/forge` for one bound, until the kit has it (#7152).
fn fits(b: &Bound) -> bool {
    if !STREAMS.contains(&b.stream.as_str()) {
        return false;
    }
    let mut tokens = b.subject.split('.').peekable();
    while let Some(token) = tokens.next() {
        let wild = token == "*" || token == ">" && tokens.peek().is_none();
        if token.is_empty()
            || token.contains(char::is_whitespace)
            || !wild && token.contains(['*', '>', '\0'])
        {
            return false;
        }
    }
    if b.stream == EVENTS {
        return b.subject.starts_with("evt.")
            && !b.subject.starts_with("evt.receiver.")
            && !b.subject.contains(['*', '>']);
    }
    let bucket = b.stream.strip_prefix("KV_doc_");
    bucket.is_some_and(|bucket| {
        bucket != "receiver" && b.subject.starts_with(&format!("$KV.doc_{bucket}."))
    })
}

/// The receiver refuses a train that names the scope of a single landing, and
/// a member of another repository. The typed mark has no place for either.
pub(super) fn check_names(land: &Value) -> Result<()> {
    ensure!(
        land.get("pr").is_none() && land.get("issue").is_none(),
        "ambiguous train scope"
    );
    let repo = land["repo"].as_str().context("missing scoped repository")?;
    let members = land["members"].as_array().context("missing members")?;
    ensure!(
        members.iter().all(|m| {
            m.get("repo")
                .is_none_or(|r| r.as_str().is_some_and(|r| r.eq_ignore_ascii_case(repo)))
        }),
        "conflicting member repository"
    );
    Ok(())
}

pub(super) fn check(repo: &str, hub: &[Bound], prs: impl Iterator<Item = u64>) -> Result<()> {
    let token = queue::token(repo)?;
    let mut streams = BTreeMap::new();
    let mut subjects = BTreeSet::new();
    for b in hub {
        ensure!(fits(b), "a scoped bound on {} of {}", b.subject, b.stream);
        ensure!(
            *streams.entry(&b.stream).or_insert(b.created) == b.created,
            "scoped evidence from two creations of {}",
            b.stream
        );
        ensure!(
            subjects.insert(b.subject.as_str()),
            "repeated scoped bound on {}",
            b.subject
        );
    }
    let need = |subject: &str| -> Result<()> {
        ensure!(
            subjects.contains(subject),
            "missing scoped bound on {subject}"
        );
        Ok(())
    };
    for kind in history::kinds(false, false) {
        need(kind)?;
    }
    need("$KV.doc_rules.rules")?;
    need("$KV.doc_owner.thread.>")?;
    for pr in prs {
        need(&format!("$KV.doc_forge.risk.{token}.{pr}"))?;
    }
    // The designer's read rests on all three or on none.
    if subjects.contains("evt.roles.done") || subjects.contains("evt.coordinator.decision") {
        for kind in history::kinds(true, false) {
            need(kind)?;
        }
    }
    // Only an exact key names the work that the gate rests on.
    for records in WORK {
        let mut ids = subjects.iter().filter_map(|s| s.strip_prefix(records));
        let first = ids.next().context("missing scoped work revision")?;
        ensure!(
            builds::valid_id(first) && ids.all(builds::valid_id),
            "a scoped work revision without its key"
        );
    }
    Ok(())
}

impl Land {
    /// Only v6 names its destination.
    pub(crate) fn is_of(&self, repo: &str) -> bool {
        self.repo
            .as_deref()
            .is_none_or(|named| named.eq_ignore_ascii_case(repo))
    }
}

impl Attempt {
    /// A landing by the rules of one pull request, judged for `task`.
    pub(crate) fn scoped(receiver: &str, nonce: &str, land: Land, repo: &str, task: u64) -> Self {
        Self {
            v: SINGLE,
            land: Some(Land {
                repo: Some(repo.into()),
                issue: Some(task),
                ..land
            }),
            ..Self::new(receiver, nonce, None)
        }
    }

    pub(super) fn check_scope(&self) -> Result<()> {
        let land = self.land.as_ref().context("a scoped mark lands nothing")?;
        let repo = land.repo.as_deref().context("missing scoped repository")?;
        ensure!(
            land.by == By::Rules && land.issue.is_some_and(|task| task > 0),
            "missing scoped task"
        );
        let evidence = land.evidence.as_ref().context("missing scoped evidence")?;
        check(repo, &evidence.hub, std::iter::once(land.pr))
    }
}

impl Train {
    pub(super) fn check_scope(&self) -> Result<()> {
        let land = &self.land;
        let repo = land.repo.as_deref().context("missing scoped repository")?;
        ensure!(
            land.members.iter().all(|m| m.issue.is_some_and(|i| i > 0)),
            "missing scoped task"
        );
        let (gate, fewest) = match land.mode.context("missing gate mode")? {
            Mode::Repository => (false, 2),
            Mode::Units => (true, 1),
        };
        ensure!(
            land.gate.is_some() == gate && land.members.len() >= fewest,
            "the gate mode does not fit the train"
        );
        check(repo, &land.evidence.hub, land.members.iter().map(|m| m.pr))
    }
}
