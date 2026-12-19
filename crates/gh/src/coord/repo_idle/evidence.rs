use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use crate::forge::intake::Inventory;
use crate::routing::{class::Requirement, rotation, worker};
use crate::{Result, Settings, invalid};
use hgl_ai_bus::Bus;
use hgl_ai_config::WorkLabel;
use hgl_ai_owner::Thread;
use hgl_ai_proto::{Capability, Family, HostRecord, Role, Seat, TreeRecord, dispatch_hold::Holds};

pub(super) struct Fleet {
    pub hosts: Vec<HostRecord>,
    pub trees: Vec<TreeRecord>,
    pub caps: Vec<Capability>,
    pub holds: Holds,
    pub rotation: BTreeMap<Seat, String>,
}

impl Fleet {
    pub async fn read(bus: &Bus, s: &Settings, now: chrono::DateTime<chrono::Utc>) -> Result<Self> {
        let (hosts, trees, caps, holds) = tokio::try_join!(
            bus.hosts(),
            bus.trees_strict(),
            bus.caps_list(),
            bus.state_get(hgl_ai_proto::dispatch_hold::KEY)
        )?;
        let rotation = rotation::blocked_hosts_for(bus, s, &hosts, now).await;
        Ok(Self {
            hosts,
            trees,
            caps: caps.into_iter().map(|e| e.cell).collect(),
            holds: Holds::parse(holds.as_ref().map(|e| e.value.as_str())).map_err(invalid)?,
            rotation,
        })
    }

    /// Only idle implementors enter the report. A transferred task belongs to its current tree.
    pub fn seats(
        &self,
        s: &Settings,
        repo: &str,
        snapshot: &hgl_ai_proto::capacity::Snapshot,
        work: &crate::cap::Work,
    ) -> Seats {
        self.seats_with(s, Some(repo), |seat| {
            worker::round_limit(s, seat, snapshot, work)
        })
    }

    /// `seats` with the held-task decision supplied: `limit` names why a seat holds
    /// work, or `None`. A seat with a turn or held work is recorded in `busy`, never
    /// in `skipped`, so the intake report is unchanged. With no `repo`, no
    /// repository narrows the seats (`fleet.intake_seats`).
    pub fn seats_with(
        &self,
        s: &Settings,
        repo: Option<&str>,
        limit: impl Fn(&Seat) -> Option<String>,
    ) -> Seats {
        let mut seats = Seats::default();
        let pool = &s.implementor_pool;
        for h in &self.hosts {
            for r in &h.seats {
                if r.role != Role::Implementor || pool.exclude.contains(&r.seat) {
                    continue;
                }
                if r.turn.is_some() {
                    seats.busy.insert(r.seat.clone(), "live turn".into());
                    continue;
                }
                if let Some(why) = limit(&r.seat) {
                    seats.busy.insert(r.seat.clone(), why);
                    continue;
                }
                let reason = if let Some(hold) = self.holds.holding(&h.host, &r.seat, &s.controller)
                {
                    Some(format!("dispatch hold #{}", hold.id))
                } else if r.held.is_some() {
                    Some("bridge reports a dispatch hold".into())
                } else if !pool.seats.contains(&r.seat) || pool.max_active == 0 {
                    Some("outside the enabled implementor pool".into())
                } else if let Some(why) = self.rotation.get(&r.seat) {
                    Some(why.clone())
                } else if let Some(repo) = repo
                    && s.intake_seats
                        .get(repo)
                        .is_some_and(|allowed| !allowed.contains(&r.seat))
                {
                    Some(format!("ineligible for {repo}"))
                } else if let Err(reason) = worker::live_implementor(&r.seat, pool, &self.hosts) {
                    Some(format!("{reason:?}"))
                } else if h
                    .bridge
                    .as_ref()
                    .is_some_and(|b| b.upgrading || b.draining_since.is_some())
                {
                    Some("bridge draining".into())
                } else {
                    self.caps
                        .iter()
                        .find(|c| c.seat == r.seat && c.role == Role::Implementor)
                        .and_then(|c| c.family)
                        .filter(|f| *f != r.family)
                        .map(|family| format!("requires family {family}, serving {}", r.family))
                };
                match reason {
                    Some(reason) => {
                        seats.skipped.insert(r.seat.clone(), reason);
                    }
                    None => {
                        seats.free.insert(r.seat.clone(), r.family);
                    }
                }
            }
        }
        seats
    }
}

#[derive(Default)]
pub(super) struct Seats {
    pub free: BTreeMap<Seat, Family>,
    skipped: BTreeMap<Seat, String>,
    /// A live turn or held work, with the reason. Not part of the intake report.
    pub busy: BTreeMap<Seat, String>,
}

impl Seats {
    /// Seats that are not free, with why: a turn or held work first, then the rest.
    pub fn not_free(&self) -> BTreeMap<&Seat, &str> {
        let skipped = self.skipped.iter().map(|(s, w)| (s, w.as_str()));
        let busy = self.busy.iter().map(|(s, w)| (s, w.as_str()));
        skipped.chain(busy).collect()
    }
}

pub(super) async fn report(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    fleet: &Fleet,
    seats: &Seats,
    forge: &impl Inventory,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<String> {
    let issues = forge.unassigned(repo).await?;
    // Include assignments still in transit to a bridge, just as opening-event intake does.
    let assignments = crate::intake::assignments(bus, since).await?;
    let questions = bus.threads_strict::<Thread>().await?;
    let full = s.full(repo).to_ascii_lowercase();
    let mut by_issue = BTreeMap::<u64, Vec<String>>::new();
    for thread in &questions {
        if let Some((target, number)) = thread.open_question_issue(|repo| s.full(repo))
            && target == full
        {
            by_issue.entry(number).or_default().push(format!(
                "owner question {}",
                hgl_ai_proto::redact::single_line(&thread.id, 64)
            ));
        }
    }
    let owner_labels = s.gate_rules(repo).owner_question_labels;
    let work = s.work_labels(repo);
    let mut detail = String::new();
    let mut incompatible = BTreeMap::<&Seat, Vec<u64>>::new();
    for issue in issues {
        let n = issue.number;
        let holders = worker::live_holders(bus, &fleet.trees, &fleet.hosts, repo, n).await?;
        if !holders.is_empty()
            || assignments.contains_key(&hgl_ai_proto::TaskKey {
                repo: repo.into(),
                issue: n,
            })
        {
            continue;
        }
        let mut blockers: BTreeSet<_> = by_issue
            .remove(&n)
            .unwrap_or_default()
            .into_iter()
            .collect();
        for label in &issue.labels {
            if matches!(
                work.kind(label),
                Some(WorkLabel::Claimed | WorkLabel::Blocked | WorkLabel::PrReady)
            ) || label.eq_ignore_ascii_case("hold")
                || label.eq_ignore_ascii_case("needs-owner")
                || owner_labels.iter().any(|l| l.eq_ignore_ascii_case(label))
            {
                blockers.insert(format!(
                    "label {}",
                    hgl_ai_proto::redact::single_line(label, 80)
                ));
            }
        }
        for dep in forge.pending_dependencies(repo, n).await? {
            blockers.insert(format!("needs {}#{}", dep.full_repo, dep.number));
        }
        if let Some(requirement) =
            Requirement::parse(&issue.labels).filter(|_| !fleet.caps.is_empty())
        {
            let mut matched = false;
            for (seat, family) in &seats.free {
                if requirement.permits(&fleet.caps, seat, Role::Implementor, *family) {
                    matched = true;
                } else {
                    incompatible.entry(seat).or_default().push(n);
                }
            }
            if !matched {
                blockers.insert("no free seat meets complexity/risk".into());
            }
        }
        let class = if blockers.is_empty() {
            if issue.labels.is_empty() {
                "eligible (unlabelled)".into()
            } else {
                "eligible".into()
            }
        } else {
            blockers.into_iter().collect::<Vec<_>>().join(", ")
        };
        writeln!(detail, "{repo}#{n}: {class}").unwrap();
    }
    if detail.is_empty() {
        detail.push_str("No unassigned open issues.\n");
    }
    for (seat, family) in &seats.free {
        write!(detail, "{seat}: free ({family})").unwrap();
        if let Some(issues) = incompatible.get(seat) {
            detail.push_str(", complexity/risk excludes");
            for issue in issues {
                write!(detail, " #{issue}").unwrap();
            }
        }
        detail.push('\n');
    }
    for (seat, reason) in &seats.skipped {
        writeln!(detail, "{seat}: {reason}").unwrap();
    }
    Ok(detail)
}
