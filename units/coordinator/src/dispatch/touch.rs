//! The tasks that wait for what an event changes. This is a derived index:
//! the saved rows remain authoritative, and a full route checks it for misses.
use super::*;
use crate::waits_for::Entry;

const ANY_RULE: &str = "*";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Item { repo: String, number: u64 },
    Main(String),
    Login(allowance::Login),
    Host(String),
    Hand,
    Cap(String),
    Rules(String),
    Fold(Task),
}

impl Key {
    pub(super) fn any_rule() -> Self {
        Self::Rules(ANY_RULE.into())
    }

    fn login(host: &str, account: &str) -> Self {
        Self::Login(allowance::Login {
            host: host.into(),
            login: account.into(),
        })
    }

    fn any_login() -> Self {
        Self::login("", "")
    }
}

fn item(task: &Task) -> Key {
    Key::Item {
        repo: task.repo.clone(),
        number: task.issue,
    }
}

impl Row {
    pub(super) fn waits(&self) -> BTreeSet<Key> {
        let mut keys = BTreeSet::from([Key::any_rule(), Key::Fold(self.task.clone())]);
        if self.wants_room
            || self.routing.waits_for_place()
            || (self.review.step.is_some() && self.routing.nothing_out())
        {
            keys.insert(Key::Hand);
        }
        if self.review.step.is_some() || self.has_pin_correction() {
            keys.insert(Key::Main(self.task.repo.clone()));
            keys.insert(Key::any_login());
        }
        if self.wants_room || self.repo_full {
            keys.insert(Key::Cap(self.task.repo.clone()));
        }
        if let Some(wait) = self.routing.group.as_deref() {
            keys.insert(Key::Item {
                repo: self.task.repo.clone(),
                number: wait.pr(),
            });
        }
        if self.routing.waits_for_a_rule() {
            for section in ["tasks_in_hand", "dispatch_hold", "fleet.open_prs"] {
                keys.insert(Key::Rules(section.into()));
            }
        }
        if self.routing.waits_beside_a_hold() || matches!(self.parked, Some(For::Hold | For::Pause))
        {
            keys.insert(Key::Rules("dispatch_hold".into()));
        }
        for entry in self.waits.now.iter().flat_map(|w| w.entries()) {
            if let Entry::Issue(task) = entry {
                keys.insert(item(&task));
            }
        }
        if let Some(short) = self.waits_for_usage() {
            let offered = short.spent.iter().chain(short.waiting.values().flatten());
            for offer in offered {
                keys.insert(Key::login("", &offer.account));
            }
        }
        let bindings = self
            .refused_offers
            .iter()
            .map(|offer| &offer.binding)
            .chain(self.routing.reviewers());
        for binding in bindings {
            keys.insert(Key::Host(binding.host.clone()));
            if let Some(account) = &binding.account {
                keys.insert(Key::login(&binding.host, account));
            }
        }
        keys
    }
}

pub(super) fn rule_keys(changed: &[String]) -> BTreeSet<Key> {
    let mut keys = BTreeSet::new();
    for key in changed {
        let section = |name: &str| {
            key.strip_prefix(name)
                .filter(|rest| rest.is_empty() || rest.starts_with('.'))
                .map(|rest| rest.strip_prefix('.').unwrap_or_default())
        };
        if let Some(repo) = section("fleet.open_prs") {
            keys.insert(Key::Rules("fleet.open_prs".into()));
            if repo.is_empty() {
                keys.insert(Key::any_rule());
            } else {
                keys.insert(Key::Cap(repo.into()));
            }
        } else if section("tasks_in_hand").is_some() {
            keys.insert(Key::Hand);
            keys.insert(Key::Rules("tasks_in_hand".into()));
        } else if section("dispatch_hold").is_some() {
            keys.insert(Key::Hand);
            keys.insert(Key::Rules("dispatch_hold".into()));
        } else {
            keys.insert(Key::any_rule());
        }
    }
    if keys.is_empty() {
        keys.insert(Key::any_rule());
    }
    keys
}

pub(super) fn touched(m: &Message, fact: &Fact) -> BTreeSet<Key> {
    let mut keys = BTreeSet::new();
    let mut landed = |repo: &str, issue: Option<u64>, pr: Option<u64>| {
        keys.insert(Key::Main(repo.into()));
        keys.insert(Key::Cap(repo.into()));
        keys.insert(Key::Hand);
        for number in [issue, pr].into_iter().flatten() {
            keys.insert(Key::Item {
                repo: repo.into(),
                number,
            });
        }
    };
    match fact {
        Fact::Rules => {
            let changed = m.body["keys"]
                .as_array()
                .map(|keys| {
                    keys.iter()
                        .filter_map(|key| key.as_str().map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            keys.extend(rule_keys(&changed));
        }
        Fact::Reading(reading) => {
            keys.insert(Key::Login(reading.login.clone()));
            keys.insert(Key::any_login());
        }
        Fact::Allowance => {
            keys.insert(Key::any_rule());
        }
        Fact::Pull(pull) => {
            keys.insert(Key::Item {
                repo: pull.repo.clone(),
                number: pull.number,
            });
            keys.insert(Key::Cap(pull.repo.clone()));
        }
        Fact::Refusal(refusal) => {
            keys.insert(Key::Item {
                repo: refusal.repo.clone(),
                number: refusal.pr,
            });
            if refusal.main.is_some() {
                keys.insert(Key::Main(refusal.repo.clone()));
            }
        }
        Fact::Lander(answer) => {
            keys.insert(Key::Item {
                repo: answer.repo.clone(),
                number: answer.pr,
            });
            keys.insert(Key::Main(answer.repo.clone()));
        }
        Fact::Landed(landing) => landed(&landing.repo, landing.issue, landing.pr),
        Fact::Closed(_, Some(landing)) => landed(&landing.repo, landing.issue, landing.pr),
        Fact::Turn(_) | Fact::Receipt(..) | Fact::Done(..) => {
            keys.insert(Key::Hand);
        }
        _ => {}
    }
    if let Some(task) = fact.task() {
        keys.insert(Key::Fold(task.clone()));
        if matches!(fact, Fact::Closed(..)) {
            keys.insert(item(task));
        }
    }
    let bindings = m.body["bindings"].as_array().into_iter().flatten();
    let hosts = std::iter::once(&m.body["host"])
        .chain(bindings.map(|binding| &binding["host"]))
        .chain(m.body["binding"].get("host"));
    for host in hosts.filter_map(Value::as_str) {
        keys.insert(Key::Host(host.into()));
    }
    keys
}

#[derive(Default)]
pub(super) struct Waiters(BTreeMap<Key, BTreeSet<Task>>);

impl Waiters {
    pub(super) fn put(&mut self, task: &Task, was: &BTreeSet<Key>, now: &BTreeSet<Key>) {
        for key in was.difference(now) {
            if let Some(tasks) = self.0.get_mut(key) {
                tasks.remove(task);
                if tasks.is_empty() {
                    self.0.remove(key);
                }
            }
        }
        for key in now.difference(was) {
            self.0.entry(key.clone()).or_default().insert(task.clone());
        }
    }

    pub(super) fn of(&self, keys: &BTreeSet<Key>) -> BTreeSet<Task> {
        let mut tasks = BTreeSet::new();
        for key in keys {
            tasks.extend(self.0.get(key).into_iter().flatten().cloned());
            if let Key::Login(login) = key {
                let any_host = Key::login("", &login.login);
                tasks.extend(self.0.get(&any_host).into_iter().flatten().cloned());
            }
        }
        tasks
    }
}
