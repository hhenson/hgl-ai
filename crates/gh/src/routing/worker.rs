//! Read-only implementation seat recommendation. This does not reserve the seat.

use hgl_ai_config::{Config, ImplementorPool};
use hgl_ai_proto::{HostRecord, Role, Seat, Tier, TreeRecord};
use serde::{Deserialize, Serialize};

use crate::{Result, Settings, exec::Gh, invalid};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Recommendation {
    pub seat: Option<Seat>,
    pub reason: &'static str,
}

/// Pick in pool order, preferring a tier only when enabled. Duplicate live records fail closed.
pub fn pick(
    labels: &[String],
    hosts: &[HostRecord],
    trees: &[TreeRecord],
    cfg: &Config,
) -> Recommendation {
    let pool: &ImplementorPool = &cfg.github.implementor_pool;
    let complex = labels.iter().any(|l| {
        l.eq_ignore_ascii_case("complex")
            || l.eq_ignore_ascii_case("tier-3")
            || l.eq_ignore_ascii_case("risk-high")
    });
    let preference = pool.prefer_balanced.then_some(if complex {
        Tier::Frontier
    } else {
        Tier::Balanced
    });
    let eligible = |seat: &&Seat| {
        if pool.exclude.contains(seat) || trees.iter().any(|t| &t.seat == *seat) {
            return false;
        }
        let mut records = hosts
            .iter()
            .filter(|h| h.power.awake())
            .flat_map(|h| &h.seats)
            .filter(|s| &s.seat == *seat);
        let Some(record) = records.next() else {
            return false;
        };
        records.next().is_none() && record.role == Role::Implementor && record.turn.is_none()
    };
    let candidates: Vec<_> = pool.seats.iter().filter(eligible).collect();
    let preferred = preference.and_then(|tier| {
        candidates.iter().copied().find(|seat| {
            hosts
                .iter()
                .filter(|h| h.power.awake())
                .flat_map(|h| &h.seats)
                .find(|s| &s.seat == *seat)
                .is_some_and(|s| {
                    let aliases = match tier {
                        Tier::Balanced => &pool.balanced_models,
                        Tier::Frontier => &pool.frontier_models,
                        Tier::Fast => return false,
                    };
                    aliases.contains(&s.model)
                        || cfg
                            .models
                            .get(&s.family)
                            .is_some_and(|models| models.get(tier) == s.model)
                })
        })
    });
    let (seat, reason) = match (preferred, candidates.first(), preference) {
        (Some(seat), _, Some(Tier::Balanced)) => (Some(seat.clone()), "preferred balanced tier"),
        (Some(seat), _, Some(Tier::Frontier)) => (Some(seat.clone()), "preferred frontier tier"),
        (_, Some(seat), Some(_)) => (
            Some((*seat).clone()),
            "preferred tier unavailable; first eligible free seat",
        ),
        (_, Some(seat), None) => (
            Some((*seat).clone()),
            "preference disabled; first eligible free seat",
        ),
        _ => (None, "no eligible free seat"),
    };
    Recommendation { seat, reason }
}

#[derive(Deserialize)]
struct Issue {
    state: String,
    labels: Vec<Label>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct Label {
    name: String,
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
    hgl_ai_proto::build::check_repo(repo).map_err(|_| invalid("invalid repository name"))?;
    if issue == 0 || !settings.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        return Err(invalid("issue must be in a configured repository"));
    }
    let path = format!("repos/{}/issues/{issue}", settings.full(repo));
    let text = gh.read_bounded(&path, false, 1024 * 1024).await?;
    let item: Issue = serde_json::from_str(&text).map_err(|_| invalid("invalid issue response"))?;
    if item.state != "open" || item.pull_request.is_some() {
        return Err(invalid("expected an open issue"));
    }
    let labels = item.labels.into_iter().map(|l| l.name).collect::<Vec<_>>();
    let (hosts, trees) = tokio::try_join!(bus.hosts(), bus.trees())?;
    Ok(pick(&labels, &hosts, &trees, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixtures() -> (Config, Vec<HostRecord>) {
        let mut cfg = Config::new("test");
        cfg.github.implementor_pool.seats = ["frontier", "balanced", "excluded", "reviewer"]
            .into_iter()
            .map(|s| Seat::new(s).unwrap())
            .collect();
        cfg.github.implementor_pool.exclude = vec![Seat::new("excluded").unwrap()];
        cfg.github.implementor_pool.prefer_balanced = true;
        let host: HostRecord = serde_json::from_value(json!({
            "host": "test", "memcap_gb": 1, "work_root_free_gb": 1, "updated_at": "now",
            "seats": [
                {"seat":"frontier", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-6.2-astra"},
                {"seat":"balanced", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-6.2-sol"},
                {"seat":"excluded", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt-6.2-sol"},
                {"seat":"reviewer", "role":"reviewer", "runtime":"codex", "family":"gpt", "model":"gpt-6.2-sol"}
            ]
        })).unwrap();
        (cfg, vec![host])
    }

    fn selected(cfg: &Config, hosts: &[HostRecord], labels: &[&str]) -> Recommendation {
        pick(
            &labels.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            hosts,
            &[],
            cfg,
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

    #[test]
    fn tree_and_ambiguous_live_records_are_not_available() {
        let (cfg, mut hosts) = fixtures();
        let tree: TreeRecord = serde_json::from_value(json!({
            "host":"test", "seat":"balanced", "task":{"repo":"demo","issue":1},
            "review":false, "path":"unused", "branch":null, "created_at":"now"
        }))
        .unwrap();
        assert_eq!(
            pick(&[], &hosts, &[tree], &cfg).seat.unwrap().as_str(),
            "frontier"
        );
        hosts.push(hosts[0].clone());
        assert!(selected(&cfg, &hosts, &[]).seat.is_none());
    }

    #[test]
    fn configured_model_alias_can_be_preferred() {
        let (mut cfg, mut hosts) = fixtures();
        hosts[0].seats[1].model = "gpt-6.1-terra".into();
        assert_eq!(
            selected(&cfg, &hosts, &[]).seat.unwrap().as_str(),
            "frontier"
        );
        cfg.github
            .implementor_pool
            .balanced_models
            .push("gpt-6.1-terra".into());
        assert_eq!(
            selected(&cfg, &hosts, &[]).seat.unwrap().as_str(),
            "balanced"
        );
    }
}
