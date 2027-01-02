/// What a step says when its builder has no `[builder.sdk]` key `name`; [`missing_sdk`]
/// reads it back.
pub fn missing_sdk_reason(name: &str) -> String {
    format!("needs sdk:{name}: set its prefix in [builder.sdk] of this host")
}

/// What a step says when a local run (not a builder job) has no SDK key `name`;
/// [`missing_sdk`] does not read it back.
pub fn missing_sdk_local_reason(name: &str) -> String {
    format!(
        "needs sdk:{name}: send the build to a builder (`--platform PLATFORM` or `hgl-ai build gate`)"
    )
}

/// Check the numeric release tag used by both checkout and retry selection.
pub fn hgraph_release(tag: &str) -> bool {
    tag.len() <= 64
        && tag.split('.').count() == 3
        && tag
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

const MISSING_TAG: &str = "read-only SDK cache lacks tag ";

/// The cache miss reason the builder includes in its SDK refusal.
pub fn missing_tag_reason(tag: &str) -> String {
    format!("{MISSING_TAG}{tag}")
}

/// The driver reports selection failures before any step runs. The same
/// build-level reason also reaches gate clients through the verdict alone.
pub fn missing_hgraph_tag(reason: &str) -> Option<&str> {
    let tag = reason
        .strip_prefix("sdk:hgraph-sdks: ")?
        .strip_prefix(MISSING_TAG)?;
    hgraph_release(tag).then_some(tag)
}

use crate::Need;
pub fn missing_sdk(reason: &str) -> Option<&str> {
    if missing_hgraph_tag(reason).is_some() {
        return Some("hgraph-sdks");
    }
    let rest = reason.strip_prefix("needs sdk:")?;
    let (name, hint) = rest.split_once(':')?;
    (hint
        .trim_start()
        .starts_with("set its prefix in [builder.sdk]")
        && Need::parse(&format!("sdk:{name}")).is_ok())
    .then_some(name)
}

use anyhow::{Result, bail, ensure};
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use serde_json::{Value, json};

pub type MainTargets = std::collections::BTreeSet<(String, String, String)>;

/// Check the declaration on every read. Admission also has the targets at head.
pub(crate) fn check_main_matrix(body: &Value, expected: Option<&MainTargets>) -> Result<()> {
    fn target(row: &Value) -> Result<(String, String, String)> {
        let part = |k: &str| {
            row[k]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("missing main target {k}"))
        };
        Ok((part("unit")?, part("platform")?, part("arch")?))
    }
    let own = target(body)?;
    if let Some(expected) = expected {
        ensure!(expected.contains(&own), "pair outside main matrix");
    }
    let Some(matrix) = body.get("matrix") else {
        return Ok(());
    };
    let mut targets = MainTargets::new();
    let mut ids = std::collections::BTreeSet::new();
    for row in matrix
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("invalid main matrix"))?
    {
        let pair = target(row)?;
        let id = row["id"].as_str().unwrap_or_default();
        crate::build::check_build_id(id)?;
        ensure!(ids.insert(id), "duplicate main build ID");
        ensure!(pair != own || body["id"] == id, "wrong main build ID");
        ensure!(targets.insert(pair), "duplicate main target");
    }
    ensure!(targets.contains(&own), "missing own main target");
    if let Some(expected) = expected {
        ensure!(
            &targets == expected,
            "main matrix does not match the repository at head"
        );
    }
    Ok(())
}

/// req.builder.run keeps the body as received, including fields a newer
/// bridge may have added. This is the immutable input for again and fresh.
pub fn check(m: &Message) -> Result<()> {
    let b = &m.body;
    let env = &m.env;
    if env.v == 4 || b["purpose"] == "main" {
        ensure!(
            env.v == 4
                && b["purpose"] == "main"
                && env.sender == "operator"
                && env.reply.is_some()
                && env.until.is_some(),
            "main requires an operator v4 request"
        );
        let wire = m.to_json();
        ensure!(
            ["seat", "seat_parts", "role"]
                .iter()
                .all(|k| wire["env"].get(k).is_none()),
            "main has no seat"
        );
        if let Some(a) = &env.about {
            ensure!(
                a.issue.is_none()
                    && a.pr.is_none()
                    && a.repo.as_ref().is_none_or(|s| b["repo"] == *s)
                    && a.head.as_ref().is_none_or(|s| b["head"] == *s),
                "wrong main scope"
            );
        }
        ensure!(
            [
                "cold",
                "keep_going",
                "recipe_rev",
                "requester",
                "notify",
                "test",
                "steps",
                "host",
                "tree",
                "full",
                "measurement",
                "worktree_trigger",
                "compile_only",
                "issue",
                "pr",
                "base",
                "for",
                "without",
                "life",
                "ready_alternatives"
            ]
            .iter()
            .all(|k| b.get(k).is_none()),
            "main takes no task or build options"
        );
        return check_main_matrix(b, None);
    }
    if let Some(options) = b.get("compile_only") {
        ensure!(
            env.v == 3
                && options.is_object()
                && b["purpose"] == "gate"
                && b.get("test").is_none()
                && b.get("steps").is_none(),
            "compile_only requires a v3 gate without a test handoff or step selection"
        );
        let mut seen = std::collections::BTreeSet::new();
        for name in options["quick_steps"].as_array().into_iter().flatten() {
            ensure!(seen.insert(name.as_str()), "duplicate quick step");
        }
    }
    let about = env.about.as_ref();
    let same_repo = about.is_some_and(|a| a.repo.as_deref() == b["repo"].as_str());
    let same_head = about.is_some_and(|a| a.head.as_deref() == b["head"].as_str());
    if b.get("ready_alternatives").is_some() {
        ensure!(
            b["purpose"] == "ready"
                && b["unit"] != "repository"
                && b["host"].is_null()
                && b["platform"].is_string()
                && b["arch"].is_string(),
            "Ready alternatives require an unpinned unit with a default platform and architecture"
        );
    }
    ensure!(
        b["notify_parts"].is_null(),
        "only the bridge names a worker or topic"
    );
    if matches!(b["purpose"].as_str(), Some("gate" | "release" | "artifact")) {
        ensure!(
            b["notify"].is_null() && env.from_seat().is_none(),
            "only role builds notify a seat"
        );
    }
    if b["purpose"] == "iterate"
        && !debugger(&env.sender, env.role.as_deref())
        && !(names_nothing(b) && implementor(&env.sender, env.role.as_deref()))
    {
        named_steps(b)?;
    }
    match b["purpose"].as_str() {
        Some("iterate") if env.sender == "operator" => {
            ensure!(
                env.from_seat().is_none()
                    && b["notify"].is_null()
                    && b["tree"].is_null()
                    && b["test"].is_null()
                    && b["worktree_trigger"] == "manual"
                    && about
                        .is_none_or(|a| same_repo && same_head && a.issue == b["issue"].as_u64()),
                "operator iterate requires manual --steps on one pushed change without a seat or test handoff"
            );
        }
        Some("gate") => ensure!(
            env.sender == "lander"
                && same_repo
                && same_head
                && about.and_then(|a| a.pr) == b["issue"].as_u64(),
            "gate does not match the lander's PR"
        ),
        Some("release" | "artifact") => {
            let sender = if b["purpose"] == "release" {
                "release"
            } else {
                "operator"
            };
            ensure!(
                env.sender == sender && (about.is_none() || same_repo && same_head),
                "wrong sender or commit"
            );
        }
        Some("ready" | "custom" | "iterate") => {
            ensure!(env.from_seat().is_some(), "no asking seat");
            ensure!(
                env.sender.starts_with("bridge.")
                    && env.role.is_some()
                    && same_repo
                    && about.and_then(|a| a.issue) == b["issue"].as_u64(),
                "role does not match task"
            );
            if let Some(Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. }) =
                env.from_seat()
            {
                ensure!(
                    b["repo"] == repo.as_str() && b["issue"].as_u64() == Some(issue),
                    "the asking seat has another task"
                );
            }
            // Only a control seat may repeat its stamped name.
            ensure!(
                b["notify"].is_null() || b["notify"].as_str() == env.seat.as_deref(),
                "foreign notification seat"
            );
            ensure!(
                b["purpose"] == "custom" || about.is_none_or(|a| a.head.is_none()) || same_head,
                "wrong pushed head"
            );
            if let Some(key) = b["tree"].as_str() {
                let prefix = format!(
                    "{}={}={}=",
                    &env.sender[7..],
                    b["repo"].as_str().unwrap(),
                    b["issue"]
                );
                ensure!(key.starts_with(&prefix), "wrong task tree");
            }
        }
        _ => bail!("unknown purpose"),
    }
    if let Some(base) = b["base"].as_str() {
        crate::build::check_base(base)?;
    }
    if let Some(steps) = b["steps"].as_array() {
        ensure!(!steps.is_empty(), "no steps requested");
    }
    check_tests(b)?;
    ensure!(
        b["worktree_trigger"] != "manual" || b["steps"].is_array(),
        "manual requires steps"
    );
    ensure!(
        hub::is_repo(b["repo"].as_str().unwrap_or_default()),
        "invalid repository"
    );
    Ok(())
}

/// Only the bridge stamp identifies the debugger's existing roles run-build.
pub(crate) fn debugger(sender: &str, role: Option<&str>) -> bool {
    sender.starts_with("bridge.") && role == Some("debugger")
}

/// The author of a change, by the bridge's stamp. Its builds keep to the TEST slots.
fn implementor(sender: &str, role: Option<&str>) -> bool {
    sender.starts_with("bridge.") && role == Some("implementor")
}

/// Whether `request` is an implementor's for a build of the steps that it names. Without `manual`
/// they keep to their `on`, and no rule limits them (hgl-ai#7868).
pub(crate) fn author_names_steps(request: &Value) -> bool {
    let (env, b) = (&request["env"], &request["body"]);
    b["purpose"] == "iterate"
        && implementor(
            env["sender"].as_str().unwrap_or_default(),
            env["role"].as_str(),
        )
        && trigger(b) == crate::build::Trigger::Manual
}

/// The first step of `b` that is not in the list `allowed`. Without a list each one may be named.
pub(crate) fn unlisted<'a>(b: &'a Value, allowed: &Value) -> Option<&'a str> {
    let allowed = allowed.as_array()?;
    let named = b["steps"].as_array()?;
    let bad = named.iter().find(|step| !allowed.contains(step))?;
    Some(bad.as_str().unwrap_or_default())
}

/// The default build steps of the unit run, checks among them, without a tester handoff.
fn names_nothing(b: &Value) -> bool {
    b["steps"].is_null() && b["test"].is_null()
}

pub(crate) fn named_steps(b: &Value) -> Result<()> {
    let named = |v: &Value| {
        v.as_array().is_some_and(|steps| {
            !steps.is_empty()
                && steps
                    .iter()
                    .all(|s| s.as_str().is_some_and(|s| !s.is_empty()))
        })
    };
    ensure!(
        named(&b["steps"]) || named(&b["test"]["steps"]),
        "Name at least one test, e.g. --steps parser,unit"
    );
    Ok(())
}

/// The tester runs a list of tests only if it names each of them once. It
/// refuses the event of any other build, and the asker would wait for good.
pub fn check_tests(body: &Value) -> Result<()> {
    let Some(steps) = body["test"]["steps"].as_array() else {
        return Ok(());
    };
    ensure!(!steps.is_empty(), "no steps requested");
    let mut named = std::collections::BTreeSet::new();
    for step in steps {
        ensure!(named.insert(step.as_str()), "test {step} is named twice");
    }
    Ok(())
}

pub fn asked_body(asked: &Value) -> &Value {
    if asked["request"].is_object() {
        &asked["request"]["body"]
    } else {
        &asked["event"]["body"]
    }
}

pub fn trigger(body: &Value) -> crate::build::Trigger {
    use crate::build::Trigger;
    if let Ok(trigger) = serde_json::from_value(body["worktree_trigger"].clone()) {
        trigger
    } else if body["purpose"] == "release" {
        Trigger::ReleaseTag
    } else if body["purpose"] == "artifact" || body["purpose"] == "main" {
        Trigger::Full
    } else {
        Trigger::PullRequest {
            base: None,
            full: body["full"] == true
                || (matches!(body["purpose"].as_str(), Some("iterate" | "custom"))
                    && body["steps"].is_array()),
        }
    }
}

pub fn handoff(body: &Value) -> Option<Value> {
    if body["compile_only"].is_object() {
        return None;
    }
    match body["purpose"].as_str()? {
        "main" => None,
        "iterate" | "custom" => body.get("test").cloned(),
        _ => Some(json!({"release":true})),
    }
}

/// Delivery ids, deadlines and reply subjects may change on retry. Keep
/// the first ask for publication. A seat cannot take over another's id.
pub(crate) fn same_ask(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = (&a["request"], &b["request"]);
    if a["body"]["purpose"] == "main" || b["body"]["purpose"] == "main" {
        return false;
    }
    a.is_object()
        && b.is_object()
        && ["kind", "v", "sender", "role", "seat", "seat_parts", "about"]
            .iter()
            .all(|k| a["env"][k] == b["env"][k])
        && [
            "compile_only",
            "measurement",
            "id",
            "repo",
            "head",
            "base",
            "issue",
            "steps",
            "recipe_rev",
            "keep_going",
            "cold",
            "tree",
            "worktree_trigger",
            "full",
            "notify",
            "requester",
            "purpose",
            "unit",
            "platform",
            "arch",
            "ready_alternatives",
            "host",
            "for",
            "test",
        ]
        .iter()
        .all(|k| a["body"][k] == b["body"][k])
        // A build of main is of no task, and nothing reads its `life`.
        && (matches!(a["body"]["purpose"].as_str(), Some("release" | "artifact"))
            || a["body"]["life"] == b["body"]["life"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_triggers_and_named_steps_follow_the_builders_plan() {
        use crate::build::Trigger;
        for t in [
            Trigger::Manual,
            Trigger::Nightly,
            Trigger::ReleaseTag,
            Trigger::Full,
            Trigger::WorkflowDispatch,
            Trigger::PullRequest {
                base: None,
                full: false,
            },
        ] {
            assert_eq!(
                trigger(&json!({"purpose":"iterate","steps":["compile"],"worktree_trigger":t})),
                t
            );
        }
        assert_eq!(
            trigger(&json!({"purpose":"iterate","steps":["compile"]})),
            Trigger::PullRequest {
                base: None,
                full: true
            }
        );
        assert_eq!(
            trigger(&json!({"purpose":"gate","full":false})),
            Trigger::PullRequest {
                base: None,
                full: false
            }
        );
        assert_eq!(trigger(&json!({"purpose":"artifact"})), Trigger::Full);
        assert_eq!(trigger(&json!({"purpose":"release"})), Trigger::ReleaseTag);
    }

    #[test]
    fn a_retry_changes_delivery_but_not_the_ask() {
        let first = json!({"request":{"env":{"sender":"bridge.host-a","seat":"seat-a","reply":"first"},"body":{"purpose":"ready","unit":"builder"}}});
        let mut next = first.clone();
        next["request"]["env"]["reply"] = "another".into();
        next["request"]["body"]["future"] = "ignored".into();
        assert!(same_ask(&first, &next));
        for (part, key) in [
            ("env", "seat"),
            ("env", "seat_parts"),
            ("env", "role"),
            ("env", "sender"),
            ("env", "about"),
            ("body", "unit"),
            ("body", "test"),
            ("body", "head"),
            ("body", "tree"),
            ("body", "life"),
        ] {
            let mut changed = next.clone();
            changed["request"][part][key] = "other".into();
            assert!(!same_ask(&first, &changed));
        }
        for (purpose, same) in [
            ("ready", false),
            ("iterate", false),
            ("custom", false),
            ("gate", false),
            ("release", true),
            ("artifact", true),
        ] {
            let mut none = first.clone();
            none["request"]["body"]["purpose"] = purpose.into();
            let mut one = none.clone();
            one["request"]["body"]["life"] = 118204.into();
            let mut later = none.clone();
            later["request"]["body"]["life"] = 118205.into();
            for (a, b) in [(&none, &one), (&one, &none), (&one, &later)] {
                assert_eq!(same_ask(a, b), same, "{purpose}");
            }
        }
    }
}
