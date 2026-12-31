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

    pub(in crate::dispatch) async fn get(&self, hub: &dyn Hub) -> &PolicyDoc {
        self.policy
            .get_or_init(|| PolicyDoc::verified(hub, self.rules))
            .await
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

fn review(value: &Value, repo: &str) -> Option<Policy> {
    let mut policy = Policy::decode(value).ok()?;
    policy.rule.retain(|rule| {
        rule.when
            .repo
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(|p| glob(p, repo)))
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

fn changed(a: &Value, b: &Value, task: &Task) -> Option<&'static str> {
    let repo = &task.repo;
    for key in [
        "mix",
        "accounts",
        "models",
        "seat",
        "dispatch_hold",
        "usage_dispatch",
        "stall_limits",
    ] {
        if a[key] != b[key] {
            return Some(key);
        }
    }
    if a["review"] != b["review"] {
        let old = review(&a["review"], repo);
        if old.is_none() || old != review(&b["review"], repo) {
            return Some("review");
        }
    }
    if rows(&a["flow"], repo).ne(rows(&b["flow"], repo)) {
        return Some("flow");
    }
    if waivers(a, task).ne(waivers(b, task)) {
        return Some("waivers");
    }
    if preferences(a, repo).ne(preferences(b, repo)) {
        return Some("fleet.prefer");
    }
    None
}

pub(in crate::dispatch) async fn check(
    hub: &dyn Hub,
    task: &Task,
    at: Revision,
    original: Option<&Value>,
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
        Some(value) => changed(value, &now.value, task),
        None => Some("retained rules unavailable"),
    };
    if let Some(part) = part {
        eprintln!(
            "coordinator: {}#{} review rules r{} -> r{}: {part} changed, retrying task",
            task.repo, task.issue, at.0, now.revision.0
        );
        return Err(Changed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(changed(&before, &after, &task), None);
        for (key, value, part) in [
            ("/flow/0/when/repo/0", json!("d?mo"), "flow"),
            ("/fleet/prefer/0/work", json!("review: *"), "fleet.prefer"),
            ("/waivers/one/issue", json!(12), "waivers"),
        ] {
            let old = after.clone();
            *after.pointer_mut(key).unwrap() = value;
            assert_eq!(changed(&old, &after, &task), Some(part));
        }
        for part in ["accounts", "mix", "models"] {
            let mut update = after.clone();
            update[part] = json!([]);
            assert_eq!(changed(&after, &update, &task), Some(part));
        }
    }
}
