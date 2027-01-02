//! A review uses one retained rules document. A later write matters only
//! where it changes an input of that task.
use super::*;
use crate::review_policy::{Policy, ReviewerRef, glob};

/// Verify the document on the first claim or judgement that needs it.
pub(in crate::dispatch) struct PolicyAt<'a> {
    rules: &'a Doc,
    policy: tokio::sync::OnceCell<PolicyDoc>,
}

impl<'a> PolicyAt<'a> {
    pub(super) fn new(rules: &'a Doc) -> Self {
        Self {
            rules,
            policy: Default::default(),
        }
    }

    pub(in crate::dispatch) async fn get(&self, hub: &dyn Hub) -> Result<&PolicyDoc> {
        self.policy
            .get_or_try_init(|| PolicyDoc::verified(hub, self.rules))
            .await
            .map_err(anyhow::Error::msg)
    }
}

#[derive(Debug)]
pub(super) struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("review inputs changed")
    }
}

impl std::error::Error for Changed {}

pub(in crate::dispatch) enum Step {
    Pick(BTreeSet<String>),
    /// A pick that a hold label can keep back.
    ContractRead(BTreeSet<String>),
    AreaUnserved,
    Landing,
    Designer,
}

impl Step {
    pub(super) fn pick(snapshot: &Snapshot) -> Self {
        // restore_with_policy records a stand for every other task in hand.
        // Even a task with no eligible offer can acquire one in a rules edit.
        Self::Pick(Self::stands(snapshot))
    }

    pub(super) fn contract_read(snapshot: &Snapshot) -> Self {
        Self::ContractRead(Self::stands(snapshot))
    }

    fn stands(snapshot: &Snapshot) -> BTreeSet<String> {
        let tasks = snapshot.stands.keys();
        tasks.map(|task| task.repo.clone()).collect()
    }

    fn matches(&self, pattern: &str, repo: &str) -> bool {
        glob(pattern, repo)
            || matches!(self, Self::Pick(others) | Self::ContractRead(others)
                if others.iter().any(|r| glob(pattern, r)))
    }
}

fn review(value: &Value, repo: &str, step: &Step) -> Option<Policy> {
    let mut policy = Policy::decode(value).ok()?;
    policy.rule.retain(|rule| {
        rule.when
            .repo
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(|p| step.matches(p, repo)))
    });
    let groups: BTreeSet<_> = policy
        .rule
        .iter()
        .flat_map(|r| &r.path)
        .flat_map(|p| &p.stage)
        .filter_map(|stage| match &stage.reviewer {
            Some(ReviewerRef::Named(name)) => Some(name),
            _ => None,
        })
        .collect();
    policy.reviewers.retain(|name, _| groups.contains(name));
    Some(policy)
}

fn rows<'a>(list: &'a Value, repo: &'a str) -> impl Iterator<Item = &'a Value> {
    list.as_array().into_iter().flatten().filter(move |row| {
        row["when"]["repo"].as_array().is_none_or(|patterns| {
            patterns
                .iter()
                .any(|p| p.as_str().is_none_or(|p| glob(p, repo)))
        })
    })
}

fn preferences<'a>(rules: &'a Value, repo: &'a str) -> impl Iterator<Item = &'a Value> {
    rules["fleet"]["prefer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |p| {
            p["work"]
                .as_str()
                .and_then(|w| w.strip_prefix("review:"))
                .is_some_and(|r| matches!(r.trim(), "" | "*") || r.trim() == repo)
        })
}

fn waivers<'a>(rules: &'a Value, task: &'a Task) -> impl Iterator<Item = &'a Value> {
    rules["waivers"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter(move |w| w["repo"] == task.repo && w["issue"] == task.issue)
}

fn architect_hosts<'a>(rules: &'a Value, seat: &'a Value) -> impl Iterator<Item = &'a String> {
    rules["fleet"]["bridge_hosts"]
        .as_object()
        .into_iter()
        .flat_map(|map| map.iter())
        .filter(|(_, seats)| seats.as_array().is_some_and(|names| names.contains(seat)))
        .map(|(host, _)| host)
}

/// The seat rows already agree. Check the placement that Seen::architect
/// uses to credit the bridge's signoff, including its family as a signer.
fn architect_placement(a: &Value, b: &Value) -> Option<&'static str> {
    let mut architects = a["seat"]
        .as_array()?
        .iter()
        .filter(|seat| seat["role"] == "architect");
    let seat = architects.next()?;
    if architects.next().is_some() {
        return None;
    }
    if let Some(login) = seat["account"].as_str() {
        return (a["accounts"][login]["host"] != b["accounts"][login]["host"])
            .then_some("accounts (architect host)");
    }
    let name = &seat["name"];
    (seat["runtime"].is_string() && architect_hosts(a, name).ne(architect_hosts(b, name)))
        .then_some("fleet.bridge_hosts (architect)")
}

fn changed(a: &Value, b: &Value, task: &Task, step: &Step) -> Option<&'static str> {
    let repo = &task.repo;
    for key in ["models", "seat"] {
        if a[key] != b[key] {
            return Some(key);
        }
    }
    if matches!(step, Step::Designer) {
        return None;
    }
    if let Some(part) = architect_placement(a, b) {
        return Some(part);
    }
    let holds = |rules: &Value| rules["lander"]["hold_labels"][repo].clone();
    if matches!(step, Step::ContractRead(_)) && holds(a) != holds(b) {
        return Some("lander.hold_labels");
    }
    if matches!(step, Step::Pick(_) | Step::ContractRead(_)) {
        for key in ["mix", "accounts", "dispatch_hold", "usage_dispatch"] {
            if a[key] != b[key] {
                return Some(key);
            }
        }
        if preferences(a, repo).ne(preferences(b, repo)) {
            return Some("fleet.prefer");
        }
    }
    if a["review"] != b["review"] {
        let old = review(&a["review"], repo, step);
        if old.is_none() || old != review(&b["review"], repo, step) {
            return Some("review");
        }
    }
    if !matches!(step, Step::Landing | Step::AreaUnserved) {
        return None;
    }
    for (key, name) in [
        ("not_run_wait", "stall_limits.not_run_wait"),
        ("not_run_tries", "stall_limits.not_run_tries"),
    ] {
        if matches!(step, Step::Landing) && a["stall_limits"][key] != b["stall_limits"][key] {
            return Some(name);
        }
    }
    if rows(&a["flow"], repo).ne(rows(&b["flow"], repo)) {
        return Some("flow");
    }
    if waivers(a, task).ne(waivers(b, task)) {
        return Some("waivers");
    }
    None
}

pub(in crate::dispatch) async fn check(
    hub: &dyn Hub,
    reading: &Reading,
    task: &Task,
    at: Revision,
    original: Option<&Value>,
    step: &Step,
) -> Result<()> {
    let now = hub.doc_get(RULES).await?.context("missing rules")?;
    if now.revision == at {
        return Ok(());
    }
    // A saved order carries only its revision. If history ran out, pick again.
    let kept;
    let before = match original {
        Some(value) => Some(value),
        None => {
            kept = hub.doc_get_at(RULES, at).await?;
            kept.as_ref().map(|d| &d.value)
        }
    };
    let part = match before {
        Some(value) => changed(value, &now.value, task, step),
        None => Some("retained rules unavailable"),
    };
    if let Some(part) = part {
        eprintln!(
            "coordinator: {}#{} review rules r{} -> r{}: {part} changed, retrying task",
            task.repo, task.issue, at.0, now.revision.0
        );
        return Err(Changed.into());
    }
    reading.seen_rules(now);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_ignores_other_logins_and_runtime_seats() {
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        for seat in [
            json!({"role":"architect","name":"arch","account":"one"}),
            json!({"role":"architect","name":"arch","runtime":"claude"}),
        ] {
            let before = json!({
                "seat":[seat],
                "accounts":{"one":{"host":"first"},"two":{"host":"second"}},
                "fleet":{"bridge_hosts":{"first":["arch","designer"]}}
            });
            let mut after = before.clone();
            after["accounts"]["two"]["host"] = json!("first");
            after["fleet"]["bridge_hosts"] = json!({"first":["arch"],"second":["designer"]});
            for step in [Step::Landing, Step::AreaUnserved] {
                assert_eq!(changed(&before, &after, &task, &step), None);
            }
        }
    }

    #[test]
    fn contract_read_delivery_checks_this_repositorys_hold_labels() {
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        let before = json!({"lander":{"hold_labels":{"demo":["hold"],"other":["freeze"]}}});
        let step = Step::contract_read(&Snapshot::default());
        let mut other = before.clone();
        other["lander"]["hold_labels"]["other"] = json!(["hold"]);
        assert_eq!(changed(&before, &other, &task, &step), None);
        let mut own = before.clone();
        own["lander"]["hold_labels"]["demo"] = json!(["freeze"]);
        assert_eq!(
            changed(&before, &own, &task, &step),
            Some("lander.hold_labels")
        );
    }

    #[test]
    fn only_rows_for_this_repository_and_task_intervene() {
        let task = Task {
            repo: "demo".into(),
            issue: 12,
        };
        let before = json!({});
        let mut after = json!({
            "builder":{"slots":{"worker":2}},
            "tester":{"slots":{"worker":3}},
            "fleet":{"prefer":[{"work":"review: other"}]},
            "waivers":{"one":{"repo":"demo","issue":13}},
            "flow":[{"when":{"repo":["other"]}}]
        });
        let pick = Step::pick(&Snapshot::default());
        assert_eq!(changed(&before, &after, &task, &pick), None);
        assert_eq!(changed(&before, &after, &task, &Step::Landing), None);
        for (key, value, part) in [
            ("/flow/0/when/repo/0", json!("d?mo"), "flow"),
            ("/fleet/prefer/0/work", json!("review: *"), "fleet.prefer"),
            ("/waivers/one/issue", json!(12), "waivers"),
        ] {
            let old = after.clone();
            *after.pointer_mut(key).unwrap() = value;
            let step = if part == "fleet.prefer" {
                &pick
            } else {
                &Step::Landing
            };
            assert_eq!(changed(&old, &after, &task, step), Some(part));
        }
        for (key, value, part) in [
            ("not_run_wait", json!("2m"), "stall_limits.not_run_wait"),
            ("not_run_tries", json!(4), "stall_limits.not_run_tries"),
        ] {
            let mut update = after.clone();
            update["stall_limits"][key] = value;
            assert_eq!(changed(&after, &update, &task, &pick), None);
            assert_eq!(changed(&after, &update, &task, &Step::Landing), Some(part));
        }
        for part in ["accounts", "mix", "models"] {
            let mut update = after.clone();
            update[part] = json!([]);
            assert_eq!(changed(&after, &update, &task, &pick), Some(part));
        }
    }
}
