//! Recipe tool prerequisites checked against builders' reported capabilities.

use std::collections::BTreeMap;

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuilderRecord, Platform};
use serde::Serialize;

use crate::recipe::{Need, Recipe};
use crate::store::StoreError;

/// One tool a builder does not report, with the steps that need it.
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

/// Every `tool:` prerequisite of every applicable step, checked against every live builder.
/// SDKs and placement are deliberately not part of this check.
pub fn missing_tools(recipe: &Recipe, builders: &[BuilderRecord]) -> Vec<BuilderMissingTools> {
    builders
        .iter()
        .filter_map(|builder| {
            let mut tools: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for step in recipe
                .steps
                .iter()
                .filter(|step| step.applies(builder.platform))
            {
                for need in step.needs() {
                    let Need::Tool(tool) = need else { continue };
                    if !builder.toolchains.contains_key(&tool) {
                        let steps = tools.entry(tool).or_default();
                        if !steps.contains(&step.name) {
                            steps.push(step.name.clone());
                        }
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
        gaps.extend(missing_tools(&recipe, builders));
    }
    Ok(gaps)
}

/// Compare every active recipe with the current live-builder records.
pub async fn active_tool_gaps(bus: &Bus) -> Result<Vec<BuilderMissingTools>, StoreError> {
    let builders = bus.builders().await?;
    active_tool_gaps_for_builders(bus, &builders).await
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let builders = vec![
            builder("linux-a", Platform::Linux, &["git"]),
            builder("linux-b", Platform::Linux, &["git", "nats-server"]),
            builder("mac-a", Platform::Macos, &[]),
            builder("win-a", Platform::Windows, &[]),
        ];

        let gaps = missing_tools(&recipe, &builders);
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
        let builders = vec![builder("mac-a", Platform::Macos, &[])];
        assert!(missing_tools(&recipe, &builders).is_empty());
    }
}
