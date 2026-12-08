//! Intake event and item types returned by [`super::FleetReads::changed_since`]
//! (`docs/design.md` §13, hgl-ai#949). `crate::intake` re-exports these.

use chrono::{DateTime, Utc};

use super::RateLimit;

#[derive(Clone, Copy)]
pub enum ItemKind {
    Issue,
    Pr,
}

/// An opening of an item: its creation, or a reopening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The forge's stable id of the opening, unique across items.
    pub id: String,
    pub at: DateTime<Utc>,
}

/// An open issue or pull request as intake reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub created: Event,
    /// The latest reopening, if any.
    pub reopened: Option<Event>,
    pub number: u64,
    pub title: String,
    pub updated_at: DateTime<Utc>,
    pub labels: Vec<String>,
    pub assigned: bool,
    pub review_requested: bool,
    pub author: Option<String>,
    pub cross_repository: bool,
    pub head_branch: Option<String>,
}

pub struct Item {
    pub repo: String,
    pub kind: ItemKind,
    pub node: Node,
}

pub struct Reading {
    pub rate: RateLimit,
    /// No complete scan when the allowance ran low mid-pagination.
    pub items: Option<Vec<Item>>,
}

/// Open issue without a Forge assignee. The inventory includes unlabelled work.
#[derive(Debug, PartialEq, Eq)]
pub struct UnassignedIssue {
    pub number: u64,
    pub labels: Vec<String>,
}

pub trait Inventory {
    fn unassigned(
        &self,
        repo: &str,
    ) -> impl Future<Output = crate::Result<Vec<UnassignedIssue>>> + Send;
    fn pending_dependencies(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = crate::Result<Vec<super::IssueRef>>> + Send;
}

fn unassigned_rows(rows: Vec<serde_json::Value>) -> crate::Result<Vec<UnassignedIssue>> {
    let mut issues = Vec::new();
    for row in rows {
        if !row["pull_request"].is_null() || !row["assignee"].is_null() {
            continue;
        }
        match &row["assignees"] {
            serde_json::Value::Null => (),
            serde_json::Value::Array(a) if !a.is_empty() => continue,
            serde_json::Value::Array(_) => (),
            _ => return Err(crate::invalid("invalid issue assignees")),
        }
        let number = row["number"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| crate::invalid("missing issue number"))?;
        if row["state"] != "open" {
            return Err(crate::invalid("unexpected issue state"));
        }
        let labels = match &row["labels"] {
            serde_json::Value::Null => Vec::new(),
            serde_json::Value::Array(a) => a
                .iter()
                .map(|l| {
                    l["name"]
                        .as_str()
                        .map(String::from)
                        .ok_or_else(|| crate::invalid("invalid issue label"))
                })
                .collect::<crate::Result<_>>()?,
            _ => return Err(crate::invalid("invalid issue labels")),
        };
        issues.push(UnassignedIssue { number, labels });
    }
    issues.sort_by_key(|i| i.number);
    Ok(issues)
}

fn dependencies(rows: Vec<serde_json::Value>) -> crate::Result<Vec<super::IssueRef>> {
    let mut pending = Vec::new();
    for row in rows {
        if row["state"] == "closed" {
            continue;
        }
        let bad = || crate::invalid("invalid issue dependency");
        if row["state"] != "open" {
            return Err(bad());
        }
        let full = row
            .pointer("/repository/full_name")
            .and_then(|v| v.as_str())
            .or_else(|| {
                row["repository_url"]
                    .as_str()?
                    .rsplit_once("/repos/")
                    .map(|(_, full)| full)
            })
            .ok_or_else(bad)?;
        let (owner, repo) = full.split_once('/').ok_or_else(bad)?;
        for part in [owner, repo] {
            hgl_ai_proto::build::check_repo(part).map_err(|_| bad())?;
        }
        let number = row["number"].as_u64().filter(|n| *n > 0).ok_or_else(bad)?;
        pending.push(super::IssueRef::new(full, number));
    }
    pending.sort();
    pending.dedup();
    Ok(pending)
}

impl<G: crate::exec::Gh> Inventory for super::Adapter<'_, G> {
    async fn unassigned(&self, repo: &str) -> crate::Result<Vec<UnassignedIssue>> {
        let rows = match self {
            Self::Forgejo(f) => f.intake_issues(repo).await?,
            Self::Github(f) => f.intake_list(repo, "?state=open&per_page=100").await?,
        };
        unassigned_rows(rows)
    }

    async fn pending_dependencies(
        &self,
        repo: &str,
        number: u64,
    ) -> crate::Result<Vec<super::IssueRef>> {
        let rows = match self {
            Self::Forgejo(f) => f.intake_dependencies(repo, number).await?,
            Self::Github(f) => {
                f.intake_list(
                    repo,
                    &format!("/{number}/dependencies/blocked_by?per_page=100"),
                )
                .await?
            }
        };
        dependencies(rows)
    }
}
