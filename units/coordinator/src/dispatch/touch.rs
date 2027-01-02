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
    fn login(host: &str, login: &str) -> Self {
        Self::Login(allowance::Login {
            host: host.into(),
            login: login.into(),
        })
    }
    pub(super) fn any_login() -> Self {
        Self::login("", "")
    }
    pub(super) fn any_host() -> Self {
        Self::Host(String::new())
    }
}

pub(super) fn item(task: &Task) -> Key {
    Key::Item {
        repo: task.repo.clone(),
        number: task.issue,
    }
}

impl Row {
    pub(super) fn waits(&self) -> BTreeSet<Key> {
        let mut keys = BTreeSet::from([Key::any_rule(), Key::Fold(self.task.clone())]);
        let has_review = self.review.step.is_some() || self.has_pin_correction();
        let nothing_out = has_review && self.routing.nothing_out();
        let waits_place = self.routing.waits_for_place();
        let waiting_review = waits_place
            || self.routing.waits_beside_a_hold()
            || self.routing.waits_for_a_rule()
            || self.routing.quota.is_some()
            || nothing_out;
        if self.wants_room || waits_place || self.routing.quota.is_some() || nothing_out {
            keys.insert(Key::Hand);
        }
        if has_review {
            keys.insert(Key::Main(self.task.repo.clone()));
        }
        if self.wants_room || self.repo_full || waits_place {
            keys.insert(Key::Cap(self.task.repo.clone()));
        }
        if let Some(wait) = self.routing.group.as_deref() {
            keys.insert(Key::Item {
                repo: self.task.repo.clone(),
                number: wait.pr(),
            });
        }
        if self.routing.waits_for_a_rule() {
            let sections = ["tasks_in_hand", "dispatch_hold", "fleet.open_prs"];
            keys.extend(sections.map(|s| Key::Rules(s.into())));
        }
        if self.routing.waits_beside_a_hold() || matches!(self.parked, Some(For::Hold | For::Pause))
        {
            keys.insert(Key::Rules("dispatch_hold".into()));
        }
        keys.extend(
            self.waits
                .now
                .iter()
                .flat_map(|w| w.entries())
                .filter_map(|e| match e {
                    Entry::Issue(task) => Some(item(&task)),
                    _ => None,
                }),
        );
        if let Some(short) = self.waits_for_usage() {
            let offered = short.spent.iter().chain(short.waiting.values().flatten());
            keys.extend(offered.map(|o| Key::login("", &o.account)));
        }
        let needs_login = waiting_review
            || self.waits_for_usage().is_some()
            || self.spent.is_some()
            || matches!(self.parked, Some(For::Owner | For::Allowance));
        if needs_login {
            keys.insert(Key::any_login());
        }
        let needs_host = self.wants_room
            || waiting_review
            || self.spent.is_some()
            || matches!(self.parked, Some(For::Hold));
        if needs_host {
            keys.insert(Key::any_host());
        }
        let bindings = self
            .refused_offers
            .iter()
            .map(|o| &o.binding)
            .chain(self.routing.reviewers());
        for b in bindings {
            keys.insert(Key::Host(b.host.clone()));
            keys.extend(b.account.as_deref().map(|a| Key::login(&b.host, a)));
        }
        keys
    }
}

pub(super) fn rule_keys(changed: &[String]) -> BTreeSet<Key> {
    let mut keys = BTreeSet::new();
    for key in changed {
        let section = |name: &str| {
            key.strip_prefix(name)
                .filter(|r| r.is_empty() || r.starts_with('.'))
                .map(|r| r.strip_prefix('.').unwrap_or_default())
        };
        if let Some(repo) = section("fleet.open_prs") {
            let scope = if repo.is_empty() {
                Key::any_rule()
            } else {
                Key::Cap(repo.into())
            };
            keys.extend([Key::Rules("fleet.open_prs".into()), scope]);
        } else if section("tasks_in_hand").is_some() {
            keys.extend([Key::Hand, Key::Rules("tasks_in_hand".into())]);
        } else if section("dispatch_hold").is_some() {
            keys.extend([Key::Hand, Key::Rules("dispatch_hold".into())]);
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
    let pr_item = |repo: &str, number: u64| Key::Item {
        repo: repo.into(),
        number,
    };
    let mut landed = |repo: &str, issue: Option<u64>, pr: Option<u64>| {
        keys.extend([Key::Main(repo.into()), Key::Cap(repo.into()), Key::Hand]);
        keys.extend([issue, pr].into_iter().flatten().map(|n| pr_item(repo, n)));
    };
    match fact {
        Fact::Rules => {
            let raw = m.body["keys"].as_array().into_iter().flatten();
            let changed: Vec<_> = raw.filter_map(|k| k.as_str().map(str::to_owned)).collect();
            keys.extend(rule_keys(&changed));
        }
        Fact::Reading(r) => drop(keys.insert(Key::Login(r.login.clone()))),
        Fact::Allowance => drop(keys.insert(Key::any_login())),
        Fact::Pull(p) => keys.extend([
            pr_item(&p.repo, p.number),
            Key::Cap(p.repo.clone()),
            Key::Hand,
        ]),
        Fact::Refusal(r) => {
            keys.insert(pr_item(&r.repo, r.pr));
            keys.extend(r.main.as_ref().map(|_| Key::Main(r.repo.clone())));
        }
        Fact::Lander(a) => keys.extend([pr_item(&a.repo, a.pr), Key::Main(a.repo.clone())]),
        Fact::Landed(l) | Fact::Closed(_, Some(l)) => landed(&l.repo, l.issue, l.pr),
        Fact::Closed(t, None) => keys.extend([Key::Hand, Key::Cap(t.repo.clone())]),
        Fact::Turn(_)
        | Fact::Receipt(..)
        | Fact::Done(..)
        | Fact::Answered(_)
        | Fact::Asked(_)
        | Fact::Cleared(_)
        | Fact::Reopened(_) => drop(keys.insert(Key::Hand)),
        Fact::Bound(..) | Fact::Seat(_) if super::room::moved(m) => drop(keys.insert(Key::Hand)),
        Fact::Other
            if m.env.kind == "evt.coordinator.decision"
                && m.body["state"] == "not-acted"
                && m.body["rule"] == expected::RECHECK
                && m.body["action"] == "again" =>
        {
            keys.insert(Key::any_rule());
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
        .chain(bindings.map(|b| &b["host"]))
        .chain(m.body["binding"].get("host"));
    keys.extend(hosts.filter_map(Value::as_str).map(|h| Key::Host(h.into())));
    keys
}

pub(super) fn located(keys: &mut BTreeSet<Key>, m: &Message, fact: &Fact, task: Option<&Task>) {
    keys.extend(touched(m, fact));
    let Some(task) = task else { return };
    keys.insert(Key::Fold(task.clone()));
    let pr_end = matches!(fact, Fact::Pull(_))
        && matches!(
            m.body["kind"].as_str(),
            Some("pull-request-closed" | "pull-request-merged")
        );
    if m.env.kind == "evt.lander.landed" || matches!(fact, Fact::Closed(..)) || pr_end {
        keys.insert(item(task));
    }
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
        let mut add = |key: &Key| tasks.extend(self.0.get(key).into_iter().flatten().cloned());
        for key in keys {
            add(key);
            if let Key::Login(login) = key {
                add(&Key::login("", &login.login));
                if !login.login.is_empty() {
                    add(&Key::any_login());
                }
            } else if let Key::Host(host) = key
                && !host.is_empty()
            {
                add(&Key::any_host());
            }
        }
        tasks
    }
}
