//! Recipe compatibility with live builders.

mod readers;
pub use readers::{
    OldReader, RECIPE_SCHEMA, check_readers, reader_diagnostics, reader_gaps, reader_version,
};

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuilderRecord, Platform};
use serde::Serialize;

use crate::recipe::{Need, Recipe};
use crate::store::{self, StoreError};

/// One tool a builder confirmed missing, with the steps that need it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingTool {
    pub name: String,
    pub steps: Vec<String>,
    pub install: String,
}

/// The tools one live builder lacks for one recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuilderMissingTools {
    pub repo: String,
    pub builder: String,
    pub platform: Platform,
    pub missing: Vec<MissingTool>,
}

/// The platform's provisioning command for `tool`.
pub fn install_command(platform: Platform, tool: &str) -> String {
    match platform {
        Platform::Linux => format!("sudo apt install {tool}"),
        Platform::Macos => format!("brew install {tool}"),
        Platform::Windows => format!("choco install {tool}"),
    }
}

/// A builder that can serve the recipe now: not retired, within its power grace, and with a
/// fresh heartbeat when awake. Sleeping lanes remain eligible until their grace expires.
fn live(builder: &BuilderRecord, now: i64) -> bool {
    if builder.state == "retired" {
        return false;
    }
    if let Some(end) = builder.power.grace_until() {
        return now < end;
    }
    hgl_ai_proto::parse_stamp(&builder.updated_at).is_some_and(|updated| {
        now.saturating_sub(updated.timestamp()) <= hgl_ai_bus::HOSTS_TTL.as_secs() as i64
    })
}

fn requirements(recipe: &Recipe, platform: Platform) -> impl Iterator<Item = (String, &str)> {
    recipe
        .steps
        .iter()
        .filter(move |step| step.applies(platform))
        .flat_map(|step| {
            step.needs().into_iter().filter_map(|need| match need {
                Need::Tool(tool) => Some((tool, step.name.as_str())),
                _ => None,
            })
        })
}

/// Revisions also detect activations that keep the same tool requirements.
#[derive(PartialEq, Eq)]
pub struct RecipeTools {
    revisions: Vec<u64>,
    pub tools: BTreeSet<String>,
}

pub async fn active_recipe_tools(
    bus: &Bus,
    platform: Platform,
) -> Result<RecipeTools, hgl_ai_bus::BusError> {
    let mut snapshot = RecipeTools {
        revisions: Vec::new(),
        tools: BTreeSet::new(),
    };
    for key in bus.build_keys("recipe.").await? {
        let repo = &key["recipe.".len()..];
        match store::recipe_get(bus, repo, None).await {
            Ok(Some(stored)) => {
                snapshot.revisions.push(stored.revision);
                snapshot
                    .tools
                    .extend(requirements(&stored.recipe, platform).map(|(tool, _)| tool));
            }
            Err(StoreError::Bus(err)) => return Err(err),
            // A malformed or newer recipe must not stop probing the other recipes.
            Ok(None) | Err(_) => {}
        }
    }
    Ok(snapshot)
}

/// Confirmed missing `tool:` prerequisites of applicable steps on live builders.
pub fn missing_tools(
    recipe: &Recipe,
    builders: &[BuilderRecord],
    now: i64,
) -> Vec<BuilderMissingTools> {
    builders
        .iter()
        .filter(|builder| live(builder, now))
        .filter_map(|builder| {
            let mut tools: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (tool, step) in requirements(recipe, builder.platform) {
                if builder.missing_toolchains.contains(&tool)
                    && !builder.toolchains.contains_key(&tool)
                {
                    let steps = tools.entry(tool).or_default();
                    if !steps.iter().any(|name| name == step) {
                        steps.push(step.to_string());
                    }
                }
            }
            let missing: Vec<MissingTool> = tools
                .into_iter()
                .map(|(name, steps)| MissingTool {
                    install: install_command(builder.platform, &name),
                    name,
                    steps,
                })
                .collect();
            (!missing.is_empty()).then(|| BuilderMissingTools {
                repo: recipe.repo.clone(),
                builder: builder.label.clone(),
                platform: builder.platform,
                missing,
            })
        })
        .collect()
}

/// One builder-and-recipe gap without repeating the builder's identity.
pub fn detail(gap: &BuilderMissingTools) -> String {
    format!(
        "{}: {}",
        gap.repo,
        gap.missing
            .iter()
            .map(|tool| format!(
                "tool:{} (steps {}; {})",
                tool.name,
                tool.steps.join(", "),
                tool.install
            ))
            .collect::<Vec<_>>()
            .join("; ")
    )
}

/// Human-readable diagnostics, one missing tool per line and builder.
pub fn diagnostics(gaps: &[BuilderMissingTools]) -> String {
    gaps.iter()
        .flat_map(|gap| {
            gap.missing.iter().map(move |tool| {
                format!(
                    "builder {} ({}) recipe {} needs tool:{} for steps {}; install with `{}`",
                    gap.builder,
                    gap.platform,
                    gap.repo,
                    tool.name,
                    tool.steps.join(", "),
                    tool.install
                )
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Compare every active recipe with one live-builder snapshot.
pub async fn active_tool_gaps_for_builders(
    bus: &Bus,
    builders: &[BuilderRecord],
    now: i64,
) -> Result<Vec<BuilderMissingTools>, StoreError> {
    let mut gaps = Vec::new();
    for key in bus.build_keys("recipe.").await? {
        let Some(entry) = bus.build_get(&key).await? else {
            continue;
        };
        let text = String::from_utf8(entry.value)
            .map_err(|_| StoreError::Other(format!("{key} is not UTF-8")))?;
        let recipe = Recipe::parse(&text)
            .map_err(|_| StoreError::Other(format!("{key} is not a valid recipe")))?;
        gaps.extend(missing_tools(&recipe, builders, now));
    }
    Ok(gaps)
}

/// Compare every active recipe with the current live-builder records.
pub async fn active_tool_gaps(bus: &Bus) -> Result<Vec<BuilderMissingTools>, StoreError> {
    let builders = bus.builders().await?;
    active_tool_gaps_for_builders(bus, &builders, chrono::Utc::now().timestamp()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> i64 {
        hgl_ai_proto::parse_stamp("20261208T000000Z")
            .unwrap()
            .timestamp()
    }

    fn builder(label: &str, platform: Platform, tools: &[&str]) -> BuilderRecord {
        serde_json::from_value(serde_json::json!({
            "label": label,
            "inbox": format!("builder-{label}"),
            "platform": platform,
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 1,
            "busy": 0,
            "toolchains": tools.iter().map(|tool| (tool, "fixture version")).collect::<BTreeMap<_, _>>(),
            "updated_at": "20261208T000000Z"
        }))
        .unwrap()
    }

    #[test]
    fn readers_check_wire_fields_before_platform_selection() {
        let mut mac = builder("mac-a", Platform::Macos, &[]);
        let mut other = builder("linux-a", Platform::Linux, &[]);
        other.running_version = "2026.12.10".into();
        let legacy = "repo='demo'\nenv.parallel_safe='false'\n[[step]]\nname='one'\nrun='echo memory_per_job_mib'\n";
        assert!(
            check_readers("demo", legacy, std::slice::from_ref(&mac), now(), false)
                .unwrap()
                .is_empty()
        );
        let text = format!(
            "{legacy}[[step]]\nname='two'\nrun.linux='true'\n'parallel_safe'=false\nmemory_per_job_mib=1\njob_budget_mib=2\n"
        );
        Recipe::parse(&text).unwrap();
        for version in ["", "unknown", "2026.12.8"] {
            mac.running_version = version.into();
            let gaps =
                check_readers("demo", &text, &[mac.clone(), other.clone()], now(), true).unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!(gaps[0].builder, "mac-a");
            assert_eq!(
                gaps[0].fields,
                [
                    "step.job_budget_mib",
                    "step.memory_per_job_mib",
                    "step.parallel_safe"
                ]
            );
        }
        mac.running_version = "2026.12.9".into();
        assert!(
            check_readers("demo", &text, &[mac, other], now(), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reported_schema_distinguishes_builds_with_the_same_package_version() {
        let mut reader = builder("new", Platform::Linux, &[]);
        reader.running_version = "2026.12.8".into();
        let old = reader.clone();
        reader.recipe_schema = Some(RECIPE_SCHEMA);
        let text = "repo='demo'\n[[step]]\nname='one'\nrun.linux='true'\nparallel_safe=false\nenv.free='yes'\npatterns.error=[]\n";
        Recipe::parse(text).unwrap();
        let gaps = check_readers("demo", text, &[old, reader.clone()], now(), true).unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].fields, ["step.parallel_safe"]);
        let mut unreported = reader.clone();
        unreported.running_version.clear();
        assert!(check_readers("demo", text, &[unreported], now(), false).is_err());
        // Model a writer adding keys to strict tables before recording their reader.
        let future = format!("{text}patterns.future=[]\n[[git]]\nfuture=true\n");
        let gaps = check_readers("demo", &future, &[reader], now(), true).unwrap();
        assert_eq!(gaps[0].fields, ["git.future", "step.patterns.future"]);
    }

    #[test]
    fn compiler_cache_requires_an_explicit_capable_reader() {
        let text = include_str!("../../build/tests/fixtures/ccache.toml");
        let recipe = Recipe::parse(text).unwrap();
        let mut reader = builder("current", Platform::Macos, &[]);
        reader.running_version = "2026.12.9".into();
        for schema in [None, Some(5)] {
            reader.recipe_schema = schema;
            let gaps = check_readers(
                &recipe.repo,
                text,
                std::slice::from_ref(&reader),
                now(),
                true,
            )
            .unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!(
                gaps[0].fields,
                [
                    "step.cxx_cache",
                    "step.cxx_cache.direct",
                    "step.cxx_cache.mode",
                    "step.cxx_cache.source",
                ]
            );
        }
        reader.recipe_schema = Some(RECIPE_SCHEMA);
        assert!(check_readers(&recipe.repo, text, &[reader], now(), false).is_ok());
    }

    /// hgl-ai#2441: a recipe with `[release]` is activated only where every live builder
    /// reads it; a builder of the older schema, reported or not, is a gap.
    #[test]
    fn a_release_declaration_needs_a_reader_of_its_schema() {
        let text = "repo='demo'\n[release]\npaths=['docs']\nsteps=['full']\n[[step]]\nname='full'\non=['nightly']\nrun='true'\n";
        Recipe::parse(text).unwrap();
        let mut reader = builder("old", Platform::Linux, &[]);
        reader.running_version = env!("CARGO_PKG_VERSION").into();
        for schema in [None, Some(6)] {
            reader.recipe_schema = schema;
            let gaps =
                check_readers("demo", text, std::slice::from_ref(&reader), now(), true).unwrap();
            assert_eq!(gaps.len(), 1, "{schema:?}");
            assert_eq!(
                gaps[0].fields,
                ["release", "release.paths", "release.steps"]
            );
            assert!(
                check_readers("demo", text, std::slice::from_ref(&reader), now(), false).is_err()
            );
        }
        reader.recipe_schema = Some(RECIPE_SCHEMA);
        assert!(
            check_readers("demo", text, &[reader], now(), false)
                .unwrap()
                .is_empty()
        );
        // A recipe without the declaration still activates under the older schema.
        let plain = "repo='demo'\n[[step]]\nname='full'\nrun='true'\n";
        let mut older = builder("older", Platform::Linux, &[]);
        older.running_version = env!("CARGO_PKG_VERSION").into();
        older.recipe_schema = Some(6);
        assert!(
            check_readers("demo", plain, &[older], now(), false)
                .unwrap()
                .is_empty()
        );
    }

    /// hgl-ai#3076: every live builder must know `min_jobs` before a recipe uses it.
    #[test]
    fn min_jobs_needs_a_reader_of_its_schema() {
        let text =
            "repo='demo'\n[[step]]\nname='test'\nrun='true'\nmemory_per_job_mib=512\nmin_jobs=8\n";
        Recipe::parse(text).unwrap();
        let mut reader = builder("old", Platform::Linux, &[]);
        reader.running_version = env!("CARGO_PKG_VERSION").into();
        for schema in [None, Some(7), Some(8)] {
            reader.recipe_schema = schema;
            let gaps =
                check_readers("demo", text, std::slice::from_ref(&reader), now(), true).unwrap();
            assert_eq!(gaps[0].fields, ["step.min_jobs"], "{schema:?}");
        }
        reader.recipe_schema = Some(RECIPE_SCHEMA);
        assert!(check_readers("demo", text, &[reader], now(), false).is_ok());
    }

    #[test]
    fn readers_check_top_level_fields_by_release() {
        let mut reader = builder("old", Platform::Linux, &[]);
        reader.running_version = "2026.12.6".into();
        let text = "repo='demo'\ninert=[]\nflakes={percent=5,min_runs=20}\n[[step]]\nname='one'\nrun='true'\n";
        let gaps = check_readers("demo", text, std::slice::from_ref(&reader), now(), true).unwrap();
        assert_eq!(
            gaps[0].fields,
            ["flakes", "flakes.min_runs", "flakes.percent", "inert"]
        );
        reader.running_version = "2026.12.8".into();
        let gaps = check_readers("demo", text, std::slice::from_ref(&reader), now(), true).unwrap();
        assert_eq!(
            gaps[0].fields,
            ["flakes", "flakes.min_runs", "flakes.percent"]
        );
        Recipe::parse(text).unwrap();
        reader.running_version = env!("CARGO_PKG_VERSION").into();
        reader.recipe_schema = Some(RECIPE_SCHEMA);
        assert!(
            check_readers("demo", text, &[reader], now(), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn every_applicable_step_is_checked_per_builder_with_platform_hints() {
        let recipe = Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "linux-test"
run = "true"
platforms = ["linux"]
needs = ["tool:nats-server", "tool:git", "sdk:runtime"]
[[step]]
name = "linux-package"
run = "true"
platforms = ["linux"]
needs = ["tool:nats-server"]
[[step]]
name = "mac-test"
run = "true"
platforms = ["macos"]
needs = ["tool:node"]
[[step]]
name = "windows-test"
run = "echo ok"
platforms = ["windows"]
needs = ["tool:node"]
"#,
        )
        .unwrap();
        let mut builders = vec![
            builder("linux-a", Platform::Linux, &["git"]),
            builder("linux-b", Platform::Linux, &["git", "nats-server"]),
            builder("mac-a", Platform::Macos, &[]),
            builder("win-a", Platform::Windows, &[]),
            builder("legacy", Platform::Linux, &["git"]),
        ];
        builders[0].missing_toolchains.insert("nats-server".into());
        // A presence report wins even if an inconsistent record also marks it missing.
        builders[1].missing_toolchains.insert("nats-server".into());
        builders[2].missing_toolchains.insert("node".into());
        builders[3].missing_toolchains.insert("node".into());

        let gaps = missing_tools(&recipe, &builders, now());
        assert_eq!(gaps.len(), 3);
        assert_eq!(gaps[0].builder, "linux-a");
        assert_eq!(gaps[0].missing[0].name, "nats-server");
        assert_eq!(gaps[0].missing[0].steps, ["linux-test", "linux-package"]);
        assert_eq!(gaps[0].missing[0].install, "sudo apt install nats-server");
        assert_eq!(gaps[1].builder, "mac-a");
        assert_eq!(gaps[1].missing[0].install, "brew install node");
        assert_eq!(gaps[2].builder, "win-a");
        assert_eq!(gaps[2].missing[0].install, "choco install node");
        assert!(!gaps.iter().any(|gap| gap.builder == "linux-b"));
        assert!(diagnostics(&gaps).contains(
            "builder linux-a (linux) recipe demo needs tool:nats-server for steps linux-test, linux-package; install with `sudo apt install nats-server`"
        ));
    }

    #[test]
    fn a_step_without_a_command_for_the_platform_is_not_a_requirement() {
        let recipe = Recipe::parse(
            "repo = 'demo'\n[[step]]\nname = 'linux-only'\nrun.linux = 'true'\nneeds = ['tool:linux-tool']\n",
        )
        .unwrap();
        let mut mac = builder("mac-a", Platform::Macos, &[]);
        mac.missing_toolchains.insert("linux-tool".into());
        let builders = vec![mac];
        assert!(missing_tools(&recipe, &builders, now()).is_empty());
    }

    #[test]
    fn stale_expired_and_retired_records_are_excluded_but_sleeping_lanes_count() {
        let recipe = Recipe::parse(
            "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\nplatforms = ['linux']\nneeds = ['tool:nats-server']\n",
        )
        .unwrap();
        let missing = |label| {
            let mut record = builder(label, Platform::Linux, &[]);
            record.missing_toolchains.insert("nats-server".into());
            record
        };
        let fresh = missing("linux-fresh");
        let mut stale = missing("linux-stale");
        stale.updated_at = "20261207T235700Z".into();
        let mut retired = missing("linux-retired");
        retired.state = "retired".into();
        let mut expired = missing("linux-expired");
        expired.power = hgl_ai_proto::Power::PresumedAsleep {
            since: now() - 1000,
            grace_until: now() - 1,
        };
        let mut sleeping = missing("linux-sleeping");
        sleeping.power = hgl_ai_proto::Power::Sleeping {
            since: now() - 1000,
            grace_until: now() + 60,
        };

        let builders = [fresh, stale, retired, expired, sleeping];
        let gaps = missing_tools(&recipe, &builders, now());
        assert_eq!(
            gaps.iter()
                .map(|gap| gap.builder.as_str())
                .collect::<Vec<_>>(),
            ["linux-fresh", "linux-sleeping"]
        );
        let text = "repo='demo'\n[[step]]\nname='test'\nrun='true'\nparallel_safe=true\n";
        let gaps = check_readers("demo", text, &builders, now(), true).unwrap();
        assert_eq!(
            gaps.iter()
                .map(|gap| gap.builder.as_str())
                .collect::<Vec<_>>(),
            ["linux-fresh", "linux-sleeping"]
        );
    }
}
