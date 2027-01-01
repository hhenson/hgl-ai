//! Choose among Ready targets that the builder has already found eligible.
use crate::{Tuning, schema};
use hgl_ai_kit::{Message, hub::is_host, way::Reply};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) const REQUEST: &str = "req.coordinator.ready-placement";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Platform {
    Linux,
    Macos,
    Windows,
}

#[derive(Deserialize)]
struct Work {
    slots: u32,
    used: u32,
    waiting: u32,
}

impl Work {
    fn occupied(&self) -> u128 {
        u128::from(self.used) + u128::from(self.waiting)
    }

    fn has_room(&self) -> bool {
        self.occupied() < u128::from(self.slots)
    }

    fn pressure(&self, weight: usize) -> (u128, u128) {
        (self.occupied() + 1, u128::from(self.slots) * weight as u128)
    }
}

#[derive(Deserialize)]
struct Candidate {
    host: String,
    platform: Platform,
    build: Work,
    test: Work,
}

impl Candidate {
    fn has_room(&self) -> bool {
        self.build.has_room() && self.test.has_room()
    }

    fn waiting(&self) -> u64 {
        u64::from(self.build.waiting) + u64::from(self.test.waiting)
    }

    fn weight(&self, tuning: Tuning) -> usize {
        match self.platform {
            Platform::Linux => tuning.ready_linux_weight,
            Platform::Macos => tuning.ready_macos_weight,
            Platform::Windows => 1,
        }
    }

    fn pressure(&self, tuning: Tuning) -> (u128, u128) {
        let weight = self.weight(tuning);
        let build = self.build.pressure(weight);
        let test = self.test.pressure(weight);
        if ratio(build, test).is_gt() {
            build
        } else {
            test
        }
    }
}

fn ratio((a, b): (u128, u128), (c, d): (u128, u128)) -> std::cmp::Ordering {
    (a * d).cmp(&(c * b))
}

#[derive(Deserialize)]
struct Placement {
    author: Option<String>,
    platform: Option<Platform>,
    candidates: Vec<Candidate>,
}

impl Placement {
    fn choose(&self, tuning: Tuning) -> Option<(&Candidate, &'static str)> {
        let author = |c: &Candidate| self.author.as_deref() == Some(&c.host);
        let mut eligible = self
            .candidates
            .iter()
            .filter(|c| self.platform.is_none_or(|p| c.platform == p))
            .collect::<Vec<_>>();
        eligible.sort_unstable_by(|a, b| {
            b.has_room()
                .cmp(&a.has_room())
                .then_with(|| ratio(a.pressure(tuning), b.pressure(tuning)))
                .then_with(|| a.waiting().cmp(&b.waiting()))
                .then_with(|| author(b).cmp(&author(a)))
                .then_with(|| a.host.cmp(&b.host))
        });
        let best = *eligible.first()?;
        let why = match eligible.get(1) {
            None => "only eligible host",
            Some(next) if best.has_room() != next.has_room() => "room for both build and test",
            Some(next) if ratio(best.pressure(tuning), next.pressure(tuning)).is_lt() => {
                "lowest weighted queue pressure"
            }
            Some(next) if best.waiting() < next.waiting() => "fewer jobs waiting at equal pressure",
            Some(_) if author(best) => "author's host breaks a tie",
            Some(_) => "host name breaks a tie",
        };
        Some((best, why))
    }
}

pub(crate) fn answer(req: &Message, tuning: Tuning) -> Reply {
    if req.env.v != 1
        || !req
            .env
            .sender
            .strip_prefix("builder.")
            .is_some_and(|h| h.len() <= 24 && is_host(h))
    {
        return Reply::refused("Ready placement is for the builder");
    }
    if !req
        .env
        .about
        .as_ref()
        .is_some_and(|about| about.repo.is_some() && about.issue.is_some() && about.head.is_some())
    {
        return Reply::refused("Ready placement requires a repository, issue and head");
    }
    if !schema::accepts("req.coordinator.ready-placement.v1", &req.body) {
        return Reply::refused("invalid Ready placement input");
    }
    let Ok(placement) = Placement::deserialize(&req.body) else {
        return Reply::refused("invalid Ready placement input");
    };
    let mut hosts = BTreeSet::new();
    if !placement.candidates.iter().all(|c| hosts.insert(&c.host)) {
        return Reply::refused("duplicate Ready placement host");
    }
    let Some((chosen, why)) = placement.choose(tuning) else {
        return Reply::refused("no eligible Ready host");
    };
    let (build, test) = (&chosen.build, &chosen.test);
    let reason = format!(
        "{why}, build {}/{} used and {} waiting, test {}/{} used and {} waiting, weight {}",
        build.used,
        build.slots,
        build.waiting,
        test.used,
        test.slots,
        test.waiting,
        chosen.weight(tuning)
    );
    Reply::value(json!({"host": chosen.host, "reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(host: &str, platform: Platform, used: u32, waiting: u32) -> Candidate {
        Candidate {
            host: host.into(),
            platform,
            build: Work {
                slots: 4,
                used: 0,
                waiting: 0,
            },
            test: Work {
                slots: 3,
                used,
                waiting,
            },
        }
    }

    #[test]
    fn a_full_mac_gets_no_more_while_linux_has_room_even_at_a_higher_weight() {
        let mut placement = Placement {
            author: Some("mac".into()),
            platform: None,
            candidates: vec![
                candidate("mac", Platform::Macos, 3, 5),
                candidate("linux", Platform::Linux, 0, 0),
            ],
        };
        let tuning = Tuning {
            ready_macos_weight: 1000,
            ..Tuning::default()
        };
        assert_eq!(placement.choose(tuning).unwrap().0.host, "linux");
        placement.platform = Some(Platform::Macos);
        assert_eq!(placement.choose(tuning).unwrap().0.host, "mac");
        placement.platform = None;
        placement.candidates[1].test.used = 3;
        assert!(placement.choose(tuning).is_some());
    }

    #[test]
    fn queues_and_live_weights_change_the_choice() {
        let placement = Placement {
            author: None,
            platform: None,
            candidates: vec![
                candidate("mac", Platform::Macos, 0, 1),
                candidate("linux", Platform::Linux, 0, 0),
            ],
        };
        assert_eq!(placement.choose(Tuning::default()).unwrap().0.host, "linux");
        let tuning = Tuning {
            ready_macos_weight: 3,
            ..Tuning::default()
        };
        assert_eq!(placement.choose(tuning).unwrap().0.host, "mac");
    }
}
