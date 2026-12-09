//! C1c stages the legacy routing policy and its capability cells together.
//! The cells describe membership. The policy preserves order and scope for C1d.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_proto::{CAP_VERSION, Capability, Complexity, Family, Risk, Role};
use serde::{Deserialize, Serialize};

use crate::{Config, ImplementorPool, OwnerTimeZone, Preference, RepoGate, ReviewPool, TierModels};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolMigration {
    pub v: u32,
    pub controller: PoolPolicy,
    pub lander: PoolPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolPolicy {
    pub cells: Vec<Capability>,
    pub implementor_pool: ImplementorPool,
    pub review_pools: BTreeMap<String, ReviewPool>,
    pub automatic_review: BTreeSet<String>,
    pub prefer: Vec<Preference>,
    pub timezone: OwnerTimeZone,
    pub models: BTreeMap<Family, TierModels>,
    pub spec_repos: Vec<String>,
    pub gate: BTreeMap<String, RepoGate>,
}

impl PoolMigration {
    pub fn new(controller: &Config, lander: &Config) -> Self {
        Self {
            v: 1,
            controller: PoolPolicy::from_config(controller),
            lander: PoolPolicy::from_config(lander),
        }
    }

    pub fn check(&self) -> Result<(), &'static str> {
        if self.v != 1 {
            return Err("unsupported pool migration version");
        }
        for policy in [&self.controller, &self.lander] {
            if policy.cells != policy.pool_cells() {
                return Err("pool migration cells differ from their source policy");
            }
            if policy.automatic_review != policy.automatic_repos() {
                return Err("automatic review repositories differ from their source policy");
            }
        }
        Ok(())
    }
}

impl PoolPolicy {
    fn from_config(cfg: &Config) -> Self {
        let mut policy = Self {
            cells: Vec::new(),
            implementor_pool: cfg.github.implementor_pool.clone(),
            review_pools: cfg.github.review_pools.clone(),
            automatic_review: BTreeSet::new(),
            prefer: cfg.fleet.prefer.clone(),
            timezone: cfg.owner.timezone,
            models: cfg.models.clone(),
            spec_repos: cfg.github.spec_repos.clone(),
            gate: cfg.github.gate.clone(),
        };
        policy.cells = policy.pool_cells();
        policy.automatic_review = policy.automatic_repos();
        policy
    }

    fn automatic_repos(&self) -> BTreeSet<String> {
        self.review_pools
            .iter()
            .filter(|(repo, pool)| pool.automatic(repo, &self.spec_repos))
            .map(|(repo, _)| repo.clone())
            .collect()
    }

    fn pool_cells(&self) -> Vec<Capability> {
        let workers = self
            .implementor_pool
            .seats
            .iter()
            .map(|seat| (seat, Role::Implementor));
        let reviewers = self
            .review_pools
            .values()
            .flat_map(ReviewPool::all_seats)
            .map(|seat| (seat, Role::Reviewer));
        workers
            .chain(reviewers)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|(seat, role)| Capability {
                v: CAP_VERSION,
                seat: seat.clone(),
                role,
                complexity: Some(Complexity::Any),
                risk: Some(Risk::Any),
                family: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::Seat;

    #[test]
    fn preserves_pool_order_tier_fallback_preferences_and_lander_policy() {
        let mut controller: Config = toml::from_str(
            r#"
host = "test"
[owner]
timezone = "Asia/Dubai"
[github]
repos = ["demo"]
branch_prefix = "work/q"
wrapper = "demo"
[github.implementor_pool]
seats = ["w2", "w1", "w2"]
exclude = ["w1"]
max_active = 1
count_in_review = true
prefer_balanced = true
balanced_models = ["balanced-model"]
[github.review_pools.demo]
seats = ["r3", "r2"]
tier1 = ["r2", "r1"]
tier3 = []
[[fleet.prefer]]
class = "standard"
work = "docs"
models = ["balanced-model"]
hours = "22:00-06:00"
[[fleet.prefer]]
seats = ["w3", "w2"]
"#,
        )
        .unwrap();
        controller.github.spec_repos.push("spec".into());
        let mut lander = controller.clone();
        lander.github.review_pools.get_mut("demo").unwrap().manual = true;
        lander
            .github
            .gate
            .entry("demo".into())
            .or_default()
            .review_receipt = false;
        lander.github.implementor_pool.seats = vec![Seat::new("w4").unwrap()];

        let migration = PoolMigration::new(&controller, &lander);
        let stored: PoolMigration = toml::from_str(&toml::to_string(&migration).unwrap()).unwrap();
        stored.check().unwrap();
        for (policy, source) in [(&stored.controller, controller), (&stored.lander, lander)] {
            assert_eq!(policy.implementor_pool, source.github.implementor_pool);
            assert_eq!(policy.review_pools, source.github.review_pools);
            assert_eq!(policy.prefer, source.fleet.prefer);
            assert_eq!(policy.timezone, source.owner.timezone);
            assert_eq!(policy.spec_repos, source.github.spec_repos);
            assert_eq!(policy.gate, source.github.gate);
        }
        let names = |policy: &PoolPolicy| {
            policy
                .cells
                .iter()
                .map(|cell| cell.seat.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&stored.controller), ["r1", "r2", "r3", "w1", "w2"]);
        assert_eq!(names(&stored.lander), ["r1", "r2", "r3", "w4"]);
        assert!(stored.controller.automatic_review.contains("demo"));
        assert!(stored.lander.automatic_review.is_empty());
        let mut partial = stored;
        partial.controller.cells.pop();
        assert!(partial.check().is_err());
    }

    #[test]
    fn replays_the_preference_rows_in_the_controller_policy() {
        use crate::fleet::{parse_hours, render};
        use hgl_ai_proto::TaskClass;

        let mut source = Config::new("test");
        let example: toml::Table =
            toml::from_str(include_str!("../../../examples/hgl-fleet.toml")).unwrap();
        source.fleet = example["fleet"].clone().try_into().unwrap();
        source.owner.timezone = toml::from_str::<crate::Owner>("timezone = 'Asia/Dubai'")
            .unwrap()
            .timezone;
        let first = Preference {
            class: source.fleet.prefer[0].class,
            seats: ["w2", "w1"]
                .into_iter()
                .map(|name| Seat::new(name).unwrap())
                .collect(),
            hours: Some("22:00-06:00".into()),
            ..Preference::default()
        };
        source.fleet.prefer.insert(0, first.clone());
        let mut lander = source.clone();
        lander.fleet.prefer.reverse();
        let staged = PoolMigration::new(&source, &lander);

        for (source, policy) in [(&source, staged.controller), (&lander, staged.lander)] {
            let mut generated = source.clone();
            generated.fleet.prefer = policy.prefer;
            generated.owner.timezone = policy.timezone;
            assert_eq!(generated.fleet.prefer, source.fleet.prefer);
            assert_eq!(render(&generated), render(source));
            let rendered = render(&generated);
            let (_, preferences) = rendered
                .split_once("Work preferences (first matching row):\n")
                .unwrap();
            assert_eq!(preferences.lines().count(), source.fleet.prefer.len());
            let index = generated
                .fleet
                .prefer
                .iter()
                .position(|row| row == &first)
                .unwrap();
            assert!(
                preferences
                    .lines()
                    .nth(index)
                    .unwrap()
                    .contains("22:00-06:00 Asia/Dubai: seats w2, w1")
            );
            assert_eq!(generated.fleet.prefer[index].class, Some(TaskClass::Simple));
            assert_eq!(
                parse_hours(generated.fleet.prefer[index].hours.as_deref().unwrap()),
                Some((1320, 360))
            );
        }
    }
}
