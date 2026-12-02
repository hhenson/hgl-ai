//! The handoff to the landing user contains only the target and the train revision.
//! The landing record belongs to gh land, including after an interrupted handoff.

use super::{Car, MergeKind, Pass, Snapshot, external_departure, history, read, write};
use crate::exec::Gh;
use crate::gate::{self, Kind, Pr};
use crate::intent::Lander;
use crate::land::{self, LandOpts};
use crate::landing::{self, Found, Put, Verdict};
use crate::lock::{LandLock, holder};
use crate::{Result, Settings, invalid};
use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Front {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub main: String,
    revision: u64,
}

impl Front {
    pub(super) fn new(repo: &str, car: &Car, main: String, revision: u64) -> Self {
        Self {
            repo: repo.into(),
            pr: car.pr,
            head: car.head.clone(),
            main,
            revision,
        }
    }

    pub(super) fn pass(self, dry: bool, action: &str) -> Pass {
        let lines = vec![format!(
            "#{}: {}{action}",
            self.pr,
            if dry { "would " } else { "" }
        )];
        Pass {
            lines,
            front: (!dry).then_some(self),
        }
    }

    pub(super) fn refresh_revision(&mut self, revision: u64) {
        self.revision = revision;
    }

    fn car<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a Car> {
        snapshot.train.cars.first().filter(|car| {
            snapshot.revision == self.revision
                && snapshot.train.pending.is_none()
                && car.pr == self.pr
                && car.head == self.head
        })
    }
}

/// Merges made outside gh land keep the existing inactive-car path. A logged
/// landing can be the restart between retiring the record and advancing the train.
pub(super) async fn resume_merged(bus: &Bus, repo: &str, car: &Car, pr: &Pr) -> bool {
    if !pr.merged || pr.head != car.head || pr.base != "main" {
        return false;
    }
    let (verdict, _) = landing::assess_read(
        Some(bus),
        repo,
        car.pr,
        &car.head,
        Ok(pr.clone()),
        Put::NotSent,
    )
    .await;
    !matches!(verdict, Verdict::Confirmed(_, Found::Unrecorded))
}

/// Checked on the PR read for which the intent table permits running the gate.
/// A resumed record alone is never permission to merge an open branch.
pub(crate) async fn can_land_open<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    car: &Car,
    pr: &Pr,
    main: &str,
) -> Result<bool> {
    if car.rebuild
        || car.asked.is_some()
        || pr.head != car.head
        || pr.base != "main"
        || pr.draft
        || !pr.head_is_on(&s.full(repo))
        || gate::main_head(gh, s, repo).await? != main
        || external_departure(gh, s, repo, car).await?
    {
        return Ok(false);
    }
    if car.merge == Some(MergeKind::Author)
        && car.review_asked.as_ref() != Some(&car.head)
        && !gate::has_carried_receipt(gh, s, bus, repo, car.pr, &car.head, main).await?
    {
        return Ok(false);
    }
    Ok(history::predict_position(
        &s.clone_url_for(repo),
        &car.head,
        main,
        gh.git_read_token(),
        true,
    )
    .await?
        == history::Prediction::Contained)
}

/// Execute in the landing user's configuration. Acquire the repository lock before
/// checking the handoff, and pass that very lock to the normal fenced landing.
pub async fn land_front<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    front: &Front,
    builds: Arc<gate::GateBuilds>,
    merge_until: Option<tokio::time::Instant>,
) -> Result<Kind> {
    let repo = &front.repo;
    if !s.train_allowed(repo) {
        return Err(invalid(
            "train disabled for this repository in the landing configuration (set train = true in its gate)",
        ));
    }
    if front.pr == 0 {
        return Err(invalid("invalid front pull request"));
    }
    for sha in [&front.main, &front.head] {
        hgl_ai_proto::check_head(sha).map_err(|_| invalid("invalid train landing commit"))?;
    }
    let who = holder(s, &format!("train land {repo}#{}", front.pr));
    let lock = LandLock::acquire(bus, repo, &who, Duration::ZERO).await?;
    let snapshot = match read(bus, repo).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            lock.release().await;
            return Err(error);
        }
    };
    let Some(car) = front.car(&snapshot) else {
        eprintln!("train front or queue revision changed before landing");
        lock.release().await;
        return Ok(Kind::Wait);
    };
    let opts = LandOpts {
        gate: gate::Opts {
            pinned_main: Some(front.main.as_bytes().try_into().expect("validated SHA")),
            merge_until,
            no_update: true,
            by: Lander::Coordinator,
            ..Default::default()
        },
        // The pinned gate returns its first deferral. Direct calls use the normal merge poll limit.
        timeout: crate::merge::POLL_LIMIT,
        builds: Some(builds),
        what: Some(format!("pull request #{}", car.pr)),
        ..Default::default()
    };
    let landing = Box::pin(land::land_acquired(
        gh,
        s,
        bus,
        repo,
        car.pr,
        &car.head,
        &opts,
        lock,
        Some(car),
    ))
    .await?;
    let kind = landing.outcome.kind();
    let landed = match landing.outcome.into_landed() {
        Ok(landed) => landed,
        Err(outcome) => {
            eprintln!("{}", land::status_line(&outcome.line));
            return Ok(kind);
        }
    };
    if landed.merge().head() != front.head {
        return Err(invalid("confirmed landing belongs to another train head"));
    }
    // gh land releases its lock before syncing pins. Recheck the same front and
    // revision before removing it. A restart in this gap gets Confirmed/Logged.
    #[cfg(test)]
    crate::progress::fault(bus, "train-advance").await?;
    let lock = LandLock::acquire(bus, repo, &who, Duration::ZERO).await?;
    let result = async {
        let mut snapshot = read(bus, repo).await?;
        if front.car(&snapshot).is_none() {
            return Ok(Kind::Wait);
        }
        super::check_removal(bus, repo, car.pr, &lock).await?;
        snapshot.train.cars.remove(0);
        write(bus, repo, &lock, &mut snapshot).await?;
        Ok(kind)
    }
    .await;
    lock.release().await;
    result
}
