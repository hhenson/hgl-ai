//! Choose among Ready targets that the builder has already found eligible.
use crate::Tuning;
use hgl_ai_kit::{Message, hub::is_host, way::Reply};
use serde::Deserialize;
use serde_json::json;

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
    fn valid(&self) -> bool {
        is_host(&self.host) && self.build.slots > 0 && self.test.slots > 0
    }

    fn has_room(&self) -> bool {
        self.build.has_room() && self.test.has_room()
    }

    fn pressure(&self, tuning: Tuning) -> (u128, u128) {
        let weight = match self.platform {
            Platform::Linux => tuning.ready_linux_weight,
            Platform::Macos => tuning.ready_macos_weight,
            Platform::Windows => 1,
        };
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
    platform: Option<Platform>,
    candidates: Vec<Candidate>,
}

impl Placement {
    fn choose(&self, tuning: Tuning) -> Option<&str> {
        self.candidates
            .iter()
            .filter(|c| self.platform.is_none_or(|p| c.platform == p))
            .min_by(|a, b| {
                b.has_room()
                    .cmp(&a.has_room())
                    .then_with(|| ratio(a.pressure(tuning), b.pressure(tuning)))
                    .then_with(|| a.host.cmp(&b.host))
            })
            .map(|c| c.host.as_str())
    }
}

pub(crate) fn answer(req: &Message, tuning: Tuning) -> Reply {
    if req.env.v != 1 || !req.env.sender.strip_prefix("builder.").is_some_and(is_host) {
        return Reply::refused("Ready placement is for the builder");
    }
    let Ok(placement) = Placement::deserialize(&req.body) else {
        return Reply::refused("invalid Ready placement input");
    };
    if !placement.candidates.iter().all(Candidate::valid) {
        return Reply::refused("invalid Ready placement candidate");
    }
    match placement.choose(tuning) {
        Some(host) => Reply::value(json!({"host": host})),
        None => Reply::refused("no eligible Ready host"),
    }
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
        assert_eq!(placement.choose(tuning), Some("linux"));
        placement.platform = Some(Platform::Macos);
        assert_eq!(placement.choose(tuning), Some("mac"));
        placement.platform = None;
        placement.candidates[1].test.used = 3;
        assert!(placement.choose(tuning).is_some());
    }

    #[test]
    fn queues_and_live_weights_change_the_choice() {
        let placement = Placement {
            platform: None,
            candidates: vec![
                candidate("mac", Platform::Macos, 0, 1),
                candidate("linux", Platform::Linux, 0, 0),
            ],
        };
        assert_eq!(placement.choose(Tuning::default()), Some("linux"));
        let tuning = Tuning {
            ready_macos_weight: 3,
            ..Tuning::default()
        };
        assert_eq!(placement.choose(tuning), Some("mac"));
    }
}
