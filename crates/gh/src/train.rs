//! Durable state for the landing train. Mutations are serialized by the landing lock
//! and use the revision read with the state; a stale writer must start over.

pub mod history;

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::{Error, Result, lock::LandLock};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Train {
    pub cars: Vec<Car>,
    pub pending: Option<Pending>,
    pub left: Vec<Left>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Car {
    pub pr: u64,
    pub own: String,
    pub ready_at: String,
    pub head: String,
    pub ahead: Option<String>,
    pub merge: Option<MergeKind>,
    pub asked: Option<String>,
    pub review_asked: Option<String>,
    /// A predecessor left; this car must be reset and rebuilt before use.
    #[serde(default)]
    pub rebuild: bool,
    /// Only merges whose successful API response was durably recorded may be reset.
    #[serde(default)]
    pub tool_merges: Vec<ToolMerge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMerge {
    pub from: String,
    pub ahead: String,
    pub head: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeKind {
    Tool,
    Author,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub op: Operation,
    pub pr: u64,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub notes: Vec<hgl_ai_proto::Note>,
    #[serde(default)]
    pub result: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Merge,
    Reset,
    Sendback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Left {
    pub pr: u64,
    pub why: String,
    pub at: String,
}

/// The state and the exact revision from which it was read.
pub struct Snapshot {
    pub train: Train,
    revision: u64,
}

fn key(repo: &str) -> Result<String> {
    hgl_ai_proto::build::check_repo(repo)?;
    Ok(format!("train.{repo}"))
}

pub async fn read(bus: &Bus, repo: &str) -> Result<Snapshot> {
    let Some(entry) = bus.state_get(&key(repo)?).await? else {
        return Ok(Snapshot {
            train: Train::default(),
            revision: 0,
        });
    };
    let train = serde_json::from_str(&entry.value)
        .map_err(|_| Error::Invalid("unreadable train state; refusing to overwrite it".into()))?;
    Ok(Snapshot {
        train,
        revision: entry.revision,
    })
}

/// Write only while the repository's landing lock is held and still current.
pub async fn write(bus: &Bus, repo: &str, lock: &LandLock, snapshot: &mut Snapshot) -> Result<()> {
    let expected = hgl_ai_proto::land_lock_key(repo);
    if lock.name() != expected {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    lock.confirm("train state write").await?;
    let value = serde_json::to_string(&snapshot.train)
        .map_err(|_| Error::Invalid("cannot encode train state".into()))?;
    snapshot.revision = bus
        .state_update(&key(repo)?, &value, snapshot.revision)
        .await?;
    Ok(())
}

/// Build one car, saving a pending intent before the merge and recording the API's
/// returned SHA before adopting it. An ambiguous recovered merge is never considered
/// tool-owned and therefore cannot later be force-reset by this train.
#[allow(clippy::too_many_arguments)]
pub async fn merge_car<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
    url: &str,
    dry_run: bool,
) -> Result<history::Prediction> {
    use crate::{exec, gate};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    if car.rebuild {
        return Err(Error::Invalid("train car requires rebuild".into()));
    }
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(ahead).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let actual_ahead = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        let prior = &snapshot.train.cars[index - 1];
        let p = gate::fetch_pr(gh, settings, repo, prior.pr).await?;
        if p.state != "open" || p.draft || p.head != prior.head {
            return Err(Error::Invalid("car ahead changed".into()));
        }
        p.head
    };
    if actual_ahead != ahead {
        return Err(Error::Invalid("car ahead changed".into()));
    }
    if snapshot.train.pending.as_ref().is_some_and(|p| {
        p.op != Operation::Merge || p.pr != car.pr || p.from != car.head || p.to != ahead
    }) {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    let prediction = history::predict(url, &car.head, ahead).await?;
    let history::Prediction::Clean(tree) = &prediction else {
        return Ok(prediction);
    };
    let path = format!("repos/{}/pulls/{}", settings.full(repo), car.pr);
    let raw = exec::get(gh, &path).await?;
    let pr = gate::Pr::from_rest(&raw)?;
    if pr.merged
        || pr.state != "open"
        || pr.draft
        || raw
            .pointer("/head/repo/full_name")
            .and_then(serde_json::Value::as_str)
            != Some(settings.full(repo).as_str())
    {
        return Err(Error::Invalid(
            "train merge requires an open same-repository branch".into(),
        ));
    }
    if pr.head != car.head {
        let pending = snapshot
            .train
            .pending
            .as_ref()
            .ok_or_else(|| Error::Invalid("train branch moved".into()))?;
        hgl_ai_proto::check_head(&pr.head)
            .map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        let commit = exec::get(
            gh,
            &format!("repos/{}/git/commits/{}", settings.full(repo), pr.head),
        )
        .await?;
        let parents = commit.get("parents").and_then(serde_json::Value::as_array);
        if commit
            .pointer("/tree/sha")
            .and_then(serde_json::Value::as_str)
            != Some(tree.as_str())
            || !parents.is_some_and(|p| {
                p.len() == 2
                    && p[0]["sha"].as_str() == Some(car.head.as_str())
                    && p[1]["sha"].as_str() == Some(ahead)
            })
        {
            return Err(Error::Invalid(
                "train merge does not match the predicted tree and parents".into(),
            ));
        }
        if !dry_run {
            let tool = pending.result.as_deref() == Some(pr.head.as_str());
            let saved = &mut snapshot.train.cars[index];
            if tool {
                saved.tool_merges.push(ToolMerge {
                    from: car.head,
                    ahead: ahead.to_string(),
                    head: pr.head.clone(),
                });
            }
            saved.head = pr.head;
            saved.ahead = Some(ahead.to_string());
            saved.merge = Some(if tool {
                MergeKind::Tool
            } else {
                MergeKind::Author
            });
            snapshot.train.pending = None;
            write(bus, repo, lock, snapshot).await?;
        }
        return Ok(prediction);
    }
    if dry_run {
        return Ok(prediction);
    }
    if snapshot
        .train
        .pending
        .as_ref()
        .is_some_and(|p| p.result.is_some())
    {
        return Err(Error::Invalid("waiting for train merge read-back".into()));
    }
    if snapshot.train.pending.is_none() {
        snapshot.train.pending = Some(Pending {
            op: Operation::Merge,
            pr: car.pr,
            from: car.head.clone(),
            to: ahead.to_string(),
            notes: vec![],
            result: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    // GitHub's merge API has no expected-head parameter: check immediately before
    // calling and verify both parents and the tree after it returns.
    let latest = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let current_ahead = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
            .await?
            .head
    };
    if latest.head != car.head
        || latest.branch != pr.branch
        || latest.state != "open"
        || latest.draft
        || current_ahead != ahead
    {
        return Err(Error::Invalid("train heads changed before merge".into()));
    }
    lock.confirm("train merge").await?;
    let result = exec::write_json(gh, "POST", &format!("repos/{}/merges", settings.full(repo)), &serde_json::json!({"base":pr.branch,"head":ahead,"commit_message":format!("Train merge for #{} (own {})",car.pr,car.own)})).await?;
    let sha = result
        .get("sha")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::Invalid("train merge did not return a commit".into()))?;
    hgl_ai_proto::check_head(sha).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    snapshot
        .train
        .pending
        .as_mut()
        .expect("intent recorded")
        .result = Some(sha.to_string());
    write(bus, repo, lock, snapshot).await?;
    Ok(prediction)
}

/// Reset a car whose predecessor left. The saved intent survives a crash before or
/// after the leased push; only a branch still at `from` can be rewritten.
#[allow(clippy::too_many_arguments)]
pub async fn rebuild_reset<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
) -> Result<()> {
    use crate::{exec, gate};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    if !car.rebuild {
        return Err(Error::Invalid("train car does not require rebuild".into()));
    }
    if snapshot.train.pending.as_ref().is_some_and(|p| {
        p.op != Operation::Reset || p.pr != car.pr || p.from != car.head || p.to != car.own
    }) {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    let raw = exec::get(
        gh,
        &format!("repos/{}/pulls/{}", settings.full(repo), car.pr),
    )
    .await?;
    let pr = gate::Pr::from_rest(&raw)?;
    if raw
        .pointer("/head/repo/full_name")
        .and_then(serde_json::Value::as_str)
        != Some(settings.full(repo).as_str())
        || pr.state != "open"
        || pr.draft
        || pr.merged
    {
        return Err(Error::Invalid(
            "train reset requires an open same-repository branch".into(),
        ));
    }
    if pr.head == car.own && snapshot.train.pending.is_some() {
        let saved = &mut snapshot.train.cars[index];
        saved.head = car.own;
        saved.ahead = None;
        saved.merge = None;
        saved.asked = None;
        saved.review_asked = None;
        saved.rebuild = false;
        saved.tool_merges.clear();
        snapshot.train.pending = None;
        write(bus, repo, lock, snapshot).await?;
        return Ok(());
    }
    if pr.head != car.head {
        return Err(Error::Invalid("train reset refused: branch moved".into()));
    }
    if !history::reset_proven(url, &car.own, &car.head, &car.tool_merges).await? {
        return Err(Error::Invalid("train reset provenance not proven".into()));
    }
    if snapshot.train.pending.is_none() {
        snapshot.train.pending = Some(Pending {
            op: Operation::Reset,
            pr: car.pr,
            from: car.head.clone(),
            to: car.own.clone(),
            notes: vec![],
            result: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    lock.confirm("train branch reset").await?;
    history::push_reset(url, &pr.branch, &car.head, &car.own, &car.tool_merges).await?;
    // On the next pass read GitHub back before clearing the intent.
    Ok(())
}

/// Send one merge-only request. The note envelopes are saved before the GitHub
/// comment so retries retain the same message IDs.
#[allow(clippy::too_many_arguments)]
pub async fn sendback<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
) -> Result<()> {
    use crate::{bot, exec, gate, land, state};
    use hgl_ai_proto::{Kind, Note};
    key(repo)?;
    hgl_ai_proto::check_head(ahead).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let actual_ahead = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        let previous = &snapshot.train.cars[index - 1];
        let p = gate::fetch_pr(gh, settings, repo, previous.pr).await?;
        if p.state != "open" || p.draft || p.head != previous.head {
            return Err(Error::Invalid("car ahead changed".into()));
        }
        p.head
    };
    if pr.state != "open" || pr.draft || pr.merged || pr.head != car.head || actual_ahead != ahead {
        return Err(Error::Invalid("train heads changed before sendback".into()));
    }
    let first = format!(
        "[{}] Sent back: {}#{} at {} merge {}",
        settings.controller_runtime, repo, car.pr, car.head, ahead
    );
    let body = format!(
        "{first}\n\nMerge {ahead} into the branch at {} and resolve conflicts only; send Ready at the resulting head.\n",
        car.head
    );
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Sendback
            || p.pr != car.pr
            || p.from != car.head
            || p.to != ahead
            || p.notes.is_empty()
            || p.notes.iter().any(|n| n.body != body)
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        if car.asked.as_deref() == Some(ahead) {
            return Ok(());
        }
        let issue = state::issue_from_branch(&pr.branch, &settings.branch_prefix).unwrap_or(car.pr);
        let seats = land::author_seats(
            gh,
            settings,
            bus,
            repo,
            &pr.branch,
            car.pr,
            Some(issue),
            true,
        )
        .await?;
        if seats.is_empty() {
            return Err(Error::Invalid(
                "no author seat found for train sendback".into(),
            ));
        }
        let notes = seats
            .into_iter()
            .map(|seat| {
                let mut note = Note::new(
                    settings.controller.clone(),
                    seat,
                    Kind::Sendback,
                    body.clone(),
                );
                note.repo = Some(repo.to_string());
                note.issue = issue;
                note.head = Some(car.head.clone());
                note
            })
            .collect();
        snapshot.train.pending = Some(Pending {
            op: Operation::Sendback,
            pr: car.pr,
            from: car.head.clone(),
            to: ahead.to_string(),
            notes,
            result: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let path = format!(
        "repos/{}/issues/{}/comments?per_page=100",
        settings.full(repo),
        car.pr
    );
    let comments = exec::get_list(gh, &path)
        .await?
        .iter()
        .map(bot::Comment::from_rest)
        .collect::<Vec<_>>();
    let exists = bot::by_note_authors(&comments, &settings.note_authors)
        .iter()
        .any(|c| c.body.lines().next() == Some(first.as_str()));
    if !exists {
        let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        let current_ahead = if index == 0 {
            gate::main_head(gh, settings, repo).await?
        } else {
            gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
                .await?
                .head
        };
        if current.head != car.head
            || current.state != "open"
            || current.draft
            || current_ahead != ahead
        {
            return Err(Error::Invalid(
                "train head changed before sendback comment".into(),
            ));
        }
        lock.confirm("train sendback comment").await?;
        exec::write(
            gh,
            "POST",
            &format!("repos/{}/issues/{}/comments", settings.full(repo), car.pr),
            &[("body", &body)],
        )
        .await?;
        let read_back = exec::get_list(gh, &path)
            .await?
            .iter()
            .map(bot::Comment::from_rest)
            .collect::<Vec<_>>();
        if !bot::by_note_authors(&read_back, &settings.note_authors)
            .iter()
            .any(|c| c.body.lines().next() == Some(first.as_str()))
        {
            return Err(Error::Invalid(
                "train sendback comment not yet visible".into(),
            ));
        }
    }
    for note in &snapshot
        .train
        .pending
        .as_ref()
        .expect("intent was recorded")
        .notes
    {
        lock.confirm("train sendback note").await?;
        bus.send(note).await?;
    }
    snapshot.train.cars[index].asked = Some(ahead.to_string());
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Drop a car and mark every following car for rebuilding. The marks are durable so a
/// restart cannot accidentally treat a branch containing the dropped car as current.
pub async fn drop_car(bus: &Bus, repo: &str, pr: u64, dry_run: bool) -> Result<bool> {
    use std::time::Duration;
    key(repo)?;
    let lock = LandLock::acquire(bus, repo, "train drop", Duration::ZERO).await?;
    let result = async {
        let mut snapshot = read(bus, repo).await?;
        if snapshot.train.pending.is_some() {
            return Err(Error::Invalid(
                "settle the pending train operation before dropping a car".into(),
            ));
        }
        let Some(index) = snapshot.train.cars.iter().position(|car| car.pr == pr) else {
            return Ok(false);
        };
        if !dry_run {
            snapshot.train.cars.remove(index);
            for car in &mut snapshot.train.cars[index..] {
                car.rebuild = true;
            }
            snapshot.train.left.push(Left {
                pr,
                why: "dropped".into(),
                at: hgl_ai_proto::utc_now_stamp(),
            });
            write(bus, repo, &lock, &mut snapshot).await?;
        }
        Ok(true)
    }
    .await;
    lock.release().await;
    result
}

/// Read each car's gate at its recorded head. The gate refuses an intervening push.
pub async fn status<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
) -> Result<Vec<String>> {
    let snapshot = read(bus, repo).await?;
    let mut lines = Vec::new();
    if let Some(pending) = snapshot.train.pending {
        lines.push(format!("pending {:?} for #{}", pending.op, pending.pr));
    }
    for car in snapshot.train.cars {
        let result = crate::land::plan(
            gh,
            settings,
            Some(bus),
            repo,
            car.pr,
            &car.head,
            &crate::land::LandOpts::default(),
        )
        .await?;
        lines.push(format!(
            "#{}{}: {}",
            car.pr,
            if car.rebuild {
                " (rebuild required)"
            } else {
                ""
            },
            result.outcome.line
        ));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_pending_operations() {
        for op in [Operation::Merge, Operation::Reset, Operation::Sendback] {
            let train = Train {
                cars: vec![Car {
                    pr: 1,
                    own: "a".repeat(40),
                    ready_at: "2026-11-29T00:00:00Z".into(),
                    head: "b".repeat(40),
                    ahead: Some("c".repeat(40)),
                    merge: Some(MergeKind::Tool),
                    asked: None,
                    review_asked: None,
                    rebuild: false,
                    tool_merges: vec![],
                }],
                pending: Some(Pending {
                    op,
                    pr: 1,
                    from: "b".repeat(40),
                    to: "c".repeat(40),
                    notes: vec![],
                    result: None,
                }),
                left: vec![],
            };
            let encoded = serde_json::to_string(&train).unwrap();
            assert_eq!(serde_json::from_str::<Train>(&encoded).unwrap(), train);
        }
    }

    #[test]
    fn invalid_repository_cannot_form_a_key() {
        assert!(key("a/b").is_err());
        assert_eq!(key("hgl-ai").unwrap(), "train.hgl-ai");
    }
}
