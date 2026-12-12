//! Corpus items: what a live seat saw, and what the fleet decided in reply.

use std::collections::BTreeMap;
use std::future::Future;

use chrono::{DateTime, Utc};
use hgl_ai_gh::forge::{self, Forge as _, IssueSummary};
use hgl_ai_gh::precheck::redact;
use hgl_ai_proto::{Kind, Seat, TaskClass};
use serde::{Deserialize, Serialize};

use super::archive::ArchivedNote;
use super::inbox::ControllerItem;

/// The issue text a triage item carries, at most (the rest is cut at a character).
pub(super) const MAX_BODY: usize = 32 * 1024;
const MAX_TITLE: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub(super) enum Item {
    Triage(TriageItem),
    Controller(ControllerItem),
}

impl Item {
    pub(super) fn id(&self) -> &str {
        match self {
            Item::Triage(t) => &t.id,
            Item::Controller(c) => &c.id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TriageItem {
    /// `triage:REPO#N`.
    pub id: String,
    /// When triage decided: the first classed `assign`'s creation time.
    pub at: String,
    pub input: TriageInput,
    pub reference: TriageReference,
}

/// The issue as filed. The body is the forge's current one: an edit after triage shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TriageInput {
    pub repo: String,
    pub issue: u64,
    pub title: String,
    pub body: String,
    pub author: Option<String>,
    pub filed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TriageReference {
    /// The class on the first `assign`.
    pub class: TaskClass,
    /// The highest class a later `assign` or ROLE-15 `sendback` gave the task.
    pub final_class: TaskClass,
    /// The seat the first `assign` went to, and the seat that sent it.
    pub seat: Seat,
    pub by: Seat,
    /// The `assign` note's stream sequence.
    pub seq: u64,
}

/// The issue reads a corpus needs.
pub(super) trait Issues {
    fn issue(
        &self,
        repo: &str,
        number: u64,
    ) -> impl Future<Output = anyhow::Result<Option<IssueSummary>>>;
}

/// Issue reads through the configured forge port (FORGE-2), one adapter per repository.
pub(super) struct ForgeIssues {
    gh: hgl_ai_gh::exec::GhCli,
    settings: hgl_ai_gh::Settings,
}

impl ForgeIssues {
    pub(super) fn new(cfg: &hgl_ai_config::Config) -> anyhow::Result<Self> {
        Ok(Self {
            gh: crate::cmd::gh::configured_gh(cfg, hgl_ai_gh::exec::GhLaunch::Operator)?,
            settings: hgl_ai_gh::Settings::from_config(cfg).map_err(crate::cmd::gh::lift)?,
        })
    }
}

impl Issues for ForgeIssues {
    async fn issue(&self, repo: &str, number: u64) -> anyhow::Result<Option<IssueSummary>> {
        let forge =
            forge::for_repo(&self.gh, &self.settings, repo).map_err(crate::cmd::gh::lift)?;
        forge
            .issue(repo, number)
            .await
            .map_err(crate::cmd::gh::lift)
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct TriageCounts {
    pub decisions: usize,
    pub items: usize,
    pub missing: usize,
    pub pull_requests: usize,
}

/// One triage decision per (repo, issue): the first classed `assign`, raised by a later
/// classed `assign` or `sendback`. A sendback names the pull request; a `landed` note
/// (`pr`) maps it to its task's issue, so a sendback of a task that never landed is not
/// seen. Decisions before `since` are left out.
pub(super) fn triage_decisions(
    notes: &[ArchivedNote],
    since: Option<DateTime<Utc>>,
) -> Vec<(String, u64, String, TriageReference)> {
    let task_of: BTreeMap<(String, u64), u64> = notes
        .iter()
        .filter(|n| n.note.kind == Kind::Landed && n.note.issue > 0)
        .filter_map(|n| {
            let repo = n.note.repo.as_ref()?.to_ascii_lowercase();
            Some(((repo, n.note.pr?), n.note.issue))
        })
        .collect();
    let mut found: BTreeMap<(String, u64), (String, TriageReference)> = BTreeMap::new();
    let mut order = Vec::new();
    for ArchivedNote { seq, note } in notes {
        let (Some(repo), Some(class)) = (&note.repo, note.class) else {
            continue;
        };
        if note.issue == 0 || !matches!(note.kind, Kind::Assign | Kind::Sendback) {
            continue;
        }
        let mut key = (repo.to_ascii_lowercase(), note.issue);
        if note.kind == Kind::Sendback
            && let Some(issue) = task_of.get(&key)
        {
            key.1 = *issue;
        }
        match found.get_mut(&key) {
            Some((_, r)) => {
                if rank(class) > rank(r.final_class) {
                    r.final_class = class;
                }
            }
            None if note.kind == Kind::Assign => {
                order.push(key.clone());
                found.insert(
                    key,
                    (
                        note.created_at.clone(),
                        TriageReference {
                            class,
                            final_class: class,
                            seat: note.recipient.clone(),
                            by: note.sender.clone(),
                            seq: *seq,
                        },
                    ),
                );
            }
            None => {}
        }
    }
    order
        .into_iter()
        .filter_map(|key| {
            let (at, r) = found.remove(&key)?;
            let keep = since.is_none_or(|s| note_time(&at).is_some_and(|t| t >= s));
            keep.then_some((key.0, key.1, at, r))
        })
        .collect()
}

/// The triage corpus: each decision with the issue's text. An issue the forge no longer
/// has, or a number that is a pull request, gives no item.
pub(super) async fn triage(
    notes: &[ArchivedNote],
    since: Option<DateTime<Utc>>,
    issues: &impl Issues,
) -> anyhow::Result<(Vec<Item>, TriageCounts)> {
    let decisions = triage_decisions(notes, since);
    let mut counts = TriageCounts {
        decisions: decisions.len(),
        ..Default::default()
    };
    let mut items = Vec::new();
    for (repo, number, at, reference) in decisions {
        let Some(issue) = issues.issue(&repo, number).await? else {
            counts.missing += 1;
            continue;
        };
        if issue.is_pull_request {
            counts.pull_requests += 1;
            continue;
        }
        items.push(Item::Triage(TriageItem {
            id: format!("triage:{repo}#{number}"),
            at,
            input: TriageInput {
                title: redact(&cut(issue.title.as_deref().unwrap_or(""), MAX_TITLE)),
                body: redact(&cut(issue.body.as_deref().unwrap_or(""), MAX_BODY)),
                author: issue.author,
                filed_at: issue.created_at,
                repo,
                issue: number,
            },
            reference,
        }));
    }
    counts.items = items.len();
    Ok((items, counts))
}

/// A note's `created_at`: the compact stamp notes carry, or RFC 3339.
pub(super) fn note_time(at: &str) -> Option<DateTime<Utc>> {
    hgl_ai_proto::parse_stamp(at).or_else(|| {
        DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    })
}

/// Class order: simple < standard < complex.
pub(super) fn rank(c: TaskClass) -> u8 {
    match c {
        TaskClass::Simple => 0,
        TaskClass::Standard => 1,
        TaskClass::Complex => 2,
    }
}

/// `s` cut to at most `max` bytes, at a character boundary.
pub(super) fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}
