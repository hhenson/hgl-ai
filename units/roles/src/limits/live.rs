//! Operating overrides from the rules document already read by the turn.
use super::*;
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, future::Future};

const FILE: &str = "rules-settings-by-host.json";

// A turn and its child operations share one snapshot. Other invocations, including health
// probes and follow, have no turn's rules document.
tokio::task_local! {
    static LIVE: RefCell<Live>;
}

struct Live {
    host: String,
    set: Set,
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    observed_revision: u64,
    usable_revision: u64,
    set: Set,
    refused: Option<String>,
}

pub(crate) async fn scope<T>(host: &str, turn: impl Future<Output = T>) -> T {
    LIVE.scope(
        RefCell::new(Live {
            host: host.to_owned(),
            set: Set::new(),
        }),
        turn,
    )
    .await
}

pub(super) fn apply(limits: &mut Limits) {
    let _ = LIVE.try_with(|live| limits.set.extend(live.borrow().set.clone()));
}

pub(crate) fn received(env: &Env, revision: u64, rules: &Value) {
    if rules.is_null() {
        return;
    }
    let _ = LIVE.try_with(|live| {
        let mut live = live.borrow_mut();
        let local = Limits::read_host(env);
        let kept = crate::turn::state_dir(env)
            .map_err(io::Error::other)
            .and_then(Kept::open)
            .inspect_err(|why| tracing::warn!("cannot lock operating rules settings: {why}"))
            .ok();
        let mut hosts = kept
            .as_ref()
            .and_then(|kept| saved(&kept.dir))
            .unwrap_or_default();
        let state = hosts.entry(live.host.clone()).or_default();
        let candidate = select(rules.get("roles"), &live.host)
            .and_then(|set| bundle_fits(&local, &set).map(|()| set));
        if revision >= state.observed_revision {
            state.observed_revision = revision;
            state.refused = candidate.as_ref().err().cloned();
            if let Some(why) = &state.refused {
                tracing::warn!("roles operating rules refused: {why}");
            }
        }
        if let Ok(set) = candidate
            && revision >= state.usable_revision
        {
            state.usable_revision = revision;
            state.set = set;
        }
        live.set = validate_saved(&state.set)
            .and_then(|set| effective(&local, set).ok())
            .unwrap_or_default();
        if let Some(kept) = kept
            && let Err(why) = persist(&kept.dir, &hosts)
        {
            tracing::warn!("cannot keep operating rules settings: {why}");
        }
    });
}

fn counts() -> impl Iterator<Item = &'static Count> {
    COUNTS
        .into_iter()
        .filter(|count| !matches!(count.name, "cargo_build_jobs" | "rust_test_threads"))
}

fn bounds() -> impl Iterator<Item = (&'static str, std::ops::RangeInclusive<u64>)> {
    ALL.into_iter()
        .filter(|wait| wait.name != HELP_ANSWER.name)
        .map(|wait| (wait.name, wait.least..=wait.most))
        .chain(counts().map(|count| (count.name, count.least..=count.most)))
        .map(|(name, range)| {
            if name == MERGE_LOST_LINES.name {
                (name, 0..=9_007_199_254_740_991)
            } else {
                (name, range)
            }
        })
}

fn select(roles: Option<&Value>, host: &str) -> Result<Set, String> {
    let Some(roles) = roles else {
        return Ok(Set::new());
    };
    if !roles.is_object() {
        return Err("roles must be an object".into());
    }
    let mut set = Set::new();
    let on_host = |name| match roles.get(name) {
        None => Ok(None),
        Some(map) if map.is_object() => Ok(map.get(host)),
        Some(_) => Err(format!("roles.{name} must be an object by host")),
    };
    for (name, range) in bounds() {
        if let Some(value) = on_host(name)? {
            if !value.as_u64().is_some_and(|n| range.contains(&n)) {
                return Err(format!(
                    "roles.{name} must be an integer from {} to {}",
                    range.start(),
                    range.end()
                ));
            }
            set.insert(name.to_owned(), value.clone());
        }
    }
    if let Some(value) = on_host(MERGE_MAIN.name)? {
        if !value.is_boolean() {
            return Err("roles.merge_main must be a boolean".into());
        }
        set.insert(MERGE_MAIN.name.to_owned(), value.clone());
    }
    Ok(set)
}

fn bundle_fits(local: &Limits, set: &Set) -> Result<(), String> {
    let value = |count: &Count| {
        set.get(count.name)
            .and_then(Value::as_u64)
            .unwrap_or_else(|| local.count(count))
    };
    if value(&BUNDLE_LEAST) > value(&BUNDLE_MOST) {
        return Err("bundle_least is more than bundle_most".into());
    }
    Ok(())
}

fn effective(local: &Limits, mut set: Set) -> Result<Set, String> {
    bundle_fits(local, &set)?;
    if BUNDLES.iter().any(|count| set.contains_key(count.name)) {
        for count in BUNDLES {
            set.entry(count.name.to_owned())
                .or_insert_with(|| local.count(count).into());
        }
    }
    Ok(set)
}

fn validate_saved(set: &Set) -> Option<Set> {
    let roles = Value::Object(
        set.iter()
            .map(|(name, value)| (name.clone(), serde_json::json!({ "saved": value })))
            .collect(),
    );
    select(Some(&roles), "saved").ok()
}

type Hosts = BTreeMap<String, Saved>;

fn saved(dir: &Path) -> Option<Hosts> {
    serde_json::from_str(&read_file(&dir.join(FILE)).ok()?).ok()
}

fn persist(dir: &Path, state: &Hosts) -> io::Result<()> {
    let bytes = serde_json::to_vec(state)?;
    let path = dir.join(FILE);
    if read_file(&path).is_ok_and(|text| text.as_bytes() == bytes) {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.persist(path)?;
    Ok(())
}

pub(crate) fn health(dir: &Path) -> impl Iterator<Item = (String, Option<String>)> {
    saved(dir)
        .into_iter()
        .flatten()
        .filter_map(|(host, state)| {
            let values = validate_saved(&state.set)?
                .into_iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(" ");
            let detail = if values.is_empty() {
                "no operating overrides in the last rules read".to_owned()
            } else {
                format!("last usable rules settings: {values}")
            };
            Some((format!("{host}: {detail}"), state.refused))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_turn_uses_its_hosts_overrides_and_removal_restores_local_values() {
        let host = HostFile::new();
        host.roles(
            "bundle_most = 6\ncomment_bytes = 2048\nrecord_repos = ['local']\n\
             clone_url = 'https://forge.invalid/{repo}'",
        );
        let rules: Value = serde_json::from_str(include_str!(
            "../../../../contracts/rules/doc.rules.v2.examples/ok/operating-hosts.json"
        ))
        .unwrap();
        scope("build-a", async {
            let mut rules = rules;
            rules["roles"]["forge_answer"] = json!({"build-a": 900, "build-b": 20});
            rules["roles"]["bundle_least"] = json!({"build-a": 5});
            rules["roles"]["comment_bytes"] = json!({"build-a": 4096});
            rules["roles"]["turn_gib"]["build-a"] = json!(32);
            rules["roles"]["record_repos"] = json!({"build-a": ["other"]});
            rules["roles"]["clone_url"] = json!({"build-a": "https://other.invalid/{repo}"});
            received(&host.env, 2, &rules);
            let limits = Limits::read(&host.env);
            assert_eq!(limits.get(&FORGE_ANSWER).as_secs(), 900);
            assert_eq!(limits.count(&BUNDLE_LEAST), 5);
            assert_eq!(limits.count(&BUNDLE_MOST), 6);
            assert_eq!(limits.count(&COMMENT_BYTES), 4096);
            assert_eq!(limits.count(&TURN_GIB), 32);
            assert!(limits.off(&MERGE_MAIN).is_some());
            assert_eq!(limits.record_repos().collect::<Vec<_>>(), ["local"]);
            assert_eq!(
                limits.clone_url("demo").unwrap(),
                "https://forge.invalid/demo"
            );
        })
        .await;
        scope("build-a", async {
            received(
                &host.env,
                2,
                &json!({"roles": {"forge_answer": {"build-a": 120, "build-b": 20}}}),
            );
            assert_eq!(Limits::read(&host.env).get(&FORGE_ANSWER).as_secs(), 120);
        })
        .await;
        scope("build-a", async {
            received(
                &host.env,
                2,
                &json!({"roles": {"forge_answer": {"build-b": 20}}}),
            );
            let limits = Limits::read(&host.env);
            assert_eq!(limits.get(&FORGE_ANSWER).as_secs(), 600);
            assert_eq!(limits.count(&BUNDLE_LEAST), 4);
            assert_eq!(limits.count(&COMMENT_BYTES), 2048);
            assert_eq!(limits.count(&TURN_GIB), 16);
            assert!(limits.off(&MERGE_MAIN).is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_bad_override_keeps_the_last_usable_values_and_reports_the_refusal() {
        let host = HostFile::new();
        host.roles("bundle_most = 6");
        scope("build-a", async {
            received(
                &host.env,
                2,
                &json!({"roles": {"bundle_least": {"build-a": 5}, "skill_bytes": {"build-a": 0}}}),
            );
        })
        .await;
        for (field, value, why) in [
            (
                "bundle_least",
                json!(7),
                "bundle_least is more than bundle_most",
            ),
            (
                "forge_answer",
                json!(9),
                "roles.forge_answer must be an integer from 10 to 3600",
            ),
            (
                "merge_main",
                json!(null),
                "roles.merge_main must be a boolean",
            ),
        ] {
            scope("build-a", async {
                let mut rules = json!({"roles": {"skill_bytes": {"build-a": 1024}}});
                rules["roles"][field] = json!({"build-a": value});
                received(&host.env, 2, &rules);
                let limits = Limits::read(&host.env);
                assert_eq!(limits.count(&BUNDLE_LEAST), 5);
                assert_eq!(limits.count(&SKILL_BYTES), 0);
                let (detail, refusal) = health(&crate::turn::state_path(&host.env).unwrap())
                    .next()
                    .unwrap();
                assert_eq!(refusal.as_deref(), Some(why));
                assert!(detail.contains("skill_bytes=0"), "{detail}");
            })
            .await;
        }
    }

    #[tokio::test]
    async fn saved_overrides_follow_revision_order_independently_per_host() {
        let host = HostFile::new();
        host.roles("bundle_most = 6");
        scope("build-a", async {
            received(
                &host.env,
                5,
                &json!({"roles": {"bundle_least": {"build-a": 5}}}),
            );
        })
        .await;
        scope("build-b", async {
            received(
                &host.env,
                8,
                &json!({"roles": {"bundle_least": {"build-b": 2}}}),
            );
        })
        .await;
        host.roles("bundle_most = 8");
        scope("build-a", async {
            received(
                &host.env,
                4,
                &json!({"roles": {"bundle_least": {"build-a": 2}}}),
            );
            received(
                &host.env,
                6,
                &json!({"roles": {"bundle_least": {"build-a": 9}}}),
            );
            let limits = Limits::read(&host.env);
            assert_eq!(limits.count(&BUNDLE_LEAST), 5);
            assert_eq!(limits.count(&BUNDLE_MOST), 8);
        })
        .await;
        host.roles("bundle_least = 3\nbundle_most = 4");
        scope("build-a", async {
            received(
                &host.env,
                6,
                &json!({"roles": {"bundle_least": {"build-a": 9}}}),
            );
            let limits = Limits::read(&host.env);
            assert_eq!(limits.count(&BUNDLE_LEAST), 3);
            assert_eq!(limits.count(&BUNDLE_MOST), 4);
        })
        .await;
        scope("build-b", async {
            received(
                &host.env,
                9,
                &json!({"roles": {"bundle_least": {"build-b": 9}}}),
            );
            assert_eq!(Limits::read(&host.env).count(&BUNDLE_LEAST), 2);
        })
        .await;
    }
    #[tokio::test]
    async fn a_delayed_usable_reply_updates_fallback_without_clearing_a_newer_refusal() {
        let host = HostFile::new();
        let good = |gib| json!({"roles": {"turn_gib": {"build-a": gib}}});
        for (revision, gib, expected) in [(4, 24, 24), (6, 1, 24), (5, 32, 32), (7, 1, 32)] {
            scope("build-a", async {
                received(&host.env, revision, &good(gib));
                assert_eq!(Limits::read(&host.env).count(&TURN_GIB), expected);
            })
            .await;
            if revision >= 5 {
                let hosts = saved(&crate::turn::state_path(&host.env).unwrap()).unwrap();
                assert!(hosts["build-a"].refused.is_some());
                assert_eq!(hosts["build-a"].observed_revision, revision.max(6));
            }
        }
    }

    #[tokio::test]
    async fn a_turn_keeps_the_bundle_and_other_overrides_across_local_edits() {
        let host = HostFile::new();
        host.roles("bundle_most = 6");
        scope("build-a", async {
            received(
                &host.env,
                1,
                &json!({"roles": {"bundle_least": {"build-a": 5}, "turn_gib": {"build-a": 32}}}),
            );
            let limits = host.roles("bundle_most = 4");
            assert_eq!(limits.count(&BUNDLE_LEAST), 5);
            assert_eq!(limits.count(&BUNDLE_MOST), 6);
            assert_eq!(limits.count(&TURN_GIB), 32);
        })
        .await;
    }
}
