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
use std::collections::BTreeSet;

pub(crate) struct Observation {
    pub repo: String,
    pub number: u64,
    id: String,
    issue: Option<u64>,
    head: Option<String>,
    seq: u64,
    change: Change,
}

enum Comparison {
    Absent,
    Partial,
    Whole(Vec<String>),
}

enum Change {
    Open {
        files: Comparison,
        push: Option<u64>,
    },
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
                let files = match (b.get("files"), b.get("whole")) {
                    (None, None) => Comparison::Absent,
                    (Some(paths), Some(whole)) => {
                        let files: Vec<String> = serde_json::from_value(paths.clone())?;
                        ensure!(files.iter().all(|p| !p.is_empty()), "invalid file");
                        if whole.as_bool().context("invalid comparison")? {
                            Comparison::Whole(files)
                        } else {
                            Comparison::Partial
                        }
                    }
                    _ => bail!("incomplete comparison fields"),
                };
                Change::Open { files, push }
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
                Change::Labels(names)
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
            let fresh = staged.pull.apply(self);
            if fresh
                && matches!(
                    self.change,
                    Change::Open { push: None, .. } | Change::Read(_)
                )
                && self.head == staged.pull.head
                && !staged.pull.closed
            {
                staged.issue = self.issue;
            }
            let value = crate::evidence::encode(hub, &staged).await?;
            match doc {
                None => {
                    hub.doc_create(&key, value).await?;
                }
                Some(d) if value != d.value => {
                    hub.doc_update(&key, value, d.revision).await?;
                }
                _ => (),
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
    pub head: Option<String>,
    pub files: Option<Vec<String>>,
    pub closed: bool,
    pub draft: Option<bool>,
    labels: Option<Vec<String>>,
    pub retired: BTreeSet<String>,
    pub returned_at: u64,
    seen: BTreeSet<String>,
    head_at: u64,
    comparison_at: u64,
    draft_at: u64,
    labels_at: u64,
    push: u64,
    risk_high: bool,
}

impl Pull {
    fn invalidate(&mut self, through: u64) {
        self.files = None;
        self.draft = None;
        // An edit or label without a head may already have arrived from
        // beyond this boundary. Preserve its own cursor through recovery.
        if self.labels_at <= through {
            self.labels = None;
            self.labels_at = through;
        }
        self.comparison_at = self.comparison_at.max(through);
        self.draft_at = self.draft_at.max(through);
    }

    pub fn apply(&mut self, o: &Observation) -> bool {
        if self.closed || !self.seen.insert(o.id.clone()) {
            return false;
        }
        self.number = o.number;
        if matches!(o.change, Change::Close) {
            self.closed = true;
            self.files = None;
            return true;
        }

        let moving = o.head.is_some() && o.head != self.head;
        let push = match o.change {
            Change::Open { push, .. } => push,
            _ => None,
        };
        let metadata = matches!(o.change, Change::Labels(_) | Change::Edit);
        if let Change::Labels(names) = &o.change {
            self.risk_high |= crate::tier::has_label(names, "risk-high");
        }
        if push.is_some_and(|p| p < self.push || (moving && p == self.push))
            || (moving && o.seq <= self.head_at)
        {
            return true;
        }
        if moving {
            let head = o.head.as_ref().unwrap();
            // A distinct later push can return to a SHA. This is a new
            // occurrence, with none of the former Ready or read evidence.
            if self.retired.contains(head) {
                if push.is_none() {
                    if metadata {
                        self.invalidate(o.seq);
                        self.head_at = o.seq;
                    }
                    return true;
                }
                self.retired.remove(head);
                self.returned_at = o.seq;
            } else {
                self.returned_at = 0;
            }
            if let Some(old) = self.head.replace(head.clone()) {
                self.retired.insert(old);
                self.invalidate(self.head_at.max(self.returned_at.saturating_sub(1)));
            }
        }
        if let Some(push) = push {
            self.push = push;
        }
        if o.head.is_some() {
            self.head_at = self.head_at.max(o.seq);
        }
        // Each source has its own cursor. The comparison can be unskipped
        // after a read. A webhook carrying no paths proves nothing about it.
        match &o.change {
            Change::Open { files, .. } if o.seq > self.comparison_at => {
                self.files = match files {
                    Comparison::Absent => return true,
                    Comparison::Partial => None,
                    Comparison::Whole(paths) => Some(paths.clone()),
                };
                self.comparison_at = o.seq;
            }
            Change::Read(draft) if o.seq > self.draft_at => {
                self.draft = Some(*draft);
                self.draft_at = o.seq;
            }
            Change::Labels(names) if o.seq > self.labels_at => {
                self.labels = Some(names.clone());
                self.labels_at = o.seq;
            }
            // The edit fingerprint covers the base. Even at the same SHA
            // only a subsequent comparison can establish what changed.
            Change::Edit => {
                if o.seq > self.comparison_at {
                    self.files = None;
                    self.comparison_at = o.seq;
                }
                if o.seq > self.draft_at {
                    self.draft = None;
                    self.draft_at = o.seq;
                }
            }
            _ => (),
        }
        true
    }

    pub fn labels(&self) -> Option<Vec<String>> {
        let mut names = self.labels.clone()?;
        if self.risk_high && !crate::tier::has_label(&names, "risk-high") {
            names.push("risk-high".into());
        }
        Some(names)
    }
}
