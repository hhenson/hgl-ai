//! Operating overrides from the rules document already read by the turn.
use super::*;
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, future::Future};

const FILE: &str = "rules-settings.json";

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
    host: String,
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

pub(crate) fn received(env: &Env, rules: &Value) {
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
        let (set, refused) = match select(&local, rules.get("roles"), &live.host) {
            Ok(set) => (set, None),
            Err(why) => {
                tracing::warn!("roles operating rules refused: {why}");
                let set = kept
                    .as_ref()
                    .and_then(|kept| saved(&kept.dir))
                    .filter(|saved| saved.host == live.host)
                    .and_then(|saved| validate_saved(&local, saved.set))
                    .unwrap_or_default();
                (set, Some(why))
            }
        };
        if let Some(kept) = kept {
            let state = Saved {
                host: live.host.clone(),
                set: set.clone(),
                refused,
            };
            if let Err(why) = persist(&kept.dir, &state) {
                tracing::warn!("cannot keep operating rules settings: {why}");
            }
        }
        live.set = set;
    });
}

fn counts() -> impl Iterator<Item = &'static Count> {
    COUNTS
        .into_iter()
        .filter(|count| !matches!(count.name, "cargo_build_jobs" | "rust_test_threads"))
}

fn bounds() -> impl Iterator<Item = (&'static str, std::ops::RangeInclusive<u64>)> {
    ALL.into_iter()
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

fn select(local: &Limits, roles: Option<&Value>, host: &str) -> Result<Set, String> {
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
    // Keep an overridden pair together, including any inherited value needed to validate it.
    if BUNDLES.iter().any(|count| set.contains_key(count.name)) {
        for count in BUNDLES {
            set.entry(count.name.to_owned())
                .or_insert_with(|| local.count(count).into());
        }
        sizes(&set)?;
    }
    Ok(set)
}

fn validate_saved(local: &Limits, set: Set) -> Option<Set> {
    let roles = Value::Object(
        set.into_iter()
            .map(|(name, value)| (name, serde_json::json!({ "saved": value })))
            .collect(),
    );
    select(local, Some(&roles), "saved").ok()
}

fn saved(dir: &Path) -> Option<Saved> {
    serde_json::from_str(&read_file(&dir.join(FILE)).ok()?).ok()
}

fn persist(dir: &Path, state: &Saved) -> io::Result<()> {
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

pub(crate) fn health(dir: &Path) -> Option<(String, Option<String>)> {
    let state = saved(dir)?;
    let values = validate_saved(&Limits::default(), state.set)?
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    let detail = if values.is_empty() {
        "no operating overrides in the last rules read".to_owned()
    } else {
        format!("last usable rules settings: {values}")
    };
    Some((detail, state.refused))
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
            received(&host.env, &rules);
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
                &json!({"roles": {"forge_answer": {"build-a": 120, "build-b": 20}}}),
            );
            assert_eq!(Limits::read(&host.env).get(&FORGE_ANSWER).as_secs(), 120);
        })
        .await;
        scope("build-a", async {
            received(
                &host.env,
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
                received(&host.env, &rules);
                let limits = Limits::read(&host.env);
                assert_eq!(limits.count(&BUNDLE_LEAST), 5);
                assert_eq!(limits.count(&SKILL_BYTES), 0);
                let (detail, refusal) =
                    health(&crate::turn::state_path(&host.env).unwrap()).unwrap();
                assert_eq!(refusal.as_deref(), Some(why));
                assert!(detail.contains("skill_bytes=0"), "{detail}");
            })
            .await;
        }
    }
}
