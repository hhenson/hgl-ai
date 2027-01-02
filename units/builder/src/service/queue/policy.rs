//! Rank eligible host starts only. Step admission has its own ordering.
use super::*;
use hgl_ai_kit::rank::{self, Key, Setting};

const KINDS: [&str; 4] = ["gate", "ready", "artifact", "iterate"];

#[derive(Clone, PartialEq, Eq)]
pub(in crate::service) struct Policy(Setting);

impl Default for Policy {
    fn default() -> Self {
        Self(Setting {
            order: KINDS.map(String::from).into(),
            wait_minutes: 60,
        })
    }
}

impl Policy {
    pub(in crate::service) fn read(section: &Value, host: &str) -> Result<Self, String> {
        let mut policy = Self::default();
        for name in ["queue_order", "queue_wait_minutes"] {
            let Some(hosts) = section.get(name) else {
                continue;
            };
            let hosts = hosts
                .as_object()
                .ok_or_else(|| format!("{name} needs a table by host"))?;
            let Some(value) = hosts.get(host) else {
                continue;
            };
            if name == "queue_order" {
                policy.0.order =
                    serde_json::from_value(value.clone()).map_err(|e| format!("{name}: {e}"))?;
                if !policy.0.order.is_empty()
                    && (policy.0.order.len() != KINDS.len()
                        || !KINDS
                            .iter()
                            .all(|kind| policy.0.order.iter().any(|k| k == *kind)))
                {
                    return Err(
                        "queue_order needs gate, ready, artifact and iterate once each, or []"
                            .into(),
                    );
                }
            } else {
                policy.0.wait_minutes =
                    serde_json::from_value(value.clone()).map_err(|e| format!("{name}: {e}"))?;
            }
        }
        Ok(policy)
    }

    fn deadline(&self, build: &Build) -> Option<Time> {
        if self.0.order.is_empty() || build.purpose == "main" {
            return None;
        }
        build
            .since?
            .checked_add_signed(chrono::Duration::minutes(self.0.wait_minutes.into()))
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Rank {
    Foreground(Key),
    /// A build of `main` goes after all others, whatever its age. Like the key of the kit, a
    /// missing time goes last.
    Background {
        no_time: bool,
        asked: Option<Time>,
    },
}

impl Rank {
    pub(super) const LAST: Self = Self::Background {
        no_time: true,
        asked: None,
    };
}

impl Held {
    pub(super) fn rank(
        &self,
        gate: bool,
        build: &Build,
        now: Option<Time>,
        running: usize,
    ) -> Rank {
        let setting = &self.policy.0;
        if build.purpose == "main" {
            // The empty order keeps to arrival here too.
            let asked = build.since.filter(|_| !setting.order.is_empty());
            return Rank::Background {
                no_time: asked.is_none(),
                asked,
            };
        }
        let entry = rank::Rank {
            class: build.kind(gate).into(),
            priority: build.priority,
            asked: build.since,
        };
        // Without a clock nothing has aged.
        let now = now.unwrap_or(Time::MIN_UTC);
        Rank::Foreground(rank::key(&entry, setting, now, gate.then_some(running)))
    }

    pub(super) fn rule(&self, n: u64, now: Time) -> (String, Option<Time>) {
        let (turn, Ask::Build(_, build, _)) = &self.line[&n] else {
            return (String::new(), None);
        };
        let gate = self.is_gate(*turn, build);
        if build.purpose == "main" {
            return ("after foreground builds".into(), None);
        }
        let deadline = self.policy.deadline(build);
        if deadline.is_some_and(|at| now >= at) {
            return (
                format!(
                    "waited {} min or more, oldest first",
                    self.policy.0.wait_minutes
                ),
                None,
            );
        }
        let mut rule = if self.policy.0.order.is_empty() {
            if !gate {
                return ("arrival after gates".into(), None);
            }
            "gates first".to_owned()
        } else {
            let label = if build.priority { ", priority" } else { "" };
            format!("{}{label}", build.kind(gate))
        };
        if gate {
            let running = self
                .running
                .values()
                .filter(|(turn, other)| other.repo == build.repo && self.is_gate(*turn, other))
                .count();
            let tie = if self.policy.0.order.is_empty() {
                "arrival"
            } else {
                "time asked"
            };
            rule.push_str(&format!(
                ", fewer running gates first ({running} in repo), then {tie}"
            ));
        }
        (rule, deadline)
    }
}

impl Build {
    fn kind(&self, gate: bool) -> &str {
        if gate {
            "gate"
        } else if self.purpose == "release" {
            "artifact"
        } else {
            &self.purpose
        }
    }
}

/// A slow or unavailable task document must never delay a grant.
pub(super) async fn priority(h: &dyn Hub, repo: &str, issue: Option<u64>) -> bool {
    let (Ok(token), Some(issue)) = (hgl_ai_kit::hub::key_token(repo), issue) else {
        return false;
    };
    let name = format!("doc.state.task.{token}.{issue}");
    matches!(h.doc_get(&name).await, Ok(Some(doc))
        if doc.value["repo"] == repo && doc.value["issue"] == issue && doc.value["priority"] == true)
}

#[test]
fn configured_wait_is_per_host_and_empty_order_turns_it_off() {
    let section = json!({"queue_wait_minutes":{"a":5,"b":7},"queue_order":{"b":[]}});
    let since = crate::parse_stamp("20261218T163500Z").unwrap();
    let build = Build {
        since: Some(since),
        ..Build::default()
    };
    let deadline = |host| Policy::read(&section, host).unwrap().deadline(&build);
    assert_eq!(deadline("a"), Some(since + chrono::Duration::minutes(5)));
    assert_eq!(deadline("b"), None);
    assert_eq!(deadline("c"), Some(since + chrono::Duration::minutes(60)));
}
