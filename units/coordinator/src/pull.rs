//! Retain unbound webhook facts by PR, never by commit. The first verified
//! association freezes this document as the initial value for the task row.
//! From then on all changes (including an unbound close) go through the pool.
use crate::{
    Task,
    events::{commit, timestamp},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{Hub, Message, hub::is_repo};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Observation {
    pub repo: String,
    pub number: u64,
    id: String,
    issue: Option<u64>,
    head: Option<String>,
    seq: u64,
    change: Change,
    files: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Change {
    Open { compared: bool, push: Option<u64> },
    Read(bool),
    Labels(Vec<String>),
    Close,
    Edit,
}

impl Observation {
    pub fn read(m: &Message) -> Result<Self> {
        let a = m.env.about.as_ref().context("missing PR identity")?;
        let repo = a
            .repo
            .as_deref()
            .filter(|r| is_repo(r))
            .context("missing repository")?;
        let number = a.pr.filter(|n| *n > 0).context("missing PR")?;
        ensure!(
            m.env.sender == "forge" && a.issue != Some(0) && a.issue != Some(number),
            "invalid PR origin"
        );
        let b = &m.body;
        let head = a.head.clone();
        let known = head.as_deref().is_some_and(commit);
        let mut files = None;
        let change = match b["kind"].as_str() {
            Some("pull-request-opened" | "pull-request-synchronized") => {
                ensure!(
                    known
                        && b.get("mergeable")
                            .is_none_or(|v| v.is_null() || v.is_boolean()),
                    "invalid open"
                );
                let push = if b["kind"] == "pull-request-synchronized" {
                    Some(
                        b["push"]
                            .as_u64()
                            .filter(|n| *n > 0)
                            .context("missing push")?,
                    )
                } else {
                    None
                };
                let compared = match (b.get("files"), b.get("whole")) {
                    (None, None) => false,
                    (Some(paths), Some(whole)) => {
                        let paths: Vec<String> = serde_json::from_value(paths.clone())?;
                        ensure!(paths.iter().all(|p| !p.is_empty()), "invalid file");
                        files = whole
                            .as_bool()
                            .context("invalid comparison")?
                            .then_some(paths);
                        true
                    }
                    _ => bail!("incomplete comparison fields"),
                };
                Change::Open { compared, push }
            }
            Some("pull-request-read") => {
                ensure!(
                    known
                        && matches!(
                            b["bot"].as_str(),
                            Some("clean" | "findings" | "running" | "requested" | "none" | "limit")
                        )
                        && matches!(
                            b["checks"].as_str(),
                            Some("pass" | "fail" | "pending" | "none")
                        )
                        && b["unresolved"].is_u64()
                        && b.get("counts")
                            .is_none_or(|c| c["passed"].is_u64() && c["total"].is_u64()),
                    "invalid PR read"
                );
                Change::Read(b["draft"].as_bool().context("missing draft")?)
            }
            Some("pull-request-labelled") => {
                let labels = b["labels"].as_array().context("missing labels")?;
                let names: Vec<String> = serde_json::from_value(b["names"].clone())?;
                ensure!(
                    timestamp(&b["updated_at"])
                        && labels.len() == names.len()
                        && labels.iter().all(|l| l.as_u64().is_some_and(|n| n > 0)),
                    "invalid PR labels"
                );
                Change::Labels(crate::tier::pr_floors(&names))
            }
            Some("pull-request-closed") if timestamp(&b["closed_at"]) => Change::Close,
            Some("pull-request-merged") => {
                ensure!(
                    known
                        && ["merge_commit", "resulting_main"]
                            .iter()
                            .all(|key| b["merge"][key].as_str().is_some_and(commit)),
                    "invalid PR merge"
                );
                Change::Close
            }
            Some("pull-request-edited") if crate::events::revision(&b["revision"]) => Change::Edit,
            _ => bail!("invalid PR event"),
        };
        Ok(Self {
            id: m.env.id.clone(),
            repo: repo.into(),
            number,
            issue: a.issue,
            head,
            seq: m.place.seq,
            change,
            files,
        })
    }

    // Refusal is permanent. A CAS miss instead leaves the event for redelivery.
    pub async fn stage(&self, hub: &dyn Hub) -> Result<Result<Option<(Task, Pull)>, &'static str>> {
        let key = format!(
            "doc.coordinator.pull.{}.{}",
            hgl_ai_kit::key_token(&self.repo).map_err(anyhow::Error::msg)?,
            self.number
        );
        let doc = hub.doc_get(&key).await?;
        let mut staged: Stage = match &doc {
            Some(d) => crate::evidence::decode(hub, d.value.clone()).await?,
            None => Stage::default(),
        };
        if let Some(issue) = staged.issue {
            if self.issue.is_some_and(|n| n != issue) {
                return Ok(Err("conflicting PR owner"));
            }
        } else {
            if staged.pull.apply(self) && !staged.pull.closed {
                staged.issue = staged.pull.current().issue;
            }
            let value = serde_json::to_value(&staged)?;
            if doc.as_ref().is_none_or(|d| value != d.value) {
                crate::evidence::save(hub, &key, doc.map(|d| d.revision), value).await?;
            }
        }
        Ok(Ok(staged.issue.map(|issue| {
            (
                Task {
                    repo: self.repo.clone(),
                    issue,
                },
                staged.pull,
            )
        })))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Stage {
    issue: Option<u64>,
    pull: Pull,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub(crate) struct Pull {
    pub number: u64,
    pub closed: bool,
    seen: BTreeSet<String>,
    timeline: BTreeMap<u64, Stamp>,
    // Keep the paths separate from the small stamps needed to reconstruct
    // return pushes. A comparison without a retained payload cannot pass.
    files: BTreeMap<u64, Vec<String>>,
    risk_high: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Stamp {
    head: Option<String>,
    issue: Option<u64>,
    change: Change,
}

#[derive(Default)]
pub(crate) struct Current<'a> {
    pub head: Option<&'a String>,
    pub returned_at: u64,
    pub draft: Option<bool>,
    issue: Option<u64>,
    comparison: Option<u64>,
    labels: Option<&'a [String]>,
    pending: BTreeMap<&'a String, u64>,
}

impl Pull {
    pub fn apply(&mut self, o: &Observation) -> bool {
        if self.closed || !self.seen.insert(o.id.clone()) {
            return false;
        }
        self.number = o.number;
        if matches!(o.change, Change::Close) {
            self.closed = true;
            self.files.clear();
            return true;
        }
        if let Change::Labels(names) = &o.change {
            self.risk_high |= crate::tier::has_label(names, "risk-high");
        }
        self.timeline.insert(
            o.seq,
            Stamp {
                head: o.head.clone(),
                issue: o.issue,
                change: o.change.clone(),
            },
        );
        if let Some(paths) = &o.files {
            self.files.insert(o.seq, paths.clone());
        }
        let current = self.current();
        let keep: BTreeSet<_> = current
            .pending
            .into_values()
            .chain(current.comparison)
            .collect();
        self.files.retain(|at, _| keep.contains(at));
        true
    }

    // Reconcile in EVT order even when a skipped push is delivered last.
    // A non-push on a retired SHA is pending until a distinct push proves
    // its return. Keep its latest comparison in case that push is skipped.
    pub fn current(&self) -> Current<'_> {
        let mut c = Current::default();
        let mut retired = BTreeSet::new();
        let mut last_push = 0;
        for (&at, stamp) in &self.timeline {
            let moving = stamp.head.is_some() && stamp.head.as_ref() != c.head;
            let push = match stamp.change {
                Change::Open { push, .. } => push,
                _ => None,
            };
            if let Some(push) = push {
                if push < last_push || (moving && push == last_push) {
                    continue;
                }
                last_push = push;
            }
            if moving {
                let head = stamp.head.as_ref().unwrap();
                let returning = retired.contains(head);
                if returning && push.is_none() {
                    match stamp.change {
                        Change::Open { compared: true, .. } => {
                            c.pending.insert(head, at);
                        }
                        Change::Labels(_) | Change::Edit => {
                            c.comparison = None;
                            c.draft = None;
                            c.labels = None;
                        }
                        _ => (),
                    }
                    continue;
                }
                if let Some(old) = c.head {
                    retired.insert(old);
                    c = Current::default();
                }
                if returning {
                    retired.remove(head);
                    c.returned_at = at;
                }
                c.head = Some(head);
            }
            if matches!(
                stamp.change,
                Change::Open { push: None, .. } | Change::Read(_)
            ) {
                c.issue = c.issue.or(stamp.issue);
            }
            match &stamp.change {
                Change::Open { compared: true, .. } => c.comparison = Some(at),
                Change::Read(draft) => c.draft = Some(*draft),
                Change::Labels(names) => c.labels = Some(names),
                Change::Edit => {
                    c.comparison = None;
                    c.draft = None;
                }
                _ => (),
            }
        }
        c
    }

    pub fn paths(&self, current: &Current<'_>) -> Option<&[String]> {
        self.files.get(&current.comparison?).map(Vec::as_slice)
    }

    pub fn labels(&self, current: &Current<'_>) -> Option<Vec<String>> {
        let mut names = current.labels?.to_vec();
        if self.risk_high && !crate::tier::has_label(&names, "risk-high") {
            names.push("risk-high".into());
        }
        Some(names)
    }
}
