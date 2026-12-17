//! Read-only implementation seat recommendation. This does not reserve the seat.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_config::{Config, ImplementorPool, TierModels};
use hgl_ai_proto::capacity::{Assignment, Snapshot};
use hgl_ai_proto::{
    Capability, Complexity, Family, HostRecord, Risk, Role, Seat, SeatRecord, TaskKey, Tier,
    TreeRecord,
};
use serde::Serialize;

use crate::exec::Gh;
use crate::forge::Forge;
use crate::{Result, Settings, invalid, state};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Recommendation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<String>,
    pub seat: Option<Seat>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_by: Vec<Seat>,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub seat: Seat,
    /// The live record's family and model, for preferences by model (hgl-ai#721); absent
    /// when the seat has no single live implementor record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<hgl_ai_proto::Family>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub excluded_by: Option<Exclusion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusion {
    ConfiguredExclusion,
    Sleeping,
    NoLiveRecord,
    DuplicateLiveRecords,
    WrongRole,
    Capability,
    InTurn,
    TaskLimit,
    RotationLimit,
}

type Tasks<'a> = BTreeMap<&'a TaskKey, Option<&'a str>>;

struct Availability<'a> {
    seat: &'a Seat,
    record: std::result::Result<&'a SeatRecord, Exclusion>,
    tasks: Tasks<'a>,
    rotation_blocked: bool,
}

fn inspect<'a>(
    pool: &'a ImplementorPool,
    hosts: &'a [HostRecord],
    trees: &'a [TreeRecord],
) -> Vec<Availability<'a>> {
    pool.seats
        .iter()
        .map(|seat| {
            let record = live_implementor(seat, pool, hosts);
            let tasks = if record.is_ok() {
                assigned_tasks(seat, trees)
            } else {
                BTreeMap::new()
            };
            Availability {
                seat,
                record,
                tasks,
                rotation_blocked: false,
            }
        })
        .collect()
}

fn inspect_blocked<'a>(
    pool: &'a ImplementorPool,
    hosts: &'a [HostRecord],
    trees: &'a [TreeRecord],
    blocked: &BTreeMap<Seat, String>,
) -> Vec<Availability<'a>> {
    let mut availability = inspect(pool, hosts, trees);
    for candidate in &mut availability {
        candidate.rotation_blocked = blocked.contains_key(candidate.seat);
    }
    availability
}

pub(crate) fn live_implementor<'a>(
    seat: &Seat,
    pool: &ImplementorPool,
    hosts: &'a [HostRecord],
) -> std::result::Result<&'a SeatRecord, Exclusion> {
    if pool.exclude.contains(seat) {
        return Err(Exclusion::ConfiguredExclusion);
    }
    if HostRecord::sleeping_seat(hosts, seat) {
        return Err(Exclusion::Sleeping);
    }
    let mut records = hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|s| &s.seat == seat);
    let record = records.next().ok_or(Exclusion::NoLiveRecord)?;
    if records.next().is_some() {
        return Err(Exclusion::DuplicateLiveRecords);
    }
    if record.role != Role::Implementor {
        return Err(Exclusion::WrongRole);
    }
    if record.turn.is_some() {
        return Err(Exclusion::InTurn);
    }
    Ok(record)
}

pub(crate) fn assigned_tasks<'a>(seat: &Seat, trees: &'a [TreeRecord]) -> Tasks<'a> {
    let tasks: BTreeSet<_> = trees
        .iter()
        .filter(|tree| &tree.seat == seat && !tree.review)
        .map(|tree| &tree.task)
        .collect();
    tasks
        .into_iter()
        .filter_map(|task| {
            let current = state::current_trees(trees, &task.repo, task.issue);
            let mut owned = current.into_iter().filter(|t| &t.seat == seat);
            let branch = owned.next()?.branch.as_deref();
            Some((
                task,
                branch.filter(|b| owned.all(|t| t.branch.as_deref() == Some(b))),
            ))
        })
        .collect()
}

/// The same task decision for the picker, assignment and coordinator evidence.
#[derive(Default, Clone)]
struct Waiting<'a> {
    snapshot: Option<&'a Snapshot>,
    pending: &'a [Assignment],
}

impl Waiting<'_> {
    fn limit(&self, pool: &ImplementorPool, seat: &Seat, tasks: &Tasks<'_>) -> Option<String> {
        let mut held = Vec::new();
        for (&task, &branch) in tasks {
            let mut matching = self
                .snapshot
                .and_then(|s| s.repos.get(&task.repo))
                .into_iter()
                .flat_map(|r| &r.pulls)
                .filter(|p| {
                    !p.owner
                        && (p.number == task.issue
                            || (branch.is_some() && p.branch.as_deref() == branch))
                });
            let pull = matching.next().filter(|_| matching.next().is_none());
            let why = match pull {
                Some(p) => format!(
                    "pull request #{}: {}",
                    p.number,
                    hgl_ai_proto::redact::single_line(&p.reason, 160)
                ),
                None => "no confirmed open pull request".into(),
            };
            held.push(format!("{}#{} ({why})", task.repo, task.issue));
        }
        let mut queued = BTreeSet::new();
        for a in self
            .pending
            .iter()
            .filter(|a| a.seat == *seat && !tasks.contains_key(&a.task) && queued.insert(&a.task))
        {
            held.push(format!("{}#{} (assigned)", a.task.repo, a.task.issue));
        }
        if pool.max_active == 0 {
            return Some(format!("{seat}: disabled by max_active"));
        }
        (held.len() >= pool.max_active).then(|| format!("{seat}: holds {}", held.join(", ")))
    }
}

pub(crate) fn round_limit(
    s: &Settings,
    seat: &Seat,
    snapshot: &Snapshot,
    work: &crate::cap::Work,
) -> Option<String> {
    Waiting {
        snapshot: Some(snapshot),
        pending: &work.pending,
    }
    .limit(
        &s.implementor_pool,
        seat,
        &assigned_tasks(seat, &work.trees),
    )
}

/// Pick in pool order, preferring a tier only when enabled.
fn pick(
    labels: &[String],
    capabilities: &[Capability],
    availability: &[Availability<'_>],
    waiting: &Waiting<'_>,
    pool: &ImplementorPool,
    models: &BTreeMap<Family, TierModels>,
) -> Recommendation {
    let requirement = super::class::Requirement::parse(labels).filter(|_| !capabilities.is_empty());
    let complex = requirement.map_or_else(
        || {
            labels.iter().any(|l| {
                l.eq_ignore_ascii_case("complex")
                    || l.eq_ignore_ascii_case("tier-3")
                    || l.eq_ignore_ascii_case("risk-high")
            })
        },
        |requirement| {
            requirement.complexity == Complexity::Complex || requirement.risk == Risk::Sensitive
        },
    );
    let preference = pool.prefer_balanced.then_some(if complex {
        Tier::Frontier
    } else {
        Tier::Balanced
    });
    let mut eligible = Vec::new();
    let candidates = availability
        .iter()
        .map(|candidate| {
            let holds = waiting.limit(pool, candidate.seat, &candidate.tasks);
            let excluded_by = match candidate.record {
                Err(reason) => Some(reason),
                Ok(record) => {
                    if candidate.rotation_blocked {
                        Some(Exclusion::RotationLimit)
                    } else if requirement.is_some_and(|requirement| {
                        !requirement.permits(
                            capabilities,
                            candidate.seat,
                            Role::Implementor,
                            record.family,
                        )
                    }) {
                        Some(Exclusion::Capability)
                    } else if holds.is_none() {
                        eligible.push(record);
                        None
                    } else {
                        Some(Exclusion::TaskLimit)
                    }
                }
            };
            let live = candidate.record.ok();
            Candidate {
                seat: candidate.seat.clone(),
                family: live.map(|r| r.family),
                model: live.map(|r| r.model.clone()),
                excluded_by,
                holds,
            }
        })
        .collect();
    let preferred = preference.and_then(|tier| {
        eligible.iter().copied().find(|record| {
            let aliases = match tier {
                Tier::Balanced => &pool.balanced_models,
                Tier::Frontier => &pool.frontier_models,
                Tier::Fast => return false,
            };
            aliases.contains(&record.model)
                || models
                    .get(&record.family)
                    .is_some_and(|models| models.get(tier) == record.model)
        })
    });
    let (record, reason) = match (preferred, eligible.first().copied(), preference) {
        (Some(record), _, Some(Tier::Balanced)) => (Some(record), "preferred balanced tier"),
        (Some(record), _, Some(Tier::Frontier)) => (Some(record), "preferred frontier tier"),
        (_, Some(record), Some(_)) => (
            Some(record),
            "preferred tier unavailable; first eligible free seat",
        ),
        (_, Some(record), None) => (
            Some(record),
            "preference disabled; first eligible free seat",
        ),
        _ => (None, "no eligible free seat"),
    };
    Recommendation {
        cap: None,
        seat: record.map(|record| record.seat.clone()),
        reason: reason.to_string(),
        held_by: Vec::new(),
        candidates,
    }
}

/// Seats holding a live implementor tree or active implementor turn for `repo#issue`.
///
/// Trees whose seat has a newer end in `ended` (`HGL_ENDED`) are ignored as leftovers
/// awaiting cleanup, so a genuine reassignment after `closed` or `landed` proceeds.
pub fn holding_seats(
    trees: &[TreeRecord],
    hosts: &[HostRecord],
    repo: &str,
    issue: u64,
    ended: &BTreeMap<Seat, u64>,
) -> Vec<Seat> {
    let live: Vec<&TreeRecord> = trees
        .iter()
        .filter(|t| {
            t.task.repo.eq_ignore_ascii_case(repo)
                && !t.review
                && t.task.issue == issue
                && ended
                    .get(&t.seat)
                    .is_none_or(|&end| t.handoff_position().1.is_some_and(|seq| seq > end))
        })
        .collect();
    let newest = live.iter().map(|t| t.handoff_position()).max();
    let mut seats: BTreeSet<Seat> = live
        .into_iter()
        .filter(|t| Some(t.handoff_position()) == newest)
        .map(|t| t.seat.clone())
        .collect();
    for seat in hosts.iter().flat_map(|h| &h.seats) {
        if seat.turn.as_ref().is_some_and(|turn| {
            !turn.review
                && turn
                    .task
                    .as_ref()
                    .is_some_and(|t| t.repo.eq_ignore_ascii_case(repo) && t.issue == issue)
                && ended
                    .get(&seat.seat)
                    .is_none_or(|&end| turn.through.is_none_or(|seq| seq > end))
        }) {
            seats.insert(seat.seat.clone());
        }
    }
    seats.into_iter().collect()
}

/// Live seats holding `repo#issue` on the hub, checking `HGL_ENDED` for each matching tree.
pub async fn live_holders(
    bus: &hgl_ai_bus::Bus,
    trees: &[TreeRecord],
    hosts: &[HostRecord],
    repo: &str,
    issue: u64,
) -> Result<Vec<Seat>> {
    let (stream, _) = bus.notes_tail().await?;
    let registered =
        super::cap::lifecycle::registered(bus, trees, hosts, &stream, Some((repo, issue))).await?;
    Ok(registered.holders(repo, issue))
}

fn refuse_held(repo: &str, issue: u64, held_by: Vec<Seat>) -> Recommendation {
    let names: Vec<&str> = held_by.iter().map(Seat::as_str).collect();
    Recommendation {
        cap: None,
        seat: None,
        reason: format!(
            "task {repo}#{issue} is already held by {}",
            names.join(", ")
        ),
        held_by,
        candidates: Vec::new(),
    }
}

/// Fetch a bounded issue snapshot and live fleet state; no writes or reservations.
pub async fn recommend(
    gh: &impl Gh,
    bus: &hgl_ai_bus::Bus,
    cfg: &Config,
    settings: &Settings,
    repo: &str,
    issue: u64,
) -> Result<Recommendation> {
    recommend_with(
        &crate::forge::by_repo(gh, settings, bus),
        bus,
        cfg,
        settings,
        repo,
        issue,
    )
    .await
}

pub async fn recommend_with<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &hgl_ai_bus::Bus,
    cfg: &Config,
    settings: &Settings,
    repo: &str,
    issue: u64,
) -> Result<Recommendation> {
    hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
    if issue == 0 || !settings.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        return Err(invalid("issue must be in a configured repository"));
    }
    let key = hgl_ai_proto::repo_key(repo);
    let hosts = bus.hosts().await?;
    let (mut snapshot, work, reviews) =
        crate::cap::observe(forge_for, bus, settings, &hosts, &key).await?;
    let refused = |reason| Recommendation {
        cap: None,
        seat: None,
        reason,
        held_by: Vec::new(),
        candidates: Vec::new(),
    };
    let cap = match crate::cap::check_limit(settings, &snapshot, &key) {
        Ok(cap) => cap,
        Err(reason) => return Ok(refused(reason)),
    };
    let item = forge_for(repo)?
        .issue(repo, issue)
        .await?
        .ok_or_else(|| invalid("expected an open issue"))?;
    if item.state != "open" || item.is_pull_request {
        return Err(invalid("expected an open issue"));
    }
    let labels = item.labels;
    let trees = work.trees;
    let mut held_by = live_holders(bus, &trees, &hosts, repo, issue).await?;
    held_by.extend(
        work.pending
            .iter()
            .filter(|a| a.task.repo == key && a.task.issue == issue)
            .map(|a| a.seat.clone()),
    );
    held_by.sort();
    held_by.dedup();
    if !held_by.is_empty() {
        return Ok(Recommendation {
            cap,
            ..refuse_held(repo, issue, held_by)
        });
    }
    if settings
        .work_labels(repo)
        .queue_class(labels.iter().map(String::as_str))
        .is_none()
    {
        return Ok(Recommendation {
            cap,
            seat: None,
            reason: "issue is not claimable".into(),
            held_by: Vec::new(),
            candidates: Vec::new(),
        });
    }
    let pool = &cfg.github.implementor_pool;
    let capabilities = if super::class::Requirement::parse(&labels).is_some() {
        bus.caps_list()
            .await?
            .into_iter()
            .map(|entry| entry.cell)
            .collect()
    } else {
        Vec::new()
    };
    let blocked =
        super::rotation::blocked_hosts_for(bus, settings, &hosts, chrono::Utc::now()).await;
    let availability = inspect_blocked(pool, &hosts, &trees, &blocked);
    reviews.confirm(forge_for, &mut snapshot).await?;
    let cap = match crate::cap::check_limit(settings, &snapshot, &key) {
        Ok(cap) => cap,
        Err(reason) => return Ok(refused(reason)),
    };
    let waiting = Waiting {
        pending: &work.pending,
        snapshot: Some(&snapshot),
    };
    Ok(Recommendation {
        cap,
        ..pick(
            &labels,
            &capabilities,
            &availability,
            &waiting,
            pool,
            &cfg.models,
        )
    })
}

/// A conflict is follow-up work for an already claimed task. Use the same pool
/// and availability rules as the queue picker without requiring claimable labels.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn merge_worker(
    gh: &impl Gh,
    bus: &hgl_ai_bus::Bus,
    settings: &Settings,
    trees: &[TreeRecord],
    task: &TaskKey,
    author: &Seat,
    pr: &crate::gate::Pr,
    original_head: &str,
    main: &str,
) -> Result<Option<Seat>> {
    let pool = &settings.implementor_pool;
    if pool.seats.is_empty() {
        return Ok(None);
    }
    let hosts = bus.hosts().await?;
    let mut active = hosts
        .iter()
        .filter(|host| host.power.awake())
        .flat_map(|host| &host.seats)
        .filter(|record| &record.seat == author);
    if !active.next().is_some_and(|record| {
        record.role == Role::Implementor
            && record
                .turn
                .as_ref()
                .and_then(|turn| turn.task.as_ref())
                .is_some_and(|other| other != task)
    }) || active.next().is_some()
    {
        return Ok(None);
    }
    let blocked =
        super::rotation::blocked_hosts_for(bus, settings, &hosts, chrono::Utc::now()).await;
    let forge_for = crate::forge::by_repo(gh, settings, bus);
    // Load and pending assignments must come from the same reconciled observation.
    let (mut snapshot, work, reviews) = Box::pin(crate::cap::observe(
        &forge_for, bus, settings, &hosts, &task.repo,
    ))
    .await?;
    let mut availability = inspect(pool, &hosts, &work.trees);
    availability.retain(|candidate| {
        candidate.seat != author
            && candidate.record.is_ok()
            && !blocked.contains_key(candidate.seat)
    });
    if availability.is_empty() {
        return Ok(None);
    }
    if settings.gate_rules(&task.repo).receipt {
        let authors = crate::gate::carry_authors(
            gh,
            settings,
            bus,
            &task.repo,
            pr.number,
            &pr.branch,
            Some(pr.clone()),
            main,
        )
        .await?;
        if !authors.signed {
            return Ok(None);
        }
        let receipts =
            crate::gate::receipts_on_main(gh, settings, bus, &task.repo, pr.number).await?;
        let reviewers: BTreeSet<_> = receipts
            .iter()
            .filter(|r| {
                r.receipt.head == original_head
                    && crate::gate::independent_clean(r, &authors.families)
                    && state::reviewer_family_matches(&hosts, &r.receipt) == Some(true)
                    && super::independent(
                        &hosts,
                        trees,
                        &task.repo,
                        task.issue,
                        &r.receipt.reviewer,
                        &authors.families,
                    )
            })
            .map(|r| r.receipt.family)
            .collect();
        availability.retain(|candidate| {
            candidate
                .record
                .is_ok_and(|record| reviewers.iter().any(|family| *family != record.family))
        });
    }
    reviews.confirm(&forge_for, &mut snapshot).await?;
    let waiting = Waiting {
        pending: &work.pending,
        snapshot: Some(&snapshot),
    };
    let labels = match state::current_implementor(&work.trees, &task.repo, task.issue)
        .and_then(|tree| tree.class)
    {
        Some(hgl_ai_proto::TaskClass::Complex) => vec!["complex".to_owned()],
        _ => Vec::new(),
    };
    Ok(pick(
        &labels,
        &[],
        &availability,
        &waiting,
        pool,
        &settings.models,
    )
    .seat)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_config::FreeWhen;
    use serde_json::json;

    fn fixtures() -> (Config, Vec<HostRecord>) {
        let mut cfg = Config::new("test");
        cfg.models = BTreeMap::from([(
            Family::Gpt,
            TierModels {
                frontier: "gpt-test-frontier".into(),
                balanced: "gpt-test-balanced".into(),
                fast: "gpt-test-fast".into(),
            },
        )]);
        cfg.github.implementor_pool.seats = ["frontier", "balanced", "excluded", "reviewer"]
            .into_iter()
            .map(|s| Seat::new(s).unwrap())
            .collect();
        cfg.github.implementor_pool.exclude = vec![Seat::new("excluded").unwrap()];
        cfg.github.implementor_pool.prefer_balanced = true;
        let host: HostRecord = serde_json::from_value(json!({
            "host": "test", "memcap_gb": 1, "work_root_free_gb": 1, "updated_at": "now",
            "seats": [
                {"seat":"frontier", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-test-frontier"},
                {"seat":"balanced", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-test-balanced"},
                {"seat":"excluded", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-test-balanced"},
                {"seat":"reviewer", "role":"reviewer", "runtime":"codex", "family":"gpt", "model":"gpt-test-balanced"}
            ]
        })).unwrap();
        (cfg, vec![host])
    }

    fn selected(cfg: &Config, hosts: &[HostRecord], labels: &[&str]) -> Recommendation {
        pick(
            &labels.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &[],
            &inspect(&cfg.github.implementor_pool, hosts, &[]),
            &Waiting::default(),
            &cfg.github.implementor_pool,
            &cfg.models,
        )
    }

    #[test]
    fn scripted_assignment_preferences_and_fallbacks() {
        let (mut cfg, mut hosts) = fixtures();
        let name = |r: Recommendation| r.seat.map(|s| s.to_string());
        assert_eq!(
            name(selected(&cfg, &hosts, &["tier-2"])).as_deref(),
            Some("balanced")
        );
        assert_eq!(
            name(selected(&cfg, &hosts, &["complex", "tier-2"])).as_deref(),
            Some("frontier")
        );
        assert_eq!(
            name(selected(&cfg, &hosts, &["tier-3"])).as_deref(),
            Some("frontier")
        );
        assert_eq!(
            name(selected(&cfg, &hosts, &["risk-high"])).as_deref(),
            Some("frontier")
        );
        cfg.github.implementor_pool.prefer_balanced = false;
        assert_eq!(
            name(selected(&cfg, &hosts, &[])).as_deref(),
            Some("frontier")
        );
        cfg.github.implementor_pool.prefer_balanced = true;
        hosts[0].seats[1].turn = Some(serde_json::from_value(json!({"started_at":"now"})).unwrap());
        assert_eq!(
            name(selected(&cfg, &hosts, &[])).as_deref(),
            Some("frontier")
        );
        hosts[0].seats[0].turn = Some(serde_json::from_value(json!({"started_at":"now"})).unwrap());
        assert_eq!(selected(&cfg, &hosts, &[]).seat, None);
    }

    #[test]
    fn staged_pool_replays_worker_choices() {
        use hgl_ai_config::pool_migration::{PoolMigration, PoolPolicy};

        let (mut cfg, mut hosts) = fixtures();
        cfg.github.implementor_pool.max_active = 1;
        cfg.github.implementor_pool.free_when = FreeWhen::Ready;
        let mut alias = hosts[0].seats[1].clone();
        alias.seat = Seat::new("alias").unwrap();
        alias.model = "balanced-alias".into();
        hosts[0].seats.push(alias);
        let worker_pool = &mut cfg.github.implementor_pool;
        worker_pool.balanced_models = vec!["balanced-alias".into()];
        worker_pool.seats.extend(
            ["alias", "offline", "duplicate", "sleeping"]
                .into_iter()
                .map(|name| Seat::new(name).unwrap()),
        );
        let mut duplicate = hosts[0].seats[1].clone();
        duplicate.seat = Seat::new("duplicate").unwrap();
        hosts[0].seats.extend([duplicate.clone(), duplicate]);
        let mut sleeping = hosts[0].clone();
        sleeping.host = "sleeping-test".into();
        sleeping.seats = vec![hosts[0].seats[1].clone()];
        sleeping.seats[0].seat = Seat::new("sleeping").unwrap();
        sleeping.power = hgl_ai_proto::Power::Sleeping {
            since: 1,
            grace_until: 3,
        };
        hosts.push(sleeping);

        let mut lander = cfg.clone();
        let lander_pool = &mut lander.github.implementor_pool;
        lander_pool.free_when = FreeWhen::Closed;
        lander_pool.seats.rotate_right(4); // The lander puts the alias before the balanced seat.
        let migration = PoolMigration::new(&cfg, &lander);
        let staged: PoolMigration =
            serde_json::from_slice(&serde_json::to_vec(&migration).unwrap()).unwrap();
        staged.check().unwrap();
        let trees = [tree(1)];
        let waiting = Waiting::default();
        let compare = |source: &Config,
                       policy: &PoolPolicy,
                       hosts: &[HostRecord],
                       labels: &[&str],
                       trees: &[TreeRecord],
                       waiting: &Waiting<'_>,
                       expected| {
            let mut staged_pool = policy.implementor_pool.clone();
            staged_pool.seats.retain(|seat| {
                policy
                    .cells
                    .iter()
                    .any(|cell| cell.role == Role::Implementor && &cell.seat == seat)
            });
            let labels = labels
                .iter()
                .map(|label| (*label).to_owned())
                .collect::<Vec<_>>();
            let run = |pool, models| {
                pick(
                    &labels,
                    &[],
                    &inspect(pool, hosts, trees),
                    waiting,
                    pool,
                    models,
                )
            };
            let old = run(&source.github.implementor_pool, &source.models);
            assert_eq!(old.seat.as_ref().map(Seat::as_str), expected, "{labels:?}");
            let generated = run(&staged_pool, &policy.models);
            assert_eq!(generated, old);
            generated
        };
        for (labels, trees, waiting, expected) in [
            (&[][..], &[][..], Waiting::default(), "balanced"),
            (&["complex"][..], &[][..], Waiting::default(), "frontier"),
            (
                &["complexity:standard", "risk:sensitive"][..],
                &[][..],
                Waiting::default(),
                "balanced",
            ),
            (&[][..], &trees[..], Waiting::default(), "alias"),
        ] {
            compare(
                &cfg,
                &staged.controller,
                &hosts,
                labels,
                trees,
                &waiting,
                Some(expected),
            );
        }

        compare(
            &lander,
            &staged.lander,
            &hosts,
            &[],
            &[],
            &waiting,
            Some("alias"),
        );
        let mut plain = cfg.clone();
        plain.github.implementor_pool.prefer_balanced = false;
        let mut disabled = plain.clone();
        disabled.github.implementor_pool.max_active = 0;
        let fallback = PoolMigration::new(&plain, &disabled);
        compare(
            &plain,
            &fallback.controller,
            &hosts,
            &[],
            &[],
            &waiting,
            Some("frontier"),
        );
        compare(
            &disabled,
            &fallback.lander,
            &hosts,
            &[],
            &[],
            &waiting,
            None,
        );

        hosts[0].seats[4].turn = Some(serde_json::from_value(json!({"started_at":"now"})).unwrap());
        compare(
            &lander,
            &staged.lander,
            &hosts,
            &[],
            &trees,
            &waiting,
            Some("frontier"),
        );

        hosts[0].seats[0].turn = hosts[0].seats[4].turn.clone();
        let result = compare(&lander, &staged.lander, &hosts, &[], &trees, &waiting, None);
        for (name, expected) in [
            ("frontier", Exclusion::InTurn),
            ("balanced", Exclusion::TaskLimit),
            ("excluded", Exclusion::ConfiguredExclusion),
            ("reviewer", Exclusion::WrongRole),
            ("offline", Exclusion::NoLiveRecord),
            ("duplicate", Exclusion::DuplicateLiveRecords),
            ("sleeping", Exclusion::Sleeping),
        ] {
            assert_eq!(
                result
                    .candidates
                    .iter()
                    .find(|candidate| candidate.seat.as_str() == name)
                    .unwrap()
                    .excluded_by,
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn task_class_labels_match_capabilities_with_legacy_fallback() {
        let (cfg, hosts) = fixtures();
        let capability = |seat: &str, complexity, risk| Capability {
            v: hgl_ai_proto::CAP_VERSION,
            seat: Seat::new(seat).unwrap(),
            role: Role::Implementor,
            complexity: Some(complexity),
            risk: Some(risk),
            family: None,
        };
        let capabilities = [
            capability("balanced", Complexity::Standard, Risk::Ordinary),
            capability("frontier", Complexity::Complex, Risk::Sensitive),
        ];
        let selected_with = |labels: &[&str]| {
            let labels = labels
                .iter()
                .map(|label| (*label).to_owned())
                .collect::<Vec<_>>();
            pick(
                &labels,
                &capabilities,
                &inspect(&cfg.github.implementor_pool, &hosts, &[]),
                &Waiting::default(),
                &cfg.github.implementor_pool,
                &cfg.models,
            )
        };
        let name =
            |recommendation: Recommendation| recommendation.seat.map(|seat| seat.to_string());
        assert_eq!(
            name(selected_with(&[
                "complexity:standard",
                "risk:ordinary",
                "complex",
                "risk-high",
            ]))
            .as_deref(),
            Some("balanced")
        );
        assert_eq!(
            name(selected_with(&["complexity:complex", "risk:sensitive"])).as_deref(),
            Some("frontier")
        );
        let unmatched = selected_with(&["complexity:simple", "risk:low"]);
        assert_eq!(unmatched.seat, None);
        assert!(
            unmatched
                .candidates
                .iter()
                .filter(|candidate| candidate.excluded_by == Some(Exclusion::Capability))
                .count()
                >= 2
        );
        for labels in [
            &["complexity:complex"][..],
            &["risk:sensitive"][..],
            &["complexity:simple", "complexity:complex", "risk:ordinary"][..],
            &["complexity:standard", "risk:low", "risk:sensitive"][..],
        ] {
            assert_eq!(
                name(selected_with(labels)).as_deref(),
                Some("balanced"),
                "missing or conflicting labels keep legacy routing: {labels:?}"
            );
        }
    }

    #[test]
    fn sleeping_workers_are_excluded_even_when_preferred() {
        let (cfg, mut hosts) = fixtures();
        assert!(hosts[0].power.awake(), "old bridge records are awake");
        for power in [
            hgl_ai_proto::Power::Sleeping {
                since: 1,
                grace_until: 3,
            },
            hgl_ai_proto::Power::PresumedAsleep {
                since: 1,
                grace_until: 3,
            },
        ] {
            hosts[0].power = power;
            assert!(selected(&cfg, &hosts, &["tier-3"]).seat.is_none());
        }
    }

    fn tree(issue: u64) -> TreeRecord {
        serde_json::from_value(json!({
            "host":"test", "seat":"balanced", "task":{"repo":"demo","issue":issue},
            "review":false, "path":"unused", "branch":format!("work/issue-{issue}"),
            "created_at":"now", "seq":1
        }))
        .unwrap()
    }

    #[test]
    fn picker_and_idle_agree_on_ready_clean_findings_and_closed() {
        use hgl_ai_proto::capacity::{Pull, Row};
        let (mut cfg, hosts) = fixtures();
        let work = crate::cap::Work {
            trees: vec![tree(1)],
            ..Default::default()
        };
        let seat = Seat::new("balanced").unwrap();
        for (when, clean, reason) in [
            (FreeWhen::Ready, false, "no review yet"),
            (FreeWhen::Clean, false, "no review yet"),
            (FreeWhen::Clean, false, "findings at head"),
            (FreeWhen::Clean, true, "clean, waits for: gate"),
            (FreeWhen::Closed, true, "clean, waits for: gate"),
        ] {
            cfg.github.implementor_pool.free_when = when;
            let s = Settings::from_config(&cfg).unwrap();
            let pool = &s.implementor_pool;
            let mut snapshot = Snapshot::default();
            let pull = Pull {
                release: None,
                draft: false,
                number: 7,
                head: "1".repeat(40),
                branch: Some("work/issue-1".into()),
                ready: true,
                clean,
                reason: reason.into(),
                owner: false,
            };
            snapshot.repos.insert(
                "demo".into(),
                Row {
                    pulls: vec![pull],
                    ..Default::default()
                },
            );
            let waiting = Waiting {
                snapshot: Some(&snapshot),
                pending: &[],
            };
            let result = pick(
                &[],
                &[],
                &inspect(pool, &hosts, &work.trees),
                &waiting,
                pool,
                &s.models,
            );
            let refusal = round_limit(&s, &seat, &snapshot, &work);
            assert_ne!(result.seat, Some(seat.clone()));
            assert_eq!(result.candidates[1].holds, refusal);

            assert_eq!(
                refusal.unwrap(),
                format!("balanced: holds demo#1 (pull request #7: {reason})")
            );
        }
        cfg.github.implementor_pool.free_when = FreeWhen::Clean;
        assert!(
            round_limit(
                &Settings::from_config(&cfg).unwrap(),
                &seat,
                &Snapshot::default(),
                &work
            )
            .is_some()
        );
    }

    #[test]
    fn load_and_holders_follow_the_effective_handoff() {
        let (mut cfg, hosts) = fixtures();
        cfg.github.implementor_pool.max_active = 1;
        let pool = &cfg.github.implementor_pool;
        let mut prior = tree(1);
        prior.seat = Seat::new("frontier").unwrap();
        prior.seq = Some(40);
        prior.notes_stream = Some(20);
        prior.handoff_seq = Some(1);
        let mut winner = tree(1);
        winner.notes_stream = Some(20);
        winner.handoff_seq = Some(2);
        let mut trees = [prior, winner];
        for (stream, seq, expected) in [(20, 1, 1), (10, 40, 1), (20, 3, 0)] {
            trees[0].notes_stream = Some(stream);
            trees[0].handoff_seq = Some(seq);
            let full = &trees[expected].seat;
            assert_eq!(
                holding_seats(&trees, &[], "demo", 1, &BTreeMap::new()),
                std::slice::from_ref(full)
            );
            let result = pick(
                &[],
                &[],
                &inspect(pool, &hosts, &trees),
                &Waiting::default(),
                pool,
                &cfg.models,
            );
            assert_eq!(
                result
                    .candidates
                    .iter()
                    .find(|c| &c.seat == full)
                    .unwrap()
                    .excluded_by,
                Some(Exclusion::TaskLimit)
            );
        }
    }

    #[test]
    fn idle_seat_with_one_active_task_is_free_below_limit() {
        let (mut cfg, hosts) = fixtures();
        cfg.github.implementor_pool.max_active = 2;
        let first = tree(1);
        let mut review = tree(2);
        review.review = true;
        let mut moved = tree(3);
        moved.seat = Seat::new("current").unwrap();
        moved.handoff_seq = Some(2);
        let mut trees = vec![first.clone(), first, review, tree(3), moved];
        let recommend = |cfg: &Config, trees: &[TreeRecord]| {
            pick(
                &[],
                &[],
                &inspect(&cfg.github.implementor_pool, &hosts, trees),
                &Waiting::default(),
                &cfg.github.implementor_pool,
                &cfg.models,
            )
        };
        assert_eq!(recommend(&cfg, &trees).seat.unwrap().as_str(), "balanced");
        trees.push(tree(4));
        assert_eq!(recommend(&cfg, &trees).seat.unwrap().as_str(), "frontier");
        cfg.github.implementor_pool.max_active = 3;
        assert_eq!(recommend(&cfg, &trees).seat.unwrap().as_str(), "balanced");
    }

    #[test]
    fn json_explains_every_configured_candidate_in_pool_order() {
        let (mut cfg, mut hosts) = fixtures();
        let pool = &mut cfg.github.implementor_pool;
        pool.max_active = 1;
        pool.seats.push(Seat::new("offline").unwrap());
        pool.seats.push(Seat::new("duplicate").unwrap());
        let mut duplicate = hosts[0].seats[0].clone();
        duplicate.seat = Seat::new("duplicate").unwrap();
        hosts[0].seats.extend([duplicate.clone(), duplicate]);
        hosts[0].seats[0].turn = Some(serde_json::from_value(json!({"started_at":"now"})).unwrap());
        let trees = [tree(1)];
        let result = pick(
            &[],
            &[],
            &inspect(&cfg.github.implementor_pool, &hosts, &trees),
            &Waiting::default(),
            &cfg.github.implementor_pool,
            &cfg.models,
        );
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({
                "seat": null,
                "reason": "no eligible free seat",
                "candidates": [
                    {"seat":"frontier", "excluded_by":"in_turn"},
                    {"seat":"balanced", "family":"gpt", "model":"gpt-test-balanced", "excluded_by":"task_limit","holds":"balanced: holds demo#1 (no confirmed open pull request)"},
                    {"seat":"excluded", "excluded_by":"configured_exclusion"},
                    {"seat":"reviewer", "excluded_by":"wrong_role"},
                    {"seat":"offline", "excluded_by":"no_live_record"},
                    {"seat":"duplicate", "excluded_by":"duplicate_live_records"}
                ]
            })
        );
    }

    #[test]
    fn configured_model_alias_can_be_preferred() {
        let (mut cfg, mut hosts) = fixtures();
        hosts[0].seats[1].model = "gpt-test-terra".into();
        assert_eq!(
            selected(&cfg, &hosts, &[]).seat.unwrap().as_str(),
            "frontier"
        );
        cfg.github
            .implementor_pool
            .balanced_models
            .push("gpt-test-terra".into());
        assert_eq!(
            selected(&cfg, &hosts, &[]).seat.unwrap().as_str(),
            "balanced"
        );
    }

    /// A model-only fleet preference (hgl-ai#721) needs each eligible seat's model.
    #[test]
    fn eligible_candidates_carry_their_live_family_and_model() {
        let (cfg, mut hosts) = fixtures();
        hosts[0].seats[1].model = "gpt-test-terra".into();
        let json = serde_json::to_value(selected(&cfg, &hosts, &[])).unwrap();
        let candidates = json["candidates"].as_array().unwrap();
        let by_seat = |s: &str| candidates.iter().find(|c| c["seat"] == s).unwrap();
        assert_eq!(by_seat("frontier")["model"], "gpt-test-frontier");
        assert_eq!(by_seat("balanced")["model"], "gpt-test-terra");
        assert_eq!(by_seat("balanced")["family"], "gpt");
        assert!(by_seat("balanced")["excluded_by"].is_null());
        assert!(
            by_seat("reviewer").get("model").is_none(),
            "wrong role: no model"
        );
    }

    #[test]
    fn live_tree_or_active_turn_refuses_assignment_and_names_holding_seat() {
        let (_cfg, mut hosts) = fixtures();
        let mut held = tree(467);
        held.seat = Seat::new("w1").unwrap();
        held.seq = Some(10);
        let mut review = held.clone();
        review.seat = Seat::new("reviewer").unwrap();
        review.review = true;

        // Review trees alone do not hold an issue for implementation.
        assert!(holding_seats(&[review.clone()], &hosts, "demo", 467, &BTreeMap::new()).is_empty());

        // Live implementor tree refuses and names the holding seat (case-insensitive repo).
        let seats = holding_seats(
            &[held.clone(), review.clone()],
            &hosts,
            "DEMO",
            467,
            &BTreeMap::new(),
        );
        assert_eq!(seats, vec![Seat::new("w1").unwrap()]);
        let refused = refuse_held("demo", 467, seats);
        assert_eq!(refused.seat, None);
        assert!(refused.reason.contains("w1"), "{}", refused.reason);
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            json!({
                "seat": null,
                "reason": "task demo#467 is already held by w1",
                "held_by": ["w1"],
                "candidates": []
            })
        );

        // A moved task identifies its newest holding seat, not the previous seat.
        let mut moved = held.clone();
        moved.seat = Seat::new("w2").unwrap();
        moved.handoff_seq = Some(20);
        assert_eq!(
            holding_seats(
                &[held.clone(), moved],
                &hosts,
                "demo",
                467,
                &BTreeMap::new()
            ),
            vec![Seat::new("w2").unwrap()]
        );

        // An ended remnant tree does not block a genuine later reassignment.
        let ended = BTreeMap::from([(Seat::new("w1").unwrap(), 15)]);
        assert!(holding_seats(&[held], &hosts, "demo", 467, &ended).is_empty());

        // An active non-review turn on a host also identifies the holding seat.
        hosts[0].seats[0].turn = Some(
            serde_json::from_value(json!({
                "through": 25,
                "task": {"repo": "demo", "issue": 467},
                "review": false,
                "started_at": "now"
            }))
            .unwrap(),
        );
        assert_eq!(
            holding_seats(&[], &hosts, "demo", 467, &BTreeMap::new()),
            vec![Seat::new("frontier").unwrap()]
        );
        // A dying turn older than a recorded end does not block reassignment.
        let ended_turn = BTreeMap::from([(Seat::new("frontier").unwrap(), 30)]);
        assert!(holding_seats(&[], &hosts, "demo", 467, &ended_turn).is_empty());
    }
}
