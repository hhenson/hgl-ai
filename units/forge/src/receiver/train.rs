//! Decode a mark by its version. A train has one set of hub bounds and a
//! separate source, visit and Forge digest for each link in the Git chain.
use super::{Attempt, Land, Update, attempt, git, hub::Bound, parents};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(super) struct Mark {
    pub receiver: String,
    pub land: Option<Landing>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Landing {
    Single(Land),
    Train(Train),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Train {
    base: String,
    tip: String,
    tree: String,
    members: Vec<Member>,
    evidence: Bounds,
}

#[derive(Serialize, Deserialize)]
struct Member {
    pr: u64,
    head: String,
    visit: String,
    merge: String,
    issues: Vec<u64>,
    facts: String,
}

#[derive(Serialize, Deserialize)]
struct Bounds {
    settings: String,
    hub: Vec<Bound>,
}

/// The same check under the source lock for either version.
pub(super) struct Input<'a> {
    pub pr: u64,
    pub head: &'a str,
    pub visit: &'a str,
    pub issues: &'a [u64],
    pub facts: Option<&'a str>,
}

impl Mark {
    pub fn read(message: &str, named: impl FnOnce(&str)) -> Result<Self> {
        let body = attempt::stated(message, named)?;
        if body["v"].as_u64() != Some(2) {
            let single = Attempt::from_body(body)?;
            return Ok(Self {
                receiver: single.receiver,
                land: single.land.map(Landing::Single),
            });
        }
        // In particular, v2 always states a rules landing and never a fence.
        ensure!(
            crate::schema::accepts("landing-attempt.v2", &body),
            "the mark states no valid attempt"
        );
        #[derive(Deserialize)]
        struct Stated {
            receiver: String,
            land: Train,
        }
        let Stated { receiver, land } = serde_json::from_value(body)?;
        let mut prs = BTreeSet::new();
        ensure!(
            land.members.len() >= 2 && land.members.iter().all(|m| prs.insert(m.pr)),
            "a train needs at least two distinct pull requests and no repeats"
        );
        ensure!(
            land.members.last().is_some_and(|m| m.merge == land.tip),
            "the last merge is not the train tip"
        );
        super::hub::train_bounds(&land.evidence.hub)?;
        Ok(Self {
            receiver,
            land: Some(Landing::Train(land)),
        })
    }
}

impl Landing {
    pub fn inputs(&self) -> Vec<Input<'_>> {
        match self {
            Self::Single(l) => vec![Input {
                pr: l.pr,
                head: &l.head,
                visit: &l.visit,
                issues: l.issues(),
                facts: l.evidence.as_ref().map(|e| e.facts.as_str()),
            }],
            Self::Train(t) => t
                .members
                .iter()
                .map(|m| Input {
                    pr: m.pr,
                    head: &m.head,
                    visit: &m.visit,
                    issues: &m.issues,
                    facts: Some(&m.facts),
                })
                .collect(),
        }
    }

    pub fn evidence(&self) -> Option<(&str, &[Bound])> {
        match self {
            Self::Single(l) => l
                .evidence
                .as_ref()
                .map(|e| (e.settings.as_str(), e.hub.as_slice())),
            Self::Train(t) => Some((&t.evidence.settings, &t.evidence.hub)),
        }
    }

    pub fn verify(&self, main: &Update) -> Result<()> {
        let base = match self {
            Self::Single(l) => &l.base,
            Self::Train(t) => &t.base,
        };
        ensure!(main.old == *base, "main is not at the attempt's base");
        match self {
            Self::Single(l) => {
                ensure!(
                    parents(&main.new)? == [l.base.as_str(), l.head.as_str()],
                    "the merge does not join the attempt's base and head"
                );
            }
            Self::Train(t) => {
                ensure!(main.new == t.tip, "main must move to the train tip");
                let mut previous = t.base.as_str();
                for m in &t.members {
                    let tree = m
                        .verify(previous)
                        .with_context(|| format!("merge of #{}", m.pr))?;
                    if m.merge == t.tip {
                        ensure!(tree == t.tree, "the tip differs from the gated tree");
                    }
                    previous = &m.merge;
                }
            }
        }
        Ok(())
    }
}

impl Member {
    /// Reproduce the clean tree with the first parent's attributes, as checks
    /// does for a batch. Keep the hook's object quarantine visible.
    fn verify(&self, previous: &str) -> Result<String> {
        let commit = git(&[
            "--no-replace-objects",
            "show",
            "--no-patch",
            "--no-notes",
            "--format=%H%x00%P%x00%T%x00%s",
            &self.merge,
            "--",
        ])?;
        let mut fields = commit
            .strip_suffix('\n')
            .context("unreadable merge")?
            .splitn(4, '\0');
        let parents = format!("{previous} {}", self.head);
        ensure!(
            fields.next() == Some(self.merge.as_str()) && fields.next() == Some(&parents),
            "wrong merge parents"
        );
        let tree = fields.next().context("missing tree")?;
        let subject = format!("Batch: merge #{} at {}", self.pr, self.head);
        ensure!(fields.next() == Some(&subject), "wrong merge subject");
        let clean = git(&[
            "--no-replace-objects",
            &format!("--attr-source={previous}"),
            "merge-tree",
            "--write-tree",
            "--no-messages",
            previous,
            &self.head,
        ])
        .context("cannot prove a clean merge")?;
        ensure!(clean.trim_end() == tree, "not the clean merge tree");
        Ok(tree.to_owned())
    }
}
