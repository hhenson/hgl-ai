//! Release preflight (hgl-ai#1198): every repository variable and secret the tag
//! workflows read must exist before a tag is pushed. `gh bump` refuses at the
//! release commit; doctor checks at main on the release host. Each missing name
//! is reported with the owner step that provides it, kept in one checklist
//! (docs/install.md#tap-app-checklist).

use std::collections::BTreeSet;

use regex::Regex;
use serde::Deserialize;

use super::{BumpRepo, Release, file_contents};
use crate::{Result, Settings, exec::Gh, invalid, redacted_gh_error};

/// A repository variable or secret a tag workflow reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Requirement {
    pub(crate) kind: &'static str,
    pub(crate) name: String,
}

/// The `${{ vars.NAME }}` and `${{ secrets.NAME }}` references in a workflow file,
/// deduplicated. `secrets.GITHUB_TOKEN` is provided by GitHub itself, never by an
/// owner step, and is left out. `github.*` contexts and step outputs are not
/// repository variables or secrets either.
pub(crate) fn requirements(workflow: &str) -> Vec<Requirement> {
    let expression = Regex::new(r#"\$\{\{\s*(vars|secrets)\s*\.\s*([A-Za-z0-9_]+)"#)
        .expect("static workflow expression pattern");
    let mut found = Vec::new();
    for capture in expression.captures_iter(workflow) {
        let kind = if &capture[1] == "vars" {
            "variable"
        } else {
            "secret"
        };
        if kind == "secret" && &capture[2] == "GITHUB_TOKEN" {
            continue;
        }
        let requirement = Requirement {
            kind,
            name: capture[2].to_owned(),
        };
        if !found.contains(&requirement) {
            found.push(requirement);
        }
    }
    found
}

/// The owner steps for the tag workflows' variables and secrets (docs/install.md#tap-app-checklist).
const OWNER_STEPS: &[(&str, &str, &str)] = &[
    (
        "variable",
        "TAP_APP_ID",
        "create and install the tap App, then set the TAP_APP_ID repository variable to its App id",
    ),
    (
        "secret",
        "TAP_APP_PRIVATE_KEY",
        "create and install the tap App, then set the TAP_APP_PRIVATE_KEY repository secret to its private key",
    ),
];

fn owner_step(kind: &str, name: &str) -> String {
    OWNER_STEPS
        .iter()
        .find(|(k, n, _)| *k == kind && *n == name)
        .map(|(_, _, step)| *step)
        .unwrap_or("set the repository variable or secret")
        .to_owned()
}

/// One configured tag workflow: its Actions ID and file path.
pub(super) struct Workflow {
    pub(super) id: u64,
    pub(super) path: String,
}

/// The tag workflows by configured name, in configuration order. A missing or
/// disabled workflow, or an ambiguous name, refuses.
pub(super) async fn workflows<G: Gh>(
    gh: &G,
    api: &str,
    release: &Release,
) -> Result<Vec<Workflow>> {
    #[derive(Deserialize)]
    struct Page {
        workflows: Vec<Row>,
    }
    #[derive(Deserialize)]
    struct Row {
        id: u64,
        name: String,
        state: String,
        path: String,
    }
    let data = gh
        .read_bounded(
            &format!("{api}/actions/workflows?per_page=100"),
            true,
            2 << 20,
        )
        .await
        .map_err(redacted_gh_error("could not read release workflows"))?;
    let mut rows = Vec::new();
    for page in serde_json::Deserializer::from_str(&data).into_iter::<Page>() {
        rows.extend(
            page.map_err(|_| invalid("invalid GitHub workflows page"))?
                .workflows,
        );
    }
    let mut found = Vec::new();
    for name in &release.trigger.workflows {
        let mut matches = rows
            .iter()
            .filter(|w| w.name == *name && w.state == "active");
        let workflow = matches
            .next()
            .filter(|w| w.id > 0 && !w.path.is_empty())
            .ok_or_else(|| invalid("configured release workflow is missing or disabled"))?;
        if matches.next().is_some() {
            return Err(invalid("ambiguous release workflow name"));
        }
        found.push(Workflow {
            id: workflow.id,
            path: workflow.path.clone(),
        });
    }
    Ok(found)
}

/// The repository variable or secret names. Only names: values must never leave
/// GitHub (a variable list returns them).
async fn names<G: Gh>(gh: &G, path: &str, field: &str) -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        variables: Vec<Named>,
        #[serde(default)]
        secrets: Vec<Named>,
    }
    #[derive(Deserialize)]
    struct Named {
        name: String,
    }
    let data = gh
        .read_bounded(&format!("{path}?per_page=100"), true, 1 << 20)
        .await
        .map_err(redacted_gh_error(
            "could not read release workflow variables and secrets",
        ))?;
    let mut names = BTreeSet::new();
    for page in serde_json::Deserializer::from_str(&data).into_iter::<Page>() {
        let page = page.map_err(|_| invalid("invalid GitHub variables or secrets response"))?;
        let list = if field == "variables" {
            &page.variables
        } else {
            &page.secrets
        };
        for named in list {
            names.insert(named.name.clone());
        }
    }
    Ok(names)
}

/// Refuse while any variable or secret the tag workflows read at `ref_sha` is
/// missing, naming each missing one and the owner step that provides it.
pub(super) async fn check_workflow_variables<G: Gh>(
    gh: &G,
    api: &str,
    release: &Release,
    ref_sha: &str,
) -> Result<()> {
    let mut required = Vec::new();
    for workflow in workflows(gh, api, release).await? {
        let text = file_contents(gh, api, ref_sha, &workflow.path).await?;
        for requirement in requirements(&text) {
            if !required.contains(&requirement) {
                required.push(requirement);
            }
        }
    }
    if required.is_empty() {
        return Ok(());
    }
    let variables = names(gh, &format!("{api}/actions/variables"), "variables").await?;
    let secrets = names(gh, &format!("{api}/actions/secrets"), "secrets").await?;
    let missing: Vec<&Requirement> = required
        .iter()
        .filter(|requirement| match requirement.kind {
            "variable" => !variables.contains(&requirement.name),
            _ => !secrets.contains(&requirement.name),
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let listed = missing
        .iter()
        .map(|requirement| {
            format!(
                "{} {}: {}",
                requirement.kind,
                requirement.name,
                owner_step(requirement.kind, &requirement.name)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(invalid(format!(
        "release workflow variables and secrets are missing; set them before tagging \
         (docs/install.md#tap-app-checklist): {listed}"
    )))
}

/// Doctor on the release host (hgl-ai#1198): the tag workflows' variables and
/// secrets at current main of a configured GitHub repository.
pub async fn release_variables_at_main<G: Gh>(
    gh: &G,
    settings: &Settings,
    repo: &str,
    release: &Release,
) -> Result<()> {
    let target = BumpRepo::resolve(settings, repo)?;
    let api = target.api();
    let main = target
        .main_head(gh)
        .await
        .map_err(redacted_gh_error("could not read current main commit"))?;
    check_workflow_variables(gh, &api, release, &main).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::release::{Config, Entry};
    use crate::testutil::settings;
    use serde_json::json;

    const CONFIG: &str = include_str!("../../../../release.toml");
    const WORKFLOW: &str = include_str!("../../../../.github/workflows/release.yml");
    const MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn release(config: &Config) -> &Release {
        let Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        release
    }

    fn file(body: &str) -> String {
        json!({
            "type": "file",
            "encoding": "base64",
            "content": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, body),
        })
        .to_string()
    }

    fn workflows_route() -> (&'static str, String) {
        (
            "actions/workflows?",
            json!({"workflows":[{"id":4,"name":"Release","state":"active","path":".github/workflows/release.yml"}]})
                .to_string(),
        )
    }

    #[test]
    fn requirements_scans_only_vars_and_secrets_references() {
        let text = "name: Ship\non: push\njobs:\n  ship:\n    env:\n      A: ${{ vars.APP_ID }}\n      B: ${{ vars. APP_ID }}\n      C: ${{ secrets.PRIVATE_KEY }}\n      D: ${{ secrets.GITHUB_TOKEN }}\n      E: ${{ github.token }}\n      F: ${{ steps.mint.outputs.token }}\n";
        assert_eq!(
            requirements(text),
            [
                Requirement {
                    kind: "variable",
                    name: "APP_ID".into(),
                },
                Requirement {
                    kind: "secret",
                    name: "PRIVATE_KEY".into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn missing_variables_and_secrets_refuse_naming_each_and_its_owner_step() {
        let config = Config::parse("hgl-ai", CONFIG).unwrap();
        let (workflows, workflows_body) = workflows_route();
        // TAP_TOKEN alone is what #1198 found on the repository: both are refused.
        let gh = FakeGh::default()
            .on(workflows, &workflows_body)
            .on("contents/.github/workflows/release.yml", &file(WORKFLOW))
            .on(
                "actions/variables?",
                &json!({"total_count":0,"variables":[]}).to_string(),
            )
            .on(
                "actions/secrets?",
                &json!({"total_count":1,"secrets":[{"name":"TAP_TOKEN"}]}).to_string(),
            );
        let error = check_workflow_variables(&gh, "repos/hhenson/hgl-ai", release(&config), MAIN)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("variable TAP_APP_ID"), "{error}");
        assert!(error.contains("secret TAP_APP_PRIVATE_KEY"), "{error}");
        assert!(error.contains("tap App"), "{error}");
        assert!(error.contains("tap-app-checklist"), "{error}");
        assert!(
            gh.calls()
                .iter()
                .all(|call| call.starts_with("api --method GET")),
            "the preflight only reads"
        );
    }

    #[tokio::test]
    async fn present_variables_and_secrets_pass_the_preflight() {
        let config = Config::parse("hgl-ai", CONFIG).unwrap();
        let (workflows, workflows_body) = workflows_route();
        let gh = FakeGh::default()
            .on(workflows, &workflows_body)
            .on("contents/.github/workflows/release.yml", &file(WORKFLOW))
            .on(
                "actions/variables?",
                &json!({"total_count":1,"variables":[{"name":"TAP_APP_ID"}]}).to_string(),
            )
            .on(
                "actions/secrets?",
                &json!({"total_count":1,"secrets":[{"name":"TAP_APP_PRIVATE_KEY"}]}).to_string(),
            );
        check_workflow_variables(&gh, "repos/hhenson/hgl-ai", release(&config), MAIN)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_variable_or_secret_list_refuses() {
        let config = Config::parse("hgl-ai", CONFIG).unwrap();
        let (workflows, workflows_body) = workflows_route();
        let gh = FakeGh::default()
            .on(workflows, &workflows_body)
            .on("contents/.github/workflows/release.yml", &file(WORKFLOW))
            .fail("actions/variables?", "gh: Not Found (HTTP 404)");
        let error = check_workflow_variables(&gh, "repos/hhenson/hgl-ai", release(&config), MAIN)
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("HTTP 404"), "{error}");
    }

    #[tokio::test]
    async fn the_release_host_check_reads_the_workflows_at_main() {
        let config = Config::parse("hgl-ai", CONFIG).unwrap();
        let mut s = settings();
        s.repos.push("hgl-ai".into());
        let (workflows, workflows_body) = workflows_route();
        let gh = FakeGh::default()
            .on(
                "git/ref/heads/main",
                &json!({"object":{"sha":MAIN}}).to_string(),
            )
            .on(workflows, &workflows_body)
            .on(
                &format!("contents/.github/workflows/release.yml?ref={MAIN}"),
                &file(WORKFLOW),
            )
            .on(
                "actions/variables?",
                &json!({"total_count":1,"variables":[{"name":"TAP_APP_ID"}]}).to_string(),
            )
            .on(
                "actions/secrets?",
                &json!({"total_count":1,"secrets":[{"name":"TAP_APP_PRIVATE_KEY"}]}).to_string(),
            );
        release_variables_at_main(&gh, &s, "hgl-ai", release(&config))
            .await
            .unwrap();
        let calls = gh.calls();
        assert!(
            calls.iter().any(|call| call.contains(&format!(
                "contents/.github/workflows/release.yml?ref={MAIN}"
            ))),
            "the workflow is read at main: {calls:?}"
        );
    }
}
