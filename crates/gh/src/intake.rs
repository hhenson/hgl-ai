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
#[allow(unused_imports)]
pub(crate) use crate::forge::intake::{Event, Item, ItemKind, Node, Reading};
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
            let event = item_event(item);
            event.at >= from && event.at < self.until && !self.cursor.seen.contains_key(&event.id)
        });
        let (trees, assigned) = match (bus, items.iter().map(|i| item_event(i).at).min()) {
            (Some(bus), Some(since)) => (bus.trees().await?, assignments(bus, since).await?),
            _ => Default::default(),
        };
        let mut body = String::from("[coord] Intake (ROLE-3)\n");
        let mut count = 0;
        for item in items {
            let event = item_event(&item);
            if self
                .cursor
                .seen
                .insert(event.id.clone(), event.at)
                .is_some()
            {
                continue;
            }
            if item_handled(&item, s, &trees)
                || assigned
                    .get(&item_task(&item))
                    .is_some_and(|at| *at >= event.at)
            {
                continue;
            }
            write_item_line(&item, s, &trees, &mut body);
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
pub(crate) async fn assignments(
    bus: &Bus,
    since: DateTime<Utc>,
) -> Result<BTreeMap<TaskKey, DateTime<Utc>>> {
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

fn item_task(item: &Item) -> TaskKey {
    TaskKey {
        repo: item.repo.clone(),
        issue: item.node.number,
    }
}

fn item_event(item: &Item) -> &Event {
    item.node.reopened.as_ref().unwrap_or(&item.node.created)
}

fn item_handled(item: &Item, s: &Settings, trees: &[TreeRecord]) -> bool {
    item.node.assigned
        || item.node.review_requested
        || item.node.labels.iter().any(|name| {
            s.work_labels(&item.repo).kind(name).is_some()
                || name.eq_ignore_ascii_case("needs-owner")
        })
        || trees.iter().any(|tree| {
            tree.task.repo == item.repo
                && tree.task.issue == item.node.number
                && (!tree.review || matches!(item.kind, ItemKind::Pr))
        })
}

fn item_external_pr(item: &Item, trees: &[TreeRecord]) -> bool {
    matches!(item.kind, ItemKind::Pr)
        && (item.node.cross_repository
            || !trees.iter().any(|tree| {
                tree.task.repo == item.repo
                    && !tree.review
                    && tree.branch.is_some()
                    && tree.branch == item.node.head_branch
            }))
}

fn write_item_line(item: &Item, s: &Settings, trees: &[TreeRecord], body: &mut String) {
    let event = if item.node.reopened.is_none() {
        "new"
    } else {
        "reopened"
    };
    let kind = match item.kind {
        ItemKind::Issue => "issue",
        ItemKind::Pr => "PR",
    };
    let author = item.node.author.as_deref().unwrap_or("unknown");
    let spec = if item.node.labels.iter().any(|l| l == "spec-refine") {
        " [spec-refine]"
    } else {
        ""
    };
    let route = if item_external_pr(item, trees) {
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
        item.repo,
        item.node.number,
        clean_title(&item.node.title)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::forgejo::Fixture;
    use crate::testutil::{empty_intake, intake_node};
    use serde_json::json;

    #[tokio::test]
    async fn follows_recent_pages_and_uses_open_and_reopen_events() {
        let fx = Fixture::new(&["alpha", "beta"]);
        let s = &fx.s;
        let now = crate::table::parse_time("2026-11-28T12:00:00Z").unwrap();
        let at = |t: DateTime<Utc>| Some(t.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        let recent = now - TimeDelta::minutes(1);
        let old = now - TimeDelta::hours(1);
        // One item a page: alpha's recent issues take two.
        fx.api.set(|r| {
            r.page_size = Some(1);
            for (n, created) in [(10, old), (12, recent)] {
                let issue = r.issue(n);
                (issue.created, issue.updated) = (at(created), at(recent));
            }
        });
        {
            let mut r = fx.api.repo(&s.full("beta"));
            r.page_size = Some(1);
            // Old issues: the forge leaves them out of a list since the scan's start.
            for n in [11, 13] {
                let issue = r.issue(n);
                (issue.created, issue.updated) = (at(old), at(old));
            }
            r.pull(15, &"f".repeat(40));
            let reopened = r.issue(15);
            (reopened.created, reopened.updated) = (at(old), at(recent));
            reopened.timeline = vec![json!({"id": 7, "type": "reopen", "created_at": at(recent)})];
        }
        let round = Round::load(None, now).await.unwrap();
        let from = round.from().unwrap();
        let result = fx
            .run(async {
                let fleet = crate::forge::for_fleet(&fx.gh, s).unwrap();
                crate::forge::FleetReads::changed_since(&fleet, from).await
            })
            .await
            .unwrap();
        let mut out = Vec::new();
        round
            .finish(None, s, result.items.unwrap(), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("would send to triage\n"));
        assert!(!out.contains("#10"), "an update alone is not an opening");
        assert!(!out.contains("#11"));
        assert!(out.contains("alpha#12 [new issue]"), "{out}");
        assert!(out.contains("beta#15 [reopened PR]"), "{out}");
        let lists: Vec<String> = fx
            .api
            .calls()
            .into_iter()
            .filter(|c| c.path.ends_with("/issues"))
            .map(|c| c.url)
            .collect();
        let since = format!("since={}", at(from).unwrap());
        assert!(lists.iter().all(|u| u.contains(&since)), "{lists:?}");
        let pages = |repo: &str, page: &str| {
            let path = format!("repos/{}/issues?state=open&type=issues&", s.full(repo));
            lists
                .iter()
                .filter(|u| u.contains(&path) && u.contains(page))
                .count()
        };
        assert_eq!(pages("alpha", "page=2"), 1, "{lists:?}");
        assert_eq!(pages("beta", "page=2"), 0, "{lists:?}");

        // GitHub states the same scan as GraphQL cursors: a second cursor for alpha, and no
        // further page once beta's updates are old. Its allowance reserve pauses a scan, which
        // Forgejo cannot state (it meters no reads). Both stay on the fake for hgl-ai#1782.
        let mut s = crate::testutil::settings();
        s.repos = vec!["alpha".into(), "beta".into()];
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
        let gh = crate::exec::fake::FakeGh::default()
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
        let gh = crate::exec::fake::FakeGh::default().on("query Intake", &first.to_string());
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
