//! ROLE-3 intake. GitHub supplies the latest opening of each open item. The hub
//! keeps the scan cursor, a short overlap of seen events, and the pending note.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, BusError, NOTES_DUPLICATE_WINDOW};
use hgl_ai_proto::{Kind, Note, STREAM_NOTES, Seat, TaskKey, TreeRecord, parse_stamp};
use serde::{Deserialize, Serialize};

use crate::backlog::{BACKLOG_EVERY, clean_title};
use crate::table::RateLimit;
use crate::{Result, Settings};

pub(crate) const KEY: &str = "coord.intake";
const LOOKBACK: TimeDelta = TimeDelta::seconds(BACKLOG_EVERY.as_secs() as i64);
const ASSIGNMENT_HISTORY_MAX: usize = 20_000;

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    through: Option<DateTime<Utc>>,
    seen: BTreeMap<String, DateTime<Utc>>,
    pending: Option<Note>,
}

pub(crate) struct Round {
    cursor: Cursor,
    revision: u64,
    until: DateTime<Utc>,
}

impl Round {
    pub(crate) async fn load(bus: Option<&Bus>, until: DateTime<Utc>) -> Result<Self> {
        let mut round = Self {
            cursor: Cursor::default(),
            revision: 0,
            until,
        };
        if let Some(bus) = bus
            && let Some(entry) = bus.state_get(KEY).await?
        {
            round.cursor = serde_json::from_str(&entry.value)
                .map_err(|e| crate::invalid(format!("reading {KEY}: {e}")))?;
            round.revision = entry.revision;
        }
        Ok(round)
    }

    pub(crate) fn from(&self) -> Option<DateTime<Utc>> {
        let through = self.cursor.through.unwrap_or(self.until);
        if self.cursor.pending.is_some() || through > self.until {
            return None;
        }
        Some(through - LOOKBACK)
    }

    /// Commit the outbox and cursor together before publishing. A concurrent
    /// round that lost the revision check leaves delivery to the winner.
    pub(crate) async fn finish(
        mut self,
        bus: Option<&Bus>,
        s: &Settings,
        mut items: Vec<Item>,
        out: &mut impl Write,
    ) -> Result<()> {
        let from = self.from().expect("a scan was started");
        items.retain(|item| {
            let event = item.event();
            event.at >= from && event.at < self.until && !self.cursor.seen.contains_key(&event.id)
        });
        let (trees, assigned) = match (bus, items.iter().map(|i| i.event().at).min()) {
            (Some(bus), Some(since)) => (bus.trees().await?, assignments(bus, since).await?),
            _ => Default::default(),
        };
        let mut body = String::from("[coord] Intake (ROLE-3)\n");
        let mut count = 0;
        for item in items {
            let event = item.event();
            if self
                .cursor
                .seen
                .insert(event.id.clone(), event.at)
                .is_some()
            {
                continue;
            }
            if item.handled(s, &trees)
                || assigned.get(&item.task()).is_some_and(|at| *at >= event.at)
            {
                continue;
            }
            item.write_line(s, &trees, &mut body);
            count += 1;
        }
        if count > 0 {
            let note = Note::new(s.coord_seat.clone(), Seat::new("triage")?, Kind::Note, body);
            note.validate()?;
            self.cursor.pending = Some(note);
        }
        self.cursor.through = Some(self.until);
        self.cursor
            .seen
            .retain(|_, at| *at >= self.until - LOOKBACK);
        match bus {
            Some(bus) if self.save(bus).await? => self.deliver(bus, false).await,
            None => {
                if let Some(note) = self.cursor.pending {
                    write!(out, "would send to {}\n{}", note.recipient, note.body)
                        .map_err(crate::io_err("printing intake"))?;
                }
                Ok(())
            }
            Some(_) => Ok(()),
        }
    }

    pub(crate) async fn retry(self, bus: &Bus) -> Result<()> {
        self.deliver(bus, true).await
    }

    async fn deliver(mut self, bus: &Bus, retry: bool) -> Result<()> {
        let Some(note) = self.cursor.pending.take() else {
            return Ok(());
        };
        // The stored note keeps its message ID on retries. If a restart
        // outlasted the duplicate window, the retained inbox is also evidence
        // that the publish succeeded before its cursor update was interrupted.
        if !retry || !already_published(bus, &note).await? {
            let receipt = bus.send(&note).await?;
            tracing::info!(seq = receipt.seq, "intake delivered to {}", note.recipient);
        }
        self.save(bus).await?;
        Ok(())
    }

    async fn save(&mut self, bus: &Bus) -> Result<bool> {
        let value = serde_json::to_string(&self.cursor)
            .map_err(|e| crate::invalid(format!("encoding {KEY}: {e}")))?;
        match bus.state_update(KEY, &value, self.revision).await {
            Ok(rev) => {
                self.revision = rev;
                Ok(true)
            }
            Err(BusError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// Cover assignments already sent to a seat whose bridge has yet to register its tree.
async fn assignments(bus: &Bus, since: DateTime<Utc>) -> Result<BTreeMap<TaskKey, DateTime<Utc>>> {
    let messages = bus
        .history(STREAM_NOTES, "hgl.notes.>", since, ASSIGNMENT_HISTORY_MAX)
        .await?;
    let mut assigned = BTreeMap::new();
    for message in messages {
        let Ok(note) = serde_json::from_slice::<Note>(&message.payload) else {
            continue;
        };
        let Some(task) = note.task() else { continue };
        match note.kind {
            Kind::Assign | Kind::Review | Kind::Ready | Kind::Approved | Kind::Sendback => {
                assigned.insert(task, message.time);
            }
            Kind::Closed | Kind::Landed => {
                assigned.remove(&task);
            }
            _ => {}
        }
    }
    Ok(assigned)
}

async fn already_published(bus: &Bus, note: &Note) -> Result<bool> {
    let Some(created) = parse_stamp(&note.created_at) else {
        return Err(crate::invalid("invalid pending intake note timestamp"));
    };
    if (Utc::now() - created).to_std().unwrap_or(Duration::ZERO) < NOTES_DUPLICATE_WINDOW {
        return Ok(false);
    }
    let mut from = 1;
    loop {
        let (notes, last) = bus
            .read_page(std::slice::from_ref(&note.recipient), from, 256)
            .await?;
        if notes.iter().any(|n| n.note == *note) {
            return Ok(true);
        }
        match last {
            Some(seq) => from = seq + 1,
            None => return Ok(false),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ItemKind {
    Issue,
    Pr,
}

/// An opening of an item: its creation, or a reopening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    /// The forge's stable id of the opening, unique across items.
    pub(crate) id: String,
    pub(crate) at: DateTime<Utc>,
}

/// An open issue or pull request as intake reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) created: Event,
    /// The latest reopening, if any.
    pub(crate) reopened: Option<Event>,
    pub(crate) number: u64,
    pub(crate) title: String,
    pub(crate) updated_at: DateTime<Utc>,
    pub(crate) labels: Vec<String>,
    pub(crate) assigned: bool,
    pub(crate) review_requested: bool,
    pub(crate) author: Option<String>,
    pub(crate) cross_repository: bool,
    pub(crate) head_branch: Option<String>,
}

pub(crate) struct Item {
    pub(crate) repo: String,
    pub(crate) kind: ItemKind,
    pub(crate) node: Node,
}

impl Item {
    fn task(&self) -> TaskKey {
        TaskKey {
            repo: self.repo.clone(),
            issue: self.node.number,
        }
    }

    fn event(&self) -> &Event {
        self.node.reopened.as_ref().unwrap_or(&self.node.created)
    }

    fn handled(&self, s: &Settings, trees: &[TreeRecord]) -> bool {
        self.node.assigned
            || self.node.review_requested
            || self.node.labels.iter().any(|name| {
                s.work_labels(&self.repo).kind(name).is_some()
                    || name.eq_ignore_ascii_case("needs-owner")
            })
            || trees.iter().any(|tree| {
                tree.task.repo == self.repo
                    && tree.task.issue == self.node.number
                    && (!tree.review || matches!(self.kind, ItemKind::Pr))
            })
    }

    fn external_pr(&self, trees: &[TreeRecord]) -> bool {
        matches!(self.kind, ItemKind::Pr)
            && (self.node.cross_repository
                || !trees.iter().any(|tree| {
                    tree.task.repo == self.repo
                        && !tree.review
                        && tree.branch.is_some()
                        && tree.branch == self.node.head_branch
                }))
    }

    fn write_line(&self, s: &Settings, trees: &[TreeRecord], body: &mut String) {
        let event = if self.node.reopened.is_none() {
            "new"
        } else {
            "reopened"
        };
        let kind = match self.kind {
            ItemKind::Issue => "issue",
            ItemKind::Pr => "PR",
        };
        let author = self.node.author.as_deref().unwrap_or("unknown");
        let spec = if self.node.labels.iter().any(|l| l == "spec-refine") {
            " [spec-refine]"
        } else {
            ""
        };
        let route = if self.external_pr(trees) {
            format!(
                " [external, {} routes review to another model family]",
                s.controller
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            body,
            "- {}#{} [{event} {kind}] by {author}{spec}{route} — {}",
            self.repo,
            self.node.number,
            clean_title(&self.node.title)
        );
    }
}

pub(crate) struct Reading {
    pub(crate) rate: RateLimit,
    /// No complete scan when the allowance ran low mid-pagination.
    pub(crate) items: Option<Vec<Item>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::testutil::{empty_intake, intake_node, settings};
    use serde_json::json;

    #[tokio::test]
    async fn follows_recent_pages_and_uses_open_and_reopen_events() {
        let mut s = settings();
        s.repos = vec!["alpha".into(), "beta".into()];
        let now = crate::table::parse_time("2026-11-28T12:00:00Z").unwrap();
        let recent = now - TimeDelta::minutes(1);
        let old = now - TimeDelta::hours(1);
        let mut first = empty_intake(2);
        first["data"]["r0"]["items"] = json!({
            "pageInfo": { "hasNextPage": true, "endCursor": "second" },
            "nodes": [intake_node(10, old, recent)]
        });
        // No third page needed for this repository once we reach old updates.
        first["data"]["r2"]["items"] = json!({
            "pageInfo": { "hasNextPage": true, "endCursor": "old-issues" },
            "nodes": [intake_node(11, old, old)]
        });
        let mut reopened = intake_node(15, old, recent);
        reopened["timelineItems"]["nodes"] = json!([{ "id": "reopen", "createdAt": recent }]);
        first["data"]["r3"]["items"]["nodes"] = json!([reopened]);
        let mut second = empty_intake(1);
        second["data"]["r0"]["items"]["nodes"] = json!([intake_node(12, recent, recent)]);
        let gh = FakeGh::default()
            .on("after0=second", &second.to_string())
            .on("query Intake", &first.to_string());
        let round = Round::load(None, now).await.unwrap();
        let result = crate::forge::FleetReads::changed_since(
            &crate::forge::for_fleet(&gh, &s).unwrap(),
            round.from().unwrap(),
        )
        .await
        .unwrap();
        let mut out = Vec::new();
        round
            .finish(None, &s, result.items.unwrap(), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("would send to triage\n"));
        assert!(!out.contains("#10"), "an update alone is not an opening");
        assert!(!out.contains("#11"));
        assert!(out.contains("alpha#12 [new issue]"), "{out}");
        assert!(out.contains("beta#15 [reopened PR]"), "{out}");
        let calls = gh.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].contains("repo3=beta"));
        assert!(calls[1].contains("after0=second"));
        assert!(!calls[1].contains("old-issues"));

        first["data"]["rateLimit"]["remaining"] = json!(s.hold_below);
        let gh = FakeGh::default().on("query Intake", &first.to_string());
        let result = crate::forge::FleetReads::changed_since(
            &crate::forge::for_fleet(&gh, &s).unwrap(),
            now - LOOKBACK,
        )
        .await
        .unwrap();
        assert!(result.items.is_none());
        assert_eq!(gh.calls().len(), 1);
    }
}
