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
    issue: Option<u64>,
    head: Option<String>,
    seq: u64,
    change: Change,
}

enum Change {
    Open {
        files: Option<Vec<String>>,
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
                    (None, None) => None,
                    (Some(paths), Some(whole)) => {
                        let files: Vec<String> = serde_json::from_value(paths.clone())?;
                        ensure!(files.iter().all(|p| !p.is_empty()), "invalid file");
                        whole
                            .as_bool()
                            .context("invalid comparison")?
                            .then_some(files)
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
            Some(d) => serde_json::from_value(d.value.clone())?,
            None => Stage::default(),
        };
        if let Some(issue) = staged.issue {
            if self.issue.is_some_and(|n| n != issue) {
                return Ok(Err("conflicting PR owner"));
            }
        } else {
            staged.pull.apply(self);
            if matches!(
                self.change,
                Change::Open { push: None, .. } | Change::Read(_)
            ) && self.head == staged.pull.head
                && !staged.pull.closed
            {
                staged.issue = self.issue;
            }
            let value = serde_json::to_value(&staged)?;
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
    pub draft: bool,
    pub labels: Option<Vec<String>>,
    pub retired: BTreeSet<String>,
    at: u64,
    comparison_at: u64,
    draft_at: u64,
    labels_at: u64,
    push: u64,
}

impl Pull {
    pub fn apply(&mut self, o: &Observation) -> bool {
        self.number = o.number;
        if self.closed {
            return false;
        }
        match &o.change {
            Change::Close => {
                self.closed = true;
                self.files = None;
                return true;
            }
            Change::Labels(names) => {
                if o.seq > self.labels_at
                    && !o.head.as_ref().is_some_and(|h| self.retired.contains(h))
                {
                    self.labels_at = o.seq;
                    self.labels = Some(names.clone());
                    return true;
                }
                return false;
            }
            Change::Edit => return false,
            _ => (),
        }
        let head = o.head.as_ref().expect("open PR head");
        let moving = self.head.as_ref() != Some(head);
        if (moving && o.seq <= self.at) || self.retired.contains(head) {
            return false;
        }
        if let Change::Open {
            push: Some(push), ..
        } = o.change
        {
            if push < self.push || (push == self.push && self.head.as_ref() != Some(head)) {
                return false;
            }
            self.push = push;
        }
        if moving {
            if let Some(old) = self.head.replace(head.clone()) {
                self.retired.insert(old);
            }
            self.files = None;
        }
        self.at = self.at.max(o.seq);
        // A skipped comparison can be delivered after the read that
        // bound this very head. They prove different facts.
        match &o.change {
            Change::Open { files, .. } if o.seq > self.comparison_at => {
                self.files = files.clone();
                self.comparison_at = o.seq;
            }
            Change::Read(draft) if o.seq > self.draft_at => {
                self.draft = *draft;
                self.draft_at = o.seq;
            }
            _ => return false,
        }
        true
    }
}
