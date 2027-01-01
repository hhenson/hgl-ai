//! `landing-attempt.v6`, `landing-attempt.v7` and `landing-attempt.v9` name the task of each pull
//! request, so the receiver can tell a later turn of another task from one of
//! a member ("Scoped landing marks" in contracts/README.md). The receiver
//! refuses a mark that lacks one of these bounds. Check the same here, before
//! a mark is saved and again when one is recovered.
use super::*;
use crate::{builds, history, queue};
use hgl_ai_kit::hub::EVENTS;
use std::collections::BTreeMap;

pub(super) const SINGLE: u64 = 6;
pub(super) const TRAIN: u64 = 7;
/// A repository train of exactly one member.
pub(super) const ONE: u64 = 9;

/// Which gate a v7 or v9 mark rests on. A waiver has no writer, and the receiver
/// refuses that mode, so no accepted mark has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Repository,
    Units,
}

/// The work behind a gate, each stream with the start of its keys.
const WORK: [(&str, &str); 2] = [
    ("KV_doc_builder", "$KV.doc_builder.build."),
    ("KV_doc_tester", "$KV.doc_tester.run."),
];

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

/// The evidence that v6, v7 and v9 need, each on its own stream. What else a mark
/// may bind is for the receiver alone, which checks it before the push lands.
pub(super) fn check(repo: &str, hub: &[Bound], prs: impl Iterator<Item = u64>) -> Result<()> {
    let token = queue::token(repo)?;
    let mut streams = BTreeMap::new();
    let mut bounds = BTreeMap::new();
    for b in hub {
        ensure!(
            *streams.entry(&b.stream).or_insert(b.created) == b.created,
            "scoped evidence from two creations of {}",
            b.stream
        );
        ensure!(
            bounds
                .insert(b.subject.as_str(), b.stream.as_str())
                .is_none(),
            "repeated scoped bound on {}",
            b.subject
        );
    }
    let need = |stream: &str, subject: &str| -> Result<()> {
        ensure!(
            bounds.get(subject).is_some_and(|found| *found == stream),
            "missing scoped bound on {subject} of {stream}"
        );
        Ok(())
    };
    // The designer's read rests on all three of its kinds or on none. The
    // architect's bar adds the objection alone.
    let read = ["evt.roles.done", "evt.coordinator.decision"]
        .iter()
        .any(|kind| bounds.contains_key(kind));
    let bar = bounds.contains_key("evt.roles.blocked");
    for kind in history::kinds(read, bar) {
        need(EVENTS, kind)?;
    }
    need("KV_doc_rules", "$KV.doc_rules.rules")?;
    need("KV_doc_owner", "$KV.doc_owner.thread.>")?;
    for pr in prs {
        need("KV_doc_forge", &format!("$KV.doc_forge.risk.{token}.{pr}"))?;
    }
    // Only an exact key names the work that the gate rests on.
    for (stream, records) in WORK {
        let mut found = false;
        for (subject, of) in &bounds {
            if let Some(id) = subject.strip_prefix(records) {
                ensure!(
                    *of == stream && builds::valid_id(id),
                    "a scoped work revision without its key"
                );
                found = true;
            }
        }
        ensure!(found, "missing scoped work revision");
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

impl Mode {
    /// The version that names this gate for a train of so many members.
    pub(crate) fn version(self, members: usize) -> u64 {
        match self {
            Self::Repository if members == 1 => ONE,
            Self::Repository | Self::Units => TRAIN,
        }
    }
}

impl Train {
    /// Whether it names the task of each member without a flow decision.
    pub(crate) fn is_scoped(&self) -> bool {
        matches!(self.v, TRAIN | ONE)
    }

    pub(super) fn check_scope(&self) -> Result<()> {
        let land = &self.land;
        let repo = land.repo.as_deref().context("missing scoped repository")?;
        ensure!(
            land.members.iter().all(|m| m.issue.is_some_and(|i| i > 0)),
            "missing scoped task"
        );
        let members = land.members.len();
        let (gate, fits) = match (self.v, land.mode.context("missing gate mode")?) {
            (TRAIN, Mode::Repository) => (false, members >= 2),
            (TRAIN, Mode::Units) => (true, members >= 1),
            (ONE, Mode::Repository) => (false, members == 1),
            _ => anyhow::bail!("the gate mode does not fit the version"),
        };
        ensure!(
            land.gate.is_some() == gate && fits,
            "the gate mode does not fit the train"
        );
        check(repo, &land.evidence.hub, land.members.iter().map(|m| m.pr))
    }
}
