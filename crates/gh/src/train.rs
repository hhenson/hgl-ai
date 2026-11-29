//! Durable state for the landing train. Mutations are serialized by the landing lock
//! and use the revision read with the state; a stale writer must start over.

pub mod history;

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use crate::{Error, Result, lock::LandLock};

async fn hold_now(bus: &Bus) -> Result<Option<String>> {
    Ok(bus
        .state_get(crate::state::KEY_HOLD)
        .await?
        .filter(|entry| crate::table::hold_active(&entry.value, chrono::Utc::now()))
        .map(|entry| entry.value))
}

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
    #[serde(default)]
    pub asked_at: Option<String>,
    pub review_asked: Option<String>,
    /// A predecessor left; this car must be reset and rebuilt before use.
    #[serde(default)]
    pub rebuild: bool,
    /// A merge was recovered without a durably recorded API response.
    #[serde(default)]
    pub unproven: bool,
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
    #[serde(default)]
    pub tree: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Merge,
    Reset,
    Sendback,
    Review,
    Leave,
    Retire,
    RebuildLeave,
    ExternalLeave,
    Moved,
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

/// Adapter for the gate's admission verdict; its implementation must evaluate the
/// exact candidate head against the current main and reject permanent blocks.
pub trait Admission: Sync {
    fn approved(
        &self,
        candidate: &crate::candidates::Candidate,
    ) -> impl std::future::Future<Output = Result<bool>> + Send;
}

/// The real read-only gate used for both admission and existing cars.
pub struct GateAdapter<'a, G> {
    pub gh: &'a G,
    pub settings: &'a crate::Settings,
    pub bus: &'a Bus,
    pub repo: &'a str,
}

impl<G: crate::exec::Gh> GateAdapter<'_, G> {
    async fn evaluate(&self, number: u64, head: &str) -> Result<crate::gate::Outcome> {
        let pr = crate::gate::fetch_pr(self.gh, self.settings, self.repo, number).await?;
        let opts = crate::gate::Opts {
            train: true,
            ..Default::default()
        };
        crate::gate::evaluate(
            self.gh,
            self.settings,
            Some(self.bus),
            self.repo,
            number,
            head,
            pr,
            &opts,
            false,
            None,
            None,
        )
        .await
    }
}

fn admits(outcome: &crate::gate::Outcome) -> bool {
    outcome.approved() && outcome.kind() != crate::gate::Kind::Blocked
}

impl<G: crate::exec::Gh> Admission for GateAdapter<'_, G> {
    async fn approved(&self, candidate: &crate::candidates::Candidate) -> Result<bool> {
        let outcome = self.evaluate(candidate.number, &candidate.head).await?;
        Ok(admits(&outcome))
    }
}

impl<G: crate::exec::Gh> Inspect for GateAdapter<'_, G> {
    async fn inspect(&self, car: &Car) -> Result<CarGate> {
        use crate::gate::Kind;
        let outcome = self.evaluate(car.pr, &car.head).await?;
        Ok(match outcome.kind() {
            Kind::Conflict | Kind::Behind | Kind::WouldUpdate if outcome.approved() => {
                CarGate::Position
            }
            Kind::Blocked if !outcome.retry => CarGate::Failed(outcome.line),
            Kind::WouldMerge if outcome.approved() => CarGate::Ready,
            _ => CarGate::Wait,
        })
    }
}

/// A departed car may enter again only after a newer Ready.
fn ready_after_departure(left: &[Left], candidate: &crate::candidates::Candidate) -> bool {
    left.iter()
        .filter(|left| left.pr == candidate.number)
        .all(|left| crate::table::parse_time(&left.at).is_some_and(|at| candidate.ready_at > at))
}

async fn same_repo_pr<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    pr: u64,
) -> Result<Option<crate::gate::Pr>> {
    let raw = crate::exec::get(gh, &format!("repos/{}/pulls/{pr}", settings.full(repo))).await?;
    let parsed = crate::gate::Pr::from_rest(&raw)?;
    Ok((raw
        .pointer("/head/repo/full_name")
        .and_then(serde_json::Value::as_str)
        == Some(settings.full(repo).as_str()))
    .then_some(parsed))
}

/// Add newly approved Ready candidates in the supplied Ready order. A candidate that
/// enters late is always appended; existing cars never move.
#[allow(clippy::too_many_arguments)]
pub async fn admit<G: crate::exec::Gh, A: Admission>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    candidates: &[crate::candidates::Candidate],
    gate: &A,
    dry_run: bool,
) -> Result<Vec<u64>> {
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    if snapshot.train.pending.is_some() {
        return Err(Error::Invalid(
            "settle the pending train operation before admission".into(),
        ));
    }
    let mut added = Vec::new();
    for candidate in candidates.iter().filter(|c| c.repo == repo) {
        if !ready_after_departure(&snapshot.train.left, candidate)
            || snapshot.train.cars.iter().any(|c| c.pr == candidate.number)
            || added.contains(&candidate.number)
        {
            continue;
        }
        hgl_ai_proto::check_head(&candidate.head)
            .map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        let Some(pr) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
            continue;
        };
        if pr.state != "open" || pr.draft || pr.merged || pr.head != candidate.head {
            continue;
        }
        let main = crate::gate::main_head(gh, settings, repo).await?;
        if !gate.approved(candidate).await? {
            continue;
        }
        if crate::gate::main_head(gh, settings, repo).await? != main {
            continue;
        }
        let Some(latest) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
            continue;
        };
        if latest.state != "open" || latest.draft || latest.merged || latest.head != candidate.head
        {
            continue;
        }
        added.push(candidate.number);
        if !dry_run {
            snapshot.train.cars.push(Car {
                pr: candidate.number,
                own: candidate.head.clone(),
                ready_at: candidate.ready_at.to_rfc3339(),
                head: candidate.head.clone(),
                ahead: None,
                merge: None,
                asked: None,
                asked_at: None,
                review_asked: None,
                rebuild: false,
                unproven: false,
                tool_merges: vec![],
            });
            write(bus, repo, lock, snapshot).await?;
        }
    }
    Ok(added)
}

/// Build one car, saving a pending intent before the merge and recording the API's
/// returned SHA before adopting it. An ambiguous recovered merge is never considered
/// tool-owned and therefore cannot later be force-reset by this train.
#[allow(clippy::too_many_arguments)]
pub async fn merge_car<G: crate::exec::Gh, I: Inspect>(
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
    inspector: &I,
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
    check_removal(bus, repo, car.pr, lock).await?;
    if car.rebuild {
        return Err(Error::Invalid("train car requires rebuild".into()));
    }
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(ahead).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    // Recovery verifies the saved merge against its original predecessor even if the
    // predecessor moved afterwards. Fresh actions recheck the current predecessor below.
    if snapshot.train.pending.as_ref().is_some_and(|p| {
        p.op != Operation::Merge || p.pr != car.pr || p.from != car.head || p.to != ahead
    }) {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    if snapshot.train.pending.is_none() {
        let actual = if index == 0 {
            gate::main_head(gh, settings, repo).await?
        } else {
            let prior = &snapshot.train.cars[index - 1];
            let p = gate::fetch_pr(gh, settings, repo, prior.pr).await?;
            if p.state != "open" || p.draft || p.head != prior.head {
                return Err(Error::Invalid("car ahead changed".into()));
            }
            p.head
        };
        if actual != ahead {
            return Err(Error::Invalid("car ahead changed".into()));
        }
    }
    let prediction =
        history::predict_with_token(url, &car.head, ahead, gh.git_read_token()).await?;
    let history::Prediction::Clean(tree) = &prediction else {
        return Ok(prediction);
    };
    if snapshot
        .train
        .pending
        .as_ref()
        .is_some_and(|p| p.tree.as_deref() != Some(tree.as_str()))
    {
        return Err(Error::Invalid(
            "pending train merge tree does not match prediction".into(),
        ));
    }
    let path = format!("repos/{}/pulls/{}", settings.full(repo), car.pr);
    let raw = exec::get(gh, &path).await?;
    let pr = gate::Pr::from_rest(&raw)?;
    if raw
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
            if !tool {
                saved.unproven = true;
            }
            if tool {
                saved.tool_merges.push(ToolMerge {
                    from: car.head,
                    ahead: ahead.to_string(),
                    head: pr.head.clone(),
                });
            }
            saved.head = pr.head;
            saved.ahead = Some(ahead.to_string());
            saved.merge.get_or_insert(MergeKind::Tool);
            snapshot.train.pending = None;
            write(bus, repo, lock, snapshot).await?;
        }
        return Ok(prediction);
    }
    if pr.merged || pr.state != "open" || pr.draft {
        return Err(Error::Invalid("train merge requires an open branch".into()));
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
            tree: Some(tree.clone()),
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
    // Re-evaluate all gate facts at the exact head and main before the POST.
    let gate_main = gate::main_head(gh, settings, repo).await?;
    if !matches!(
        inspector.inspect(&car).await?,
        CarGate::Ready | CarGate::Position
    ) {
        return Err(Error::Invalid("train gate changed before merge".into()));
    }
    let after_gate = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let ahead_after_gate = if index == 0 {
        gate::main_head(gh, settings, repo).await?
    } else {
        gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
            .await?
            .head
    };
    if after_gate.head != car.head
        || after_gate.state != "open"
        || after_gate.draft
        || ahead_after_gate != ahead
        || gate::main_head(gh, settings, repo).await? != gate_main
    {
        return Err(Error::Invalid("train heads changed after gate".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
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
    check_removal(bus, repo, car.pr, lock).await?;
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
        saved.asked_at = None;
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
    if car.unproven {
        return Err(Error::Invalid(
            "train rebuild requires controller intervention for an unproven merge".into(),
        ));
    }
    if !history::reset_proven_with_token(
        url,
        &car.own,
        &car.head,
        &car.tool_merges,
        gh.git_read_token(),
    )
    .await?
    {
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
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train branch reset").await?;
    history::push_reset(
        url,
        &pr.branch,
        &car.head,
        &car.own,
        &car.tool_merges,
        Some((bus, lock)),
        gh.git_write_token()?,
    )
    .await?;
    // On the next pass read GitHub back before clearing the intent.
    Ok(())
}

/// Send one merge-only request. The note envelopes are saved before the GitHub
/// comment so retries retain the same message IDs.
#[allow(clippy::too_many_arguments)]
pub async fn sendback<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    ahead: &str,
    inspector: &I,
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
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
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
        if pr.state != "open"
            || pr.draft
            || pr.merged
            || pr.head != car.head
            || actual_ahead != ahead
        {
            return Err(Error::Invalid("train heads changed before sendback".into()));
        }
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
            tree: None,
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
        let gate_main = gate::main_head(gh, settings, repo).await?;
        if !matches!(
            inspector.inspect(&car).await?,
            CarGate::Ready | CarGate::Position
        ) {
            return Err(Error::Invalid("train gate changed before sendback".into()));
        }
        let final_pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        let final_ahead = if index == 0 {
            gate::main_head(gh, settings, repo).await?
        } else {
            gate::fetch_pr(gh, settings, repo, snapshot.train.cars[index - 1].pr)
                .await?
                .head
        };
        if final_pr.head != car.head
            || final_pr.state != "open"
            || final_pr.draft
            || final_ahead != ahead
            || gate::main_head(gh, settings, repo).await? != gate_main
        {
            return Err(Error::Invalid("train heads changed after gate".into()));
        }
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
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
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        lock.confirm("train sendback note").await?;
        bus.send(note).await?;
    }
    snapshot.train.cars[index].asked = Some(ahead.to_string());
    snapshot.train.cars[index].asked_at = snapshot
        .train
        .pending
        .as_ref()
        .and_then(|p| p.notes.first())
        .map(|n| n.created_at.clone());
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Ask the reviewer of the original clean receipt to review only the merge.
/// Persist the envelope first so a retry uses the same message ID.
#[allow(clippy::too_many_arguments)]
pub async fn request_review<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
) -> Result<()> {
    use hgl_ai_proto::{Kind, Note, Verdict};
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
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    hgl_ai_proto::check_head(&car.own).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head != car.head {
        return Err(Error::Invalid(
            "train head changed before review request".into(),
        ));
    }
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Review
            || p.pr != car.pr
            || p.from != car.own
            || p.to != car.head
            || p.notes.len() != 1
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        if car.review_asked.as_deref() == Some(car.head.as_str()) {
            return Ok(());
        }
        if !settings.gate_rules(repo).receipt {
            snapshot.train.cars[index].review_asked = Some(car.head);
            write(bus, repo, lock, snapshot).await?;
            return Ok(());
        }
        let issue =
            crate::state::issue_from_branch(&pr.branch, &settings.branch_prefix).unwrap_or(car.pr);
        let authors = crate::state::author_families(&bus.trees().await?, repo, &pr.branch, issue);
        let hosts = bus.hosts().await?;
        let receipts = crate::gate::receipts(bus, settings, repo, car.pr).await?;
        // Coordinator routing and the train share review requests. Do not
        // start another review tree for a request or authenticated receipt
        // already recorded at this head.
        let mut from = 1;
        let mut routed = receipts.iter().any(|r| {
            r.receipt.head == car.head
                && r.sender == r.receipt.reviewer.as_str()
                && crate::state::reviewer_family_matches(&hosts, &r.receipt) == Some(true)
        });
        while !routed {
            let (notes, last) = bus.read_note_history_page_with_ids(from, 1000).await?;
            routed = notes.iter().any(|(item, _)| {
                let n = &item.note;
                n.kind == Kind::Review
                    && (n.sender == settings.controller || n.sender == settings.coord_seat)
                    && n.repo.as_deref() == Some(repo)
                    && n.issue == car.pr
                    && n.head.as_deref() == Some(car.head.as_str())
            });
            match last {
                Some(seq) => from = seq + 1,
                None => break,
            }
        }
        if routed {
            snapshot.train.cars[index].review_asked = Some(car.head);
            write(bus, repo, lock, snapshot).await?;
            return Ok(());
        }
        let receipt = receipts
            .iter()
            .rev()
            .find(|r| {
                r.receipt.head == car.own
                    && r.sender == r.receipt.reviewer.as_str()
                    && r.receipt.verdict == Verdict::Clean
                    && !authors.contains(&r.receipt.family)
                    && crate::state::reviewer_family_matches(&hosts, &r.receipt) == Some(true)
            })
            .ok_or_else(|| {
                Error::Invalid("no independent authenticated clean receipt at original head".into())
            })?;
        let body = format!(
            "[{}] Review: {}#{} at {}\n\nReview only the merge and its resolution since {}.\n",
            settings.controller_runtime, repo, car.pr, car.head, car.own
        );
        let mut note = Note::new(
            settings.controller.clone(),
            receipt.receipt.reviewer.clone(),
            Kind::Review,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Review,
            pr: car.pr,
            from: car.own.clone(),
            to: car.head.clone(),
            notes: vec![note],
            result: None,
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != car.head || latest.state != "open" || latest.draft {
        return Err(Error::Invalid(
            "train head changed before review request".into(),
        ));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train merge-only review note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    snapshot.train.cars[index].review_asked = Some(car.head);
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Adopt an author's Ready after the train's merge-only sendback, only after
/// re-reading the exact head and checking its commit ancestry.
#[allow(clippy::too_many_arguments)]
pub async fn adopt_author<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    info: &crate::table::PrInfo,
    url: &str,
) -> Result<bool> {
    use crate::{bot::NoteState, gate};
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    if snapshot.train.pending.is_some() {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    let Some(ahead) = car.asked.as_deref() else {
        return Ok(false);
    };
    if info.row.repo != repo
        || info.row.number != car.pr
        || info.row.draft
        || info.row.head == car.head
        || !matches!(info.note, Some(NoteState::Ready | NoteState::Approved))
    {
        return Ok(false);
    }
    // The batch orders authenticated GitHub comments and clears Ready on the
    // sendback. Its mark is for this exact new head, on GitHub's clock.
    if info.ready_at.is_none() {
        return Ok(false);
    }
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head != info.row.head {
        return Err(Error::Invalid(
            "train head changed before author adoption".into(),
        ));
    }
    if !history::author_merge_valid_with_token(
        url,
        &car.own,
        &car.head,
        &pr.head,
        ahead,
        gh.git_read_token(),
    )
    .await?
    {
        return Ok(false);
    }
    // Confirm the current head again after fetching Git history, before recording it.
    let latest = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != pr.head || latest.state != "open" || latest.draft {
        return Err(Error::Invalid(
            "train head changed before author adoption".into(),
        ));
    }
    let saved = &mut snapshot.train.cars[index];
    saved.head = pr.head;
    saved.ahead = Some(ahead.to_string());
    saved.merge = Some(MergeKind::Author);
    saved.asked = None;
    saved.asked_at = None;
    saved.review_asked = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(true)
}

/// Fail closed if a landing record exists or cannot be read. The caller holds the
/// same repository lock used by landing while this check and removal run.
pub(crate) async fn check_removal(bus: &Bus, repo: &str, pr: u64, lock: &LandLock) -> Result<()> {
    lock.confirm("train landing-record check").await?;
    if crate::progress::record_exists(bus, repo, pr).await? {
        return Err(Error::Invalid(
            "train car has a landing record or its state is unavailable".into(),
        ));
    }
    Ok(())
}

/// Construct a bounded GitHub link without using untrusted API-provided URLs.
fn pr_link(settings: &crate::Settings, repo: &str, pr: u64) -> Result<String> {
    key(repo)?;
    let owner = &settings.owner;
    if owner.is_empty()
        || owner.len() > 39
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::Invalid("invalid GitHub owner".into()));
    }
    Ok(format!("https://github.com/{owner}/{repo}/pull/{pr}"))
}

fn following_summary(cars: &[Car]) -> String {
    if cars.is_empty() {
        return "none".into();
    }
    let mut text = cars
        .iter()
        .take(40)
        .map(|c| format!("#{}", c.pr))
        .collect::<Vec<_>>()
        .join(", ");
    if cars.len() > 40 {
        text.push_str(&format!(", and {} more", cars.len() - 40));
    }
    text
}

/// Record a failed car leaving. The generic reason avoids echoing untrusted
/// check names, titles or log text into a comment or a bus note.
#[allow(clippy::too_many_arguments)]
pub async fn leave_failed<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    inspector: &I,
) -> Result<()> {
    use crate::{bot, exec, gate};
    use hgl_ai_proto::{Kind, Note};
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
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let first = format!(
        "[{}] Train: {}#{} at {} gate blocked",
        settings.controller_runtime, repo, car.pr, car.head
    );
    let behind = following_summary(&snapshot.train.cars[index + 1..]);
    // TODO(https://github.com/hhenson/hgl-ai/issues/248): show the structured safe reason.
    let body = format!(
        "{first}\n\nThe gate returned a non-retryable BLOCKED result. The train will remove this car if the gate remains blocked; inspect the gate for details. Cars to rebuild: {}.\n{}\n",
        behind,
        pr_link(settings, repo, car.pr)?
    );
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Leave
            || p.pr != car.pr
            || p.from != car.head
            || p.notes.len() != 1
            || p.notes[0].body != body
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let main = gate::main_head(gh, settings, repo).await?;
        let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if pr.state != "open" || pr.draft || pr.merged || pr.head != car.head {
            return Err(Error::Invalid("train head changed before removal".into()));
        }
        if !matches!(inspector.inspect(&car).await?, CarGate::Failed(_))
            || gate::main_head(gh, settings, repo).await? != main
            || gate::fetch_pr(gh, settings, repo, car.pr).await?.head != car.head
        {
            return Err(Error::Invalid(
                "gate or train head changed before removal".into(),
            ));
        }
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body.clone(),
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Leave,
            pr: car.pr,
            from: car.head.clone(),
            to: main,
            notes: vec![note],
            result: None,
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let path = format!(
        "repos/{}/issues/{}/comments?per_page=100",
        settings.full(repo),
        car.pr
    );
    let has = |v: Vec<serde_json::Value>| {
        let comments = v.iter().map(bot::Comment::from_rest).collect::<Vec<_>>();
        bot::by_note_authors(&comments, &settings.note_authors)
            .iter()
            .any(|c| c.body.lines().next() == Some(first.as_str()))
    };
    if !has(exec::get_list(gh, &path).await?) {
        let p = snapshot.train.pending.as_ref().expect("intent recorded");
        let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if current.head != car.head
            || current.state != "open"
            || current.draft
            || gate::main_head(gh, settings, repo).await? != p.to
            || !matches!(inspector.inspect(&car).await?, CarGate::Failed(_))
        {
            return Err(Error::Invalid(
                "gate or train head changed before removal comment".into(),
            ));
        }
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        lock.confirm("train removal comment").await?;
        exec::write(
            gh,
            "POST",
            &format!("repos/{}/issues/{}/comments", settings.full(repo), car.pr),
            &[("body", &body)],
        )
        .await?;
        if !has(exec::get_list(gh, &path).await?) {
            return Err(Error::Invalid(
                "train removal comment not yet visible".into(),
            ));
        }
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train removal note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    snapshot.train.left.push(Left {
        pr: car.pr,
        why: "gate blocked".into(),
        at: hgl_ai_proto::utc_now_stamp(),
    });
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Remove a car that became draft, closed or merged when it has no landing record.
#[allow(clippy::too_many_arguments)]
pub async fn retire_inactive<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    url: &str,
) -> Result<()> {
    use crate::gate;
    use hgl_ai_proto::{Kind, Note};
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
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let state_of = |pr: &gate::Pr| {
        if pr.merged {
            Some("merged")
        } else if pr.state == "closed" {
            Some("closed")
        } else if pr.draft {
            Some("draft")
        } else {
            None
        }
    };
    let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let state = state_of(&pr).ok_or_else(|| Error::Invalid("train car is still open".into()))?;
    // A landed predecessor needs no rebuild only when its exact head is
    // actually present on the current main branch.
    let landed = state == "merged"
        && history::predict_with_token(
            url,
            &gate::main_head(gh, settings, repo).await?,
            &car.head,
            gh.git_read_token(),
        )
        .await?
            == history::Prediction::Contained;
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Retire
            || p.pr != car.pr
            || p.from != car.head
            || p.result.as_deref() != Some(state)
            || p.notes.len() != 1
            || p.notes[0].head.as_deref() != Some(pr.head.as_str())
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let main = gate::main_head(gh, settings, repo).await?;
        let behind = following_summary(&snapshot.train.cars[index + 1..]);
        let body = format!(
            "[{}] Train: {}#{} at {} left ({state}).\n\nCars to rebuild: {}.\n",
            settings.controller_runtime, repo, car.pr, car.head, behind
        );
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(pr.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Retire,
            pr: car.pr,
            from: car.head.clone(),
            to: main,
            notes: vec![note],
            result: Some(state.to_string()),
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot.train.pending.as_ref().expect("intent recorded");
    let current = gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if current.head != pr.head
        || state_of(&current) != Some(state)
        || gate::main_head(gh, settings, repo).await? != pending.to
    {
        return Err(Error::Invalid("train state changed before removal".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train inactive car note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    if !landed {
        for following in &mut snapshot.train.cars[index..] {
            following.rebuild = true;
        }
    }
    snapshot.train.left.push(Left {
        pr: car.pr,
        why: state.to_string(),
        at: hgl_ai_proto::utc_now_stamp(),
    });
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Retire a follower whose commits cannot be safely reset, without changing its branch.
#[allow(clippy::too_many_arguments)]
async fn leave_without_comment(
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
    op: Operation,
) -> Result<()> {
    let car = snapshot
        .train
        .cars
        .get(index)
        .cloned()
        .ok_or_else(|| Error::Invalid("train car missing".into()))?;
    check_removal(bus, repo, car.pr, lock).await?;
    let reason = match op {
        Operation::RebuildLeave => "unsafe rebuild",
        Operation::ExternalLeave => "external sendback or block",
        _ => return Err(Error::Invalid("invalid departure".into())),
    };
    if snapshot.train.pending.is_none() {
        let mut note = hgl_ai_proto::Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            hgl_ai_proto::Kind::Note,
            format!(
                "[{}] Train: {}#{} left ({reason}).\n",
                settings.controller_runtime, repo, car.pr
            ),
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(car.head.clone());
        snapshot.train.pending = Some(Pending {
            op,
            pr: car.pr,
            from: car.head.clone(),
            to: car.own.clone(),
            notes: vec![note],
            result: None,
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let pending = snapshot.train.pending.as_ref().expect("intent recorded");
    if pending.op != op
        || pending.pr != car.pr
        || pending.from != car.head
        || pending.notes.len() != 1
    {
        return Err(Error::Invalid("another train operation is pending".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train rebuild departure note").await?;
    bus.send(&pending.notes[0]).await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    snapshot.train.left.push(Left {
        pr: car.pr,
        why: reason.into(),
        at: hgl_ai_proto::utc_now_stamp(),
    });
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// A changed branch that is not the requested merge leaves the train without
/// rewriting the author's branch. Following cars must be rebuilt.
#[allow(clippy::too_many_arguments)]
pub async fn retire_moved<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    index: usize,
) -> Result<()> {
    use hgl_ai_proto::{Kind, Note};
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
    check_removal(bus, repo, car.pr, lock).await?;
    hgl_ai_proto::check_head(&car.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    hgl_ai_proto::check_head(&pr.head).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
    if pr.state != "open" || pr.draft || pr.merged || pr.head == car.head {
        return Err(Error::Invalid(
            "train car state changed before removal".into(),
        ));
    }
    let main = crate::gate::main_head(gh, settings, repo).await?;
    if let Some(p) = &snapshot.train.pending {
        if p.op != Operation::Moved
            || p.pr != car.pr
            || p.from != car.head
            || p.to != pr.head
            || p.result.as_deref() != Some(main.as_str())
            || p.notes.len() != 1
        {
            return Err(Error::Invalid("another train operation is pending".into()));
        }
    } else {
        let behind = following_summary(&snapshot.train.cars[index + 1..]);
        let body = format!(
            "[{}] Train: {}#{} left after its branch changed.\n\nCars to rebuild: {}.\n",
            settings.controller_runtime, repo, car.pr, behind
        );
        let mut note = Note::new(
            settings.controller.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        note.repo = Some(repo.to_string());
        note.issue = car.pr;
        note.head = Some(pr.head.clone());
        snapshot.train.pending = Some(Pending {
            op: Operation::Moved,
            pr: car.pr,
            from: car.head.clone(),
            to: pr.head.clone(),
            notes: vec![note],
            result: Some(main.clone()),
            tree: None,
        });
        write(bus, repo, lock, snapshot).await?;
    }
    let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    if latest.head != pr.head
        || latest.state != "open"
        || latest.draft
        || crate::gate::main_head(gh, settings, repo).await? != main
    {
        return Err(Error::Invalid("train branch changed before removal".into()));
    }
    if hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train changed car note").await?;
    bus.send(
        &snapshot
            .train
            .pending
            .as_ref()
            .expect("intent recorded")
            .notes[0],
    )
    .await?;
    check_removal(bus, repo, car.pr, lock).await?;
    snapshot.train.cars.remove(index);
    for following in &mut snapshot.train.cars[index..] {
        following.rebuild = true;
    }
    snapshot.train.left.push(Left {
        pr: car.pr,
        why: "head changed".into(),
        at: car.ready_at,
    });
    snapshot.train.pending = None;
    write(bus, repo, lock, snapshot).await?;
    Ok(())
}

/// Settle a previously recorded operation before the train makes another decision.
/// Returns false when there is no pending operation.
pub async fn resume<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    url: &str,
) -> Result<bool> {
    let Some(pending) = snapshot.train.pending.clone() else {
        return Ok(false);
    };
    let index = snapshot
        .train
        .cars
        .iter()
        .position(|car| car.pr == pending.pr)
        .ok_or_else(|| Error::Invalid("pending train car is missing".into()))?;
    if pending.op == Operation::Merge {
        let car = snapshot.train.cars[index].clone();
        let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
        let remote = history::branch_head(url, &pr.branch, gh.git_read_token()).await?;
        let Some(remote) = remote else {
            return Ok(true);
        };
        if remote == pending.from {
            if pending.result.is_some() {
                return Ok(true);
            }
            // The branch read is authoritative, but allow an in-flight POST a
            // bounded interval to become visible before cancelling its intent.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            lock.confirm("train merge settlement").await?;
            if history::branch_head(url, &pr.branch, gh.git_read_token())
                .await?
                .as_deref()
                == Some(pending.from.as_str())
            {
                snapshot.train.pending = None;
                write(bus, repo, lock, snapshot).await?;
            }
            return Ok(true);
        }
        let result = pending.result.as_deref().unwrap_or(&remote);
        hgl_ai_proto::check_head(result).map_err(|_| Error::Invalid("invalid commit ID".into()))?;
        let commit = crate::exec::get(
            gh,
            &format!("repos/{}/git/commits/{result}", settings.full(repo)),
        )
        .await?;
        let parents = commit.get("parents").and_then(serde_json::Value::as_array);
        let matches = commit
            .pointer("/tree/sha")
            .and_then(serde_json::Value::as_str)
            == pending.tree.as_deref()
            && parents.is_some_and(|p| {
                p.len() == 2
                    && p[0]["sha"].as_str() == Some(pending.from.as_str())
                    && p[1]["sha"].as_str() == Some(pending.to.as_str())
            });
        if !matches && pending.result.is_none() {
            return Ok(true);
        }
        let saved = &mut snapshot.train.cars[index];
        if matches && pending.result.is_some() {
            saved.tool_merges.push(ToolMerge {
                from: pending.from.clone(),
                ahead: pending.to.clone(),
                head: result.to_string(),
            });
        } else {
            saved.unproven = true;
            if !matches {
                saved.rebuild = true;
            }
        }
        saved.head = result.to_string();
        saved.ahead = Some(pending.to.clone());
        saved.merge.get_or_insert(MergeKind::Tool);
        snapshot.train.pending = None;
        write(bus, repo, lock, snapshot).await?;
        return Ok(true);
    }
    // Cancel intents that can no longer be performed. An already-visible
    // comment must instead be finished with its original durable envelopes.
    let car = snapshot.train.cars[index].clone();
    let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
    let open = pr.state == "open" && !pr.draft && !pr.merged;
    let prior_pr = index.checked_sub(1).map(|i| snapshot.train.cars[i].pr);
    let ahead = async move {
        if let Some(prior_pr) = prior_pr {
            let p = crate::gate::fetch_pr(gh, settings, repo, prior_pr).await?;
            Ok(if p.state == "open" && !p.draft && !p.merged {
                p.head
            } else {
                String::new()
            })
        } else {
            crate::gate::main_head(gh, settings, repo).await
        }
    };
    let stale = match pending.op {
        Operation::Merge => unreachable!("merge settled above"),
        Operation::Reset => !open || (pr.head != pending.from && pr.head != pending.to),
        Operation::Review => !open || pr.head != pending.to,
        Operation::RebuildLeave | Operation::ExternalLeave => false,
        Operation::Moved => {
            !open
                || pr.head != pending.to
                || crate::gate::main_head(gh, settings, repo).await?
                    != pending.result.as_deref().unwrap_or("")
        }
        Operation::Retire => {
            let state = if pr.merged {
                "merged"
            } else if pr.state == "closed" {
                "closed"
            } else if pr.draft {
                "draft"
            } else {
                "open"
            };
            pending.notes.first().and_then(|n| n.head.as_deref()) != Some(pr.head.as_str())
                || pending.result.as_deref() != Some(state)
                || crate::gate::main_head(gh, settings, repo).await? != pending.to
        }
        Operation::Sendback | Operation::Leave => {
            let path = format!(
                "repos/{}/issues/{}/comments?per_page=100",
                settings.full(repo),
                car.pr
            );
            let comments: Vec<_> = crate::exec::get_list(gh, &path)
                .await?
                .iter()
                .map(crate::bot::Comment::from_rest)
                .collect();
            let first = pending.notes.first().and_then(|n| n.body.lines().next());
            let posted = crate::bot::by_note_authors(&comments, &settings.note_authors)
                .iter()
                .any(|comment| first.is_some() && comment.body.lines().next() == first);
            if posted {
                false
            } else if !open || pr.head != car.head {
                true
            } else if pending.op == Operation::Sendback {
                if ahead.await? != pending.to {
                    true
                } else {
                    let inspector = GateAdapter {
                        gh,
                        settings,
                        bus,
                        repo,
                    };
                    !matches!(
                        inspector.inspect(&car).await?,
                        CarGate::Ready | CarGate::Position
                    )
                }
            } else if crate::gate::main_head(gh, settings, repo).await? != pending.to {
                true
            } else {
                let inspector = GateAdapter {
                    gh,
                    settings,
                    bus,
                    repo,
                };
                !matches!(inspector.inspect(&car).await?, CarGate::Failed(_))
            }
        }
    };
    if stale {
        snapshot.train.pending = None;
        write(bus, repo, lock, snapshot).await?;
        return Ok(true);
    }
    match pending.op {
        Operation::Merge => {
            let inspector = GateAdapter {
                gh,
                settings,
                bus,
                repo,
            };
            merge_car(
                gh,
                settings,
                bus,
                repo,
                lock,
                snapshot,
                index,
                &pending.to,
                url,
                false,
                &inspector,
            )
            .await?;
        }
        Operation::Reset => {
            rebuild_reset(gh, settings, bus, repo, lock, snapshot, index, url).await?
        }
        Operation::Sendback => {
            let inspector = GateAdapter {
                gh,
                settings,
                bus,
                repo,
            };
            sendback(
                gh,
                settings,
                bus,
                repo,
                lock,
                snapshot,
                index,
                &pending.to,
                &inspector,
            )
            .await?
        }
        Operation::Review => request_review(gh, settings, bus, repo, lock, snapshot, index).await?,
        Operation::RebuildLeave | Operation::ExternalLeave => {
            leave_without_comment(settings, bus, repo, lock, snapshot, index, pending.op).await?
        }
        Operation::Moved => retire_moved(gh, settings, bus, repo, lock, snapshot, index).await?,
        Operation::Retire => {
            retire_inactive(gh, settings, bus, repo, lock, snapshot, index, url).await?
        }
        Operation::Leave => {
            let inspector = GateAdapter {
                gh,
                settings,
                bus,
                repo,
            };
            leave_failed(gh, settings, bus, repo, lock, snapshot, index, &inspector).await?;
        }
    }
    Ok(true)
}

/// Gate classification used by the train driver. The gate remains authoritative;
/// the train never interprets checks or receipts itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarGate {
    Ready,
    Wait,
    Position,
    Failed(String),
}

pub trait Inspect: Sync {
    fn inspect(&self, car: &Car) -> impl std::future::Future<Output = Result<CarGate>> + Send;
}

async fn external_departure<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
    car: &Car,
) -> Result<bool> {
    let path = format!(
        "repos/{}/issues/{}/comments?per_page=100",
        settings.full(repo),
        car.pr
    );
    let raw = crate::exec::get_list(gh, &path).await?;
    let comments: Vec<_> = raw.iter().map(crate::bot::Comment::from_rest).collect();
    let latest = crate::bot::by_note_authors(&comments, &settings.note_authors)
        .into_iter()
        .filter(|c| {
            c.body
                .lines()
                .next()
                .map(str::trim)
                .and_then(crate::bot::note_header)
                .is_some()
        })
        .max_by(|a, b| a.created_at.cmp(&b.created_at));
    let Some(comment) = latest else {
        return Ok(false);
    };
    let first = comment.body.lines().next().unwrap_or_default().trim();
    let Some((state, _)) = crate::bot::note_header(first) else {
        return Ok(false);
    };
    let prefix = format!(
        "[{}] Sent back: {}#{} at ",
        settings.controller_runtime, repo, car.pr
    );
    let own = first
        .strip_prefix(&prefix)
        .and_then(|rest| rest.split_once(" merge "))
        .is_some_and(|(head, ahead)| {
            hgl_ai_proto::check_head(head).is_ok() && hgl_ai_proto::check_head(ahead).is_ok()
        });
    Ok(matches!(state, crate::bot::NoteState::Blocked)
        || (state == crate::bot::NoteState::Sendback && !own))
}

/// Advance existing cars from front to back. Returns after a durable action so the
/// next invocation first reconciles its read-back. It never lands a car.
#[allow(clippy::too_many_arguments)]
pub async fn step_existing<G: crate::exec::Gh, I: Inspect>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    lock: &LandLock,
    snapshot: &mut Snapshot,
    inspector: &I,
    infos: &[crate::table::PrInfo],
    url: &str,
    dry_run: bool,
) -> Result<Vec<String>> {
    key(repo)?;
    if lock.name() != hgl_ai_proto::land_lock_key(repo) {
        return Err(Error::Invalid("wrong landing lock for train".into()));
    }
    if let Some(p) = snapshot.train.pending.clone() {
        if !dry_run {
            resume(gh, settings, bus, repo, lock, snapshot, url).await?;
        }
        return Ok(vec![format!(
            "#{}: {} pending {:?}",
            p.pr,
            if dry_run {
                "would settle"
            } else {
                "settled or waiting for"
            },
            p.op
        )]);
    }
    let mut lines = Vec::new();
    for index in 0..snapshot.train.cars.len() {
        let car = snapshot.train.cars[index].clone();
        let pr = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
        if pr.head != car.head {
            let remote = history::branch_head(url, &pr.branch, gh.git_read_token()).await?;
            if remote.as_deref() != Some(pr.head.as_str()) {
                lines.push(format!("#{}: waiting for PR head read-back", car.pr));
                break;
            }
        }
        if pr.state != "open" || pr.draft || pr.merged {
            if dry_run {
                lines.push(format!("#{}: would leave (inactive)", car.pr));
            } else {
                retire_inactive(gh, settings, bus, repo, lock, snapshot, index, url).await?;
                lines.push(format!("#{}: left (inactive)", car.pr));
            }
            break;
        }
        if pr.head != car.head {
            let info = infos
                .iter()
                .find(|i| i.row.repo == repo && i.row.number == car.pr);
            let merge_only = match &car.asked {
                Some(ahead) => {
                    history::author_merge_valid_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &pr.head,
                        ahead,
                        gh.git_read_token(),
                    )
                    .await?
                }
                None => false,
            };
            if merge_only {
                if !dry_run
                    && let Some(info) = info
                    && adopt_author(gh, settings, bus, repo, lock, snapshot, index, info, url)
                        .await?
                {
                    lines.push(format!("#{}: adopted author merge", car.pr));
                } else {
                    lines.push(format!("#{}: waiting for author Ready", car.pr));
                }
            } else if dry_run {
                lines.push(format!("#{}: would leave after branch change", car.pr));
            } else {
                retire_moved(gh, settings, bus, repo, lock, snapshot, index).await?;
                lines.push(format!("#{}: left after branch change", car.pr));
            }
            break;
        }
        let blocked = infos
            .iter()
            .find(|i| i.row.repo == repo && i.row.number == car.pr)
            .is_some_and(|i| {
                matches!(
                    i.note,
                    Some(crate::bot::NoteState::Blocked | crate::bot::NoteState::Sendback)
                )
            });
        if blocked && external_departure(gh, settings, repo, &car).await? {
            let latest = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
            if latest.head != car.head || latest.state != "open" || latest.draft || latest.merged {
                return Err(Error::Invalid(
                    "train head changed before external departure".into(),
                ));
            }
            if !dry_run {
                leave_without_comment(
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    Operation::ExternalLeave,
                )
                .await?;
            }
            lines.push(format!(
                "#{}: {} external sendback or block",
                car.pr,
                if dry_run {
                    "would leave after"
                } else {
                    "left after"
                }
            ));
            break;
        }
        if car.rebuild {
            let proven = !car.unproven
                && history::reset_proven_with_token(
                    url,
                    &car.own,
                    &car.head,
                    &car.tool_merges,
                    gh.git_read_token(),
                )
                .await?;
            if dry_run {
                lines.push(format!(
                    "#{}: {}",
                    car.pr,
                    if proven {
                        "would reset"
                    } else {
                        "would leave (unsafe rebuild)"
                    }
                ));
            } else if proven {
                rebuild_reset(gh, settings, bus, repo, lock, snapshot, index, url).await?;
                lines.push(format!("#{}: reset pending read-back", car.pr));
            } else {
                leave_without_comment(
                    settings,
                    bus,
                    repo,
                    lock,
                    snapshot,
                    index,
                    Operation::RebuildLeave,
                )
                .await?;
                lines.push(format!("#{}: left (unsafe rebuild)", car.pr));
            }
            break;
        }
        // A non-retryable gate failure removes a car before any branch build.
        if matches!(inspector.inspect(&car).await?, CarGate::Failed(_)) {
            if dry_run {
                lines.push(format!("#{}: would leave after gate failure", car.pr));
            } else {
                leave_failed(gh, settings, bus, repo, lock, snapshot, index, inspector).await?;
                lines.push(format!("#{}: left after gate failure", car.pr));
            }
            break;
        }
        if car.asked.is_some() {
            lines.push(format!("#{}: waiting for author", car.pr));
            break;
        }
        let ahead = if index == 0 {
            crate::gate::main_head(gh, settings, repo).await?
        } else {
            snapshot.train.cars[index - 1].head.clone()
        };
        match merge_car(
            gh, settings, bus, repo, lock, snapshot, index, &ahead, url, dry_run, inspector,
        )
        .await?
        {
            history::Prediction::Clean(_) => {
                lines.push(format!(
                    "#{}: {} merge",
                    car.pr,
                    if dry_run {
                        "would make"
                    } else {
                        "made or awaiting"
                    }
                ));
                if dry_run {
                    break;
                }
                // GitHub may show the new head immediately. Settle its intent before
                // using it as the next car's predecessor; otherwise retry next pass.
                match resume(gh, settings, bus, repo, lock, snapshot, url).await {
                    Ok(_)
                        if snapshot.train.pending.is_none()
                            && snapshot.train.cars[index].head != car.head =>
                    {
                        let current = crate::gate::fetch_pr(gh, settings, repo, car.pr).await?;
                        if current.head != snapshot.train.cars[index].head {
                            lines.push(format!("#{}: waiting for PR head read-back", car.pr));
                            break;
                        }
                        continue;
                    }
                    Ok(_) if snapshot.train.pending.is_none() => break,
                    Ok(_) => break,
                    Err(Error::Invalid(message))
                        if message == "waiting for train merge read-back" =>
                    {
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
            history::Prediction::Conflict => {
                if !dry_run {
                    sendback(
                        gh, settings, bus, repo, lock, snapshot, index, &ahead, inspector,
                    )
                    .await?;
                }
                lines.push(format!(
                    "#{}: {} merge-only sendback",
                    car.pr,
                    if dry_run { "would send" } else { "sent" }
                ));
                break;
            }
            history::Prediction::Contained => {
                if car.merge == Some(MergeKind::Author)
                    && car.review_asked.as_deref() != Some(car.head.as_str())
                {
                    if !dry_run {
                        request_review(gh, settings, bus, repo, lock, snapshot, index).await?;
                    }
                    lines.push(format!(
                        "#{}: {} merge-only review",
                        car.pr,
                        if dry_run {
                            "would request"
                        } else {
                            "requested"
                        }
                    ));
                    break;
                }
                match inspector.inspect(&car).await? {
                    CarGate::Ready => lines.push(format!("#{}: built", car.pr)),
                    CarGate::Wait => {
                        // Waiting holds the front from landing, but does not stop
                        // building cars already behind it.
                        lines.push(format!("#{}: gate waiting", car.pr));
                    }
                    CarGate::Position => {
                        lines.push(format!("#{}: gate reports position changed", car.pr));
                        break;
                    }
                    CarGate::Failed(_) => {
                        if dry_run {
                            lines.push(format!("#{}: would leave after gate failure", car.pr));
                        } else {
                            leave_failed(gh, settings, bus, repo, lock, snapshot, index, inspector)
                                .await?;
                            lines.push(format!("#{}: left after gate failure", car.pr));
                        }
                        break;
                    }
                }
            }
        }
    }
    Ok(lines)
}

async fn ready_candidates<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    repo: &str,
) -> Result<(Vec<crate::table::PrInfo>, Vec<crate::candidates::Candidate>)> {
    use crate::{bot::NoteState, candidates, coord};
    let (infos, _, unavailable) = coord::round(gh, settings).await?;
    if unavailable.iter().any(|r| r == repo) {
        return Err(Error::Invalid(
            "repository unavailable in coordinator batch".into(),
        ));
    }
    // TODO(https://github.com/hhenson/hgl-ai/issues/141): accept authenticated Ready notes.
    // A Ready comment has been filtered to configured note authors by the batch.
    let mut ready = infos
        .iter()
        .filter(|i| i.row.repo == repo && !i.row.draft)
        .filter_map(|i| {
            let note = i
                .note
                .filter(|n| matches!(n, NoteState::Ready | NoteState::Approved))?;
            Some(candidates::Candidate {
                repo: repo.to_string(),
                number: i.row.number,
                head: i.row.head.clone(),
                note,
                ready_at: i.ready_at.as_deref().and_then(crate::table::parse_time)?,
                url: i.url.clone(),
            })
        })
        .collect::<Vec<_>>();
    ready.sort_by_key(|c| c.ready_at);
    Ok((infos, ready))
}

/// Run one non-landing train pass, with the repository landing lock covering all
/// state reads, decisions, and writes. A dry run takes no lease and writes nothing.
pub async fn step<G: crate::exec::Gh>(
    gh: &G,
    settings: &crate::Settings,
    bus: &Bus,
    repo: &str,
    url: &str,
    dry_run: bool,
) -> Result<Vec<String>> {
    use crate::{gate, lock::holder};
    use std::time::Duration;
    key(repo)?;
    if !settings.train_allowed(repo) {
        return Err(Error::Invalid(
            "train is not allowed for this repository".into(),
        ));
    }
    if bus
        .state_get(crate::state::KEY_HOLD)
        .await?
        .is_some_and(|entry| crate::table::hold_active(&entry.value, chrono::Utc::now()))
    {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    let gate = GateAdapter {
        gh,
        settings,
        bus,
        repo,
    };
    if dry_run {
        let snapshot = read(bus, repo).await?;
        let mut lines = Vec::new();
        if let Some(p) = snapshot.train.pending {
            lines.push(format!("#{}: pending {:?}", p.pr, p.op));
            return Ok(lines);
        }
        let main = gate::main_head(gh, settings, repo).await?;
        let (infos, ready) = ready_candidates(gh, settings, repo).await?;
        let departures = snapshot.train.left.clone();
        let existing = snapshot
            .train
            .cars
            .iter()
            .map(|car| car.pr)
            .collect::<std::collections::HashSet<_>>();
        let order = snapshot
            .train
            .cars
            .iter()
            .map(|car| car.pr)
            .collect::<Vec<_>>();
        let mut stopped_at = None;
        let mut cars: Vec<(u64, String)> = Vec::new();
        for (index, car) in snapshot.train.cars.into_iter().enumerate() {
            let pr = gate::fetch_pr(gh, settings, repo, car.pr).await?;
            if pr.head != car.head
                && history::branch_head(url, &pr.branch, gh.git_read_token())
                    .await?
                    .as_deref()
                    != Some(pr.head.as_str())
            {
                lines.push(format!("#{}: waiting for PR head read-back", car.pr));
                stopped_at = Some(index);
                break;
            }
            if pr.state != "open" || pr.draft || pr.merged {
                lines.push(format!("#{}: would leave (inactive)", car.pr));
                stopped_at = Some(index);
                break;
            }
            if pr.head != car.head {
                let info = infos
                    .iter()
                    .find(|i| i.row.repo == repo && i.row.number == car.pr);
                let valid_ready = info.is_some_and(|i| {
                    i.row.head == pr.head
                        && i.ready_at.is_some()
                        && matches!(
                            i.note,
                            Some(crate::bot::NoteState::Ready | crate::bot::NoteState::Approved)
                        )
                });
                let valid_merge = if let Some(ahead) = &car.asked {
                    history::author_merge_valid_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &pr.head,
                        ahead,
                        gh.git_read_token(),
                    )
                    .await?
                } else {
                    false
                };
                lines.push(format!(
                    "#{}: {}",
                    car.pr,
                    if valid_ready && valid_merge {
                        "would adopt author merge"
                    } else if valid_merge {
                        "waiting for author Ready"
                    } else {
                        "would leave after branch change"
                    }
                ));
                stopped_at = Some(index);
                break;
            }
            let blocked = infos
                .iter()
                .find(|i| i.row.repo == repo && i.row.number == car.pr)
                .is_some_and(|i| {
                    matches!(
                        i.note,
                        Some(crate::bot::NoteState::Blocked | crate::bot::NoteState::Sendback)
                    )
                });
            if blocked && external_departure(gh, settings, repo, &car).await? {
                lines.push(format!(
                    "#{}: would leave after external sendback or block",
                    car.pr
                ));
                stopped_at = Some(index);
                break;
            }
            if car.rebuild {
                let proven = !car.unproven
                    && history::reset_proven_with_token(
                        url,
                        &car.own,
                        &car.head,
                        &car.tool_merges,
                        gh.git_read_token(),
                    )
                    .await?;
                lines.push(format!(
                    "#{}: {}",
                    car.pr,
                    if proven {
                        "would reset"
                    } else {
                        "would leave (unsafe rebuild)"
                    }
                ));
                stopped_at = Some(index);
                break;
            }
            if matches!(gate.inspect(&car).await?, CarGate::Failed(_)) {
                lines.push(format!("#{}: would leave after gate failure", car.pr));
                stopped_at = Some(index);
                break;
            }
            if car.asked.is_some() {
                lines.push(format!("#{}: waiting for author", car.pr));
                stopped_at = Some(index);
                break;
            }
            if car.merge == Some(MergeKind::Author)
                && car.review_asked.as_deref() != Some(car.head.as_str())
                && matches!(
                    history::predict_with_token(
                        url,
                        &car.head,
                        if index == 0 {
                            &main
                        } else {
                            &cars[index - 1].1
                        },
                        gh.git_read_token(),
                    )
                    .await?,
                    history::Prediction::Contained
                )
            {
                lines.push(format!("#{}: would request merge-only review", car.pr));
                stopped_at = Some(index);
                break;
            }
            cars.push((car.pr, car.head));
        }
        if let Some(index) = stopped_at {
            for pr in &order[index + 1..] {
                lines.push(format!("#{pr}: waiting for car ahead"));
            }
        }
        for candidate in ready {
            if existing.contains(&candidate.number)
                || !ready_after_departure(&departures, &candidate)
            {
                continue;
            }
            let Some(pr) = same_repo_pr(gh, settings, repo, candidate.number).await? else {
                continue;
            };
            if pr.state != "open" || pr.draft || pr.merged || pr.head != candidate.head {
                continue;
            }
            if !gate.approved(&candidate).await? {
                continue;
            }
            if gate::main_head(gh, settings, repo).await? != main
                || same_repo_pr(gh, settings, repo, candidate.number)
                    .await?
                    .is_none_or(|pr| pr.head != candidate.head)
            {
                continue;
            }
            lines.push(format!("#{}: would enter train", candidate.number));
            if stopped_at.is_some() {
                lines.push(format!("#{}: waiting for car ahead", candidate.number));
            } else {
                cars.push((candidate.number, candidate.head));
            }
        }
        let predictions =
            history::predict_chain_with_token(url, &main, &cars, gh.git_read_token()).await?;
        let blocked = matches!(predictions.last(), Some((_, history::Prediction::Conflict)));
        let done = predictions.len();
        for (pr, prediction) in predictions {
            lines.push(match prediction {
                history::Prediction::Contained => format!("#{pr}: built"),
                history::Prediction::Clean(_) => format!("#{pr}: would make clean merge"),
                history::Prediction::Conflict => format!("#{pr}: would send merge-only request"),
            });
        }
        if blocked {
            for (pr, _) in &cars[done..] {
                lines.push(format!("#{pr}: waiting for car ahead"));
            }
        }
        return Ok(lines);
    }
    let lock = LandLock::acquire(bus, repo, &holder(settings, "train"), Duration::ZERO).await?;
    let result = async {
        if hold_now(bus).await?.is_some() {
            return Err(Error::Locked(
                "train deferred while GitHub is on hold".into(),
            ));
        }
        let mut snapshot = read(bus, repo).await?;
        if snapshot.train.pending.is_some() {
            return step_existing(
                gh,
                settings,
                bus,
                repo,
                &lock,
                &mut snapshot,
                &gate,
                &[],
                url,
                false,
            )
            .await;
        }
        let (infos, ready) = ready_candidates(gh, settings, repo).await?;
        let revision = snapshot.revision;
        let mut lines = step_existing(
            gh,
            settings,
            bus,
            repo,
            &lock,
            &mut snapshot,
            &gate,
            &infos,
            url,
            false,
        )
        .await?;
        if snapshot.revision != revision {
            return Ok(lines);
        }
        let added = admit(
            gh,
            settings,
            bus,
            repo,
            &lock,
            &mut snapshot,
            &ready,
            &gate,
            false,
        )
        .await?;
        lines.extend(added.into_iter().map(|n| format!("#{n}: entered train")));
        Ok(lines)
    }
    .await;
    lock.release().await;
    result
}

/// Drop a car and mark every following car for rebuilding. The marks are durable so a
/// restart cannot accidentally treat a branch containing the dropped car as current.
pub async fn drop_car(bus: &Bus, repo: &str, pr: u64, dry_run: bool) -> Result<bool> {
    use std::time::Duration;
    key(repo)?;
    if dry_run {
        let snapshot = read(bus, repo).await?;
        if snapshot.train.pending.is_some() {
            return Err(Error::Invalid(
                "settle the pending train operation before dropping a car".into(),
            ));
        }
        if !snapshot.train.cars.iter().any(|car| car.pr == pr) {
            return Ok(false);
        }
        if crate::progress::record_exists(bus, repo, pr).await? {
            return Err(Error::Invalid(
                "train car has a landing record or its state is unavailable".into(),
            ));
        }
        return Ok(true);
    }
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
        check_removal(bus, repo, pr, &lock).await?;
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
    let opts = crate::land::LandOpts::default();
    for car in snapshot.train.cars {
        let result =
            crate::land::plan(gh, settings, Some(bus), repo, car.pr, &car.head, &opts).await?;
        lines.push(format!(
            "#{}{}{}{}: {} {}",
            car.pr,
            if car.unproven {
                " (unproven merge; cannot reset)"
            } else {
                ""
            },
            if car.rebuild {
                " (rebuild required)"
            } else {
                ""
            },
            if car.asked.is_some() {
                " (waiting for author)"
            } else {
                ""
            },
            result.outcome.kind().word(),
            pr_link(settings, repo, car.pr)?
        ));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn external_departure_authenticates_the_latest_note() {
        use crate::exec::fake::FakeGh;
        let settings = crate::testutil::settings();
        let head = "a".repeat(40);
        let ahead = "b".repeat(40);
        let car = Car {
            pr: 7,
            own: head.clone(),
            ready_at: String::new(),
            head: head.clone(),
            ahead: None,
            merge: None,
            asked: Some(ahead.clone()),
            asked_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        };
        let own = format!(
            "[{}] Sent back: alpha#7 at {} merge {}",
            settings.controller_runtime, head, ahead
        );
        let comment = |author: &str, body: &str| {
            serde_json::json!([{"user":{"login":author},"created_at":"2026-11-29T01:00:00Z","body":body}]).to_string()
        };
        let gh = FakeGh::default().on("comments?", &comment(&settings.note_authors[0], &own));
        assert!(
            !external_departure(&gh, &settings, "alpha", &car)
                .await
                .unwrap()
        );
        let mut reset_car = car.clone();
        reset_car.asked = None;
        let gh = FakeGh::default().on(
            "comments?",
            &comment(&settings.note_authors[0], &format!("  {own}")),
        );
        assert!(
            !external_departure(&gh, &settings, "alpha", &reset_car)
                .await
                .unwrap()
        );
        let gh = FakeGh::default().on("comments?", &comment("foreign", "[codex] Blocked: alpha#7"));
        assert!(
            !external_departure(&gh, &settings, "alpha", &car)
                .await
                .unwrap()
        );
        let gh = FakeGh::default().on(
            "comments?",
            &comment(&settings.note_authors[0], "[codex] Blocked: alpha#7"),
        );
        assert!(
            external_departure(&gh, &settings, "alpha", &car)
                .await
                .unwrap()
        );
    }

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
                    asked_at: None,
                    review_asked: None,
                    rebuild: false,
                    unproven: false,
                    tool_merges: vec![],
                }],
                pending: Some(Pending {
                    op,
                    pr: 1,
                    from: "b".repeat(40),
                    to: "c".repeat(40),
                    notes: vec![],
                    result: None,
                    tree: None,
                }),
                left: vec![],
            };
            let encoded = serde_json::to_string(&train).unwrap();
            assert_eq!(serde_json::from_str::<Train>(&encoded).unwrap(), train);
        }
    }

    #[test]
    fn admission_uses_gate_approval_and_allows_position_conflict() {
        use crate::gate::{Kind, Outcome};
        let head = "a".repeat(40);
        assert!(admits(
            &Outcome::new(Kind::Conflict, "conflict".into(), false, &head).approve()
        ));
        assert!(!admits(&Outcome::new(
            Kind::Conflict,
            "conflict".into(),
            false,
            &head
        )));
        assert!(!admits(
            &Outcome::new(Kind::Blocked, "blocked".into(), false, &head).approve()
        ));
    }

    #[test]
    fn departed_car_requires_a_new_ready_time() {
        use crate::{bot::NoteState, candidates::Candidate};
        let mut candidate = Candidate {
            repo: "alpha".into(),
            number: 7,
            head: "a".repeat(40),
            note: NoteState::Ready,
            ready_at: crate::table::parse_time("20261129T010000Z").unwrap(),
            url: String::new(),
        };
        let left = vec![Left {
            pr: 7,
            why: "gate blocked".into(),
            at: "20261129T010000Z".into(),
        }];
        assert!(!ready_after_departure(&left, &candidate));
        candidate.ready_at = crate::table::parse_time("20261129T010001Z").unwrap();
        assert!(ready_after_departure(&left, &candidate));
    }

    #[tokio::test]
    async fn only_allowed_github_authors_can_supply_ready() {
        let mut settings = crate::testutil::settings();
        settings.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        let fixture = crate::testutil::fixture("coord-batch.json");
        let allowed = crate::exec::fake::FakeGh::default().on("api graphql", &fixture);
        let (_, ready) = ready_candidates(&allowed, &settings, "alpha")
            .await
            .unwrap();
        assert!(ready.iter().any(|candidate| candidate.number == 11));
        let forged = fixture.replace("\"login\": \"octo\"", "\"login\": \"stranger\"");
        let foreign = crate::exec::fake::FakeGh::default().on("api graphql", &forged);
        let (_, ready) = ready_candidates(&foreign, &settings, "alpha")
            .await
            .unwrap();
        assert!(!ready.iter().any(|candidate| candidate.number == 11));
    }

    #[test]
    fn pr_link_refuses_untrusted_owner_text() {
        let mut settings = crate::testutil::settings();
        settings.owner = "example\nsecret".into();
        let error = pr_link(&settings, "alpha", 7).unwrap_err().to_string();
        assert!(!error.contains("secret"));
        settings.owner = "example".into();
        assert_eq!(
            pr_link(&settings, "alpha", 7).unwrap(),
            "https://github.com/example/alpha/pull/7"
        );
    }

    #[test]
    fn invalid_repository_cannot_form_a_key() {
        assert!(key("a/b").is_err());
        assert_eq!(key("hgl-ai").unwrap(), "train.hgl-ai");
    }
}
