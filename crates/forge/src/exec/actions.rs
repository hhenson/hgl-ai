//! GitHub Actions reads behind the release preflight (hgl-ai#1198): the tag
//! workflows' file paths and the repository's variable and secret names. The
//! runner's group owns these reads; the release group formats the refusal.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::{Result, invalid, redacted_gh_error};

use super::Gh;

/// The pager checks the API base. A continuation must also preserve the
/// endpoint and every filter. GitHub can replace /repos/OWNER/REPO with
/// /repositories/ID, bound here to the first run's repository (not its fork).
fn check_run_page(first: &Url, next: &str, number: usize, initial: Option<&Value>) -> Result<()> {
    let changed = || invalid("release workflow pagination changed the query");
    let next = Url::parse(next).map_err(|_| changed())?;
    if !next.path().eq_ignore_ascii_case(first.path()) {
        let (repository, suffix) = first.path().rsplit_once("/actions/").ok_or_else(changed)?;
        let (prefix, full) = repository.split_once("/repos/").ok_or_else(changed)?;
        let repo = &initial.ok_or_else(changed)?["repository"];
        let id = repo["id"]
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or_else(changed)?;
        if !repo["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(full))
            || next.path() != format!("{prefix}/repositories/{id}/actions/{suffix}")
        {
            return Err(changed());
        }
    }
    let mut expected = first.query_pairs().into_owned().collect::<Vec<_>>();
    expected.push(("page".into(), number.to_string()));
    let mut actual = next.query_pairs().into_owned().collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    if actual != expected || next.fragment().is_some() {
        return Err(changed());
    }
    Ok(())
}

/// Read the complete run list before callers filter by tag or event. A limited
/// search result or a run repeated across pages cannot prove a green release.
pub async fn workflow_runs<G: Gh>(gh: &G, path: &str) -> Result<Vec<Value>> {
    use crate::forge::http::{Flow, Links, Pages, Paging, Reply};
    #[derive(Deserialize)]
    struct Page {
        total_count: usize,
        workflow_runs: Vec<Value>,
    }

    let first = Url::parse(super::API_ORIGIN)
        .and_then(|api| api.join(path))
        .map_err(|_| invalid("invalid release workflow query"))?;
    let base = if path.starts_with("repos/") {
        super::API_ORIGIN
    } else {
        path.split_once("/repos/")
            .ok_or_else(|| invalid("invalid release workflow endpoint"))?
            .0
    };
    let mut pages = Pages::new(
        path.to_owned(),
        Paging {
            what: "release workflow runs",
            links: Links::Checked(base),
            max_pages: super::MAX_PAGES,
            max_total: 32 << 20,
            over_cap: None,
        },
    );
    let mut runs = Vec::new();
    let mut ids = BTreeSet::new();
    let mut total = None;
    while let Some(url) = pages.next_url()? {
        if pages.number() > 1 {
            check_run_page(&first, &url, pages.number(), runs.first())?;
        }
        let raw = gh
            .read_bounded_page(&url, true, 4 << 20)
            .await
            .map_err(redacted_gh_error(
                "could not read all release workflow runs",
            ))?;
        let reply = Reply::from_included(&raw);
        if reply.status != 200 {
            return Err(invalid("could not read all release workflow runs"));
        }
        pages.receive(&reply)?;
        let page: Page = serde_json::from_str(&reply.body)
            .map_err(|_| invalid("invalid release workflow runs response"))?;
        if *total.get_or_insert(page.total_count) != page.total_count {
            return Err(invalid(
                "release workflow run count changed during pagination",
            ));
        }
        for run in page.workflow_runs {
            if !run["head_sha"].is_string() || !run["event"].is_string() {
                return Err(invalid("missing release workflow run identity"));
            }
            let id = run["id"]
                .as_u64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("invalid release workflow run ID"))?;
            if !ids.insert(id) {
                return Err(invalid("duplicate release workflow run ID"));
            }
            runs.push(run);
        }
        pages.advance(&reply, Flow::Follow)?;
    }
    if total != Some(runs.len()) {
        return Err(invalid("incomplete release workflow runs"));
    }
    Ok(runs)
}

/// One configured tag workflow: its Actions ID and file path.
#[derive(Debug, Clone)]
pub struct WorkflowPath {
    pub id: u64,
    pub path: String,
}

/// The tag workflows by configured name, in configuration order. A missing or
/// disabled workflow, or an ambiguous name, refuses.
pub async fn workflows<G: Gh>(gh: &G, api: &str, names: &[String]) -> Result<Vec<WorkflowPath>> {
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
    for name in names {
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
        found.push(WorkflowPath {
            id: workflow.id,
            path: workflow.path.clone(),
        });
    }
    Ok(found)
}

/// The repository variable or secret names, `kind` being `variables` or
/// `secrets`. Only names: values must never leave GitHub (a variable list
/// returns them).
pub async fn names<G: Gh>(gh: &G, api: &str, kind: &str) -> Result<BTreeSet<String>> {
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
        .read_bounded(&format!("{api}/actions/{kind}?per_page=100"), true, 1 << 20)
        .await
        .map_err(redacted_gh_error(
            "could not read release workflow variables and secrets",
        ))?;
    let mut names = BTreeSet::new();
    for page in serde_json::Deserializer::from_str(&data).into_iter::<Page>() {
        let page = page.map_err(|_| invalid("invalid GitHub variables or secrets response"))?;
        let list = if kind == "variables" {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use serde_json::json;

    const NAMES: &[&str] = &["Release"];

    #[tokio::test]
    async fn continuation_must_preserve_repository_workflow_and_filters() {
        let path = "repos/o/r/actions/workflows/7/runs?head_sha=abc&event=push&per_page=100";
        let canonical = format!(
            "{}/repositories/42/actions/workflows/7/runs?event=push&page=2&per_page=100&head_sha=abc",
            crate::exec::GITHUB_API_BASE
        );
        let page = |id| {
            json!({"total_count":2,"workflow_runs":[{
                "id":id, "head_sha":"abc", "event":"push",
                "repository":{"id":42,"full_name":"o/r"}
            }]})
        };
        let reader = |link: &str| {
            FakeGh::default()
                .once(
                    path,
                    &format!(
                        "HTTP/2 200 OK\r\nLink: <{link}>; rel=next\r\n\r\n{}",
                        page(1)
                    ),
                )
                .on(link, &page(2).to_string())
        };
        assert_eq!(
            workflow_runs(&reader(&canonical), path)
                .await
                .unwrap()
                .len(),
            2
        );
        for other in [
            canonical.replace("/42/", "/43/"),
            canonical.replace("repositories/42", "repos/o/other"),
            canonical.replace("/7/", "/8/"),
            canonical.replace("event=push&", ""),
            canonical.replace("head_sha=abc", "head_sha=def"),
            canonical.replace("page=2", "page=3"),
            format!("{canonical}&event=push"),
        ] {
            let gh = reader(&other);
            let error = workflow_runs(&gh, path).await.unwrap_err();
            assert!(error.to_string().contains("changed the query"), "{error}");
            assert_eq!(gh.calls().len(), 1);
        }
    }

    #[tokio::test]
    async fn workflows_returns_ids_and_paths_in_configuration_order() {
        let names: Vec<String> = NAMES.iter().map(|s| s.to_string()).collect();
        let gh = FakeGh::default().on(
            "actions/workflows?",
            &json!({"workflows":[
                {"id":4,"name":"Release","state":"active","path":".github/workflows/release.yml"},
                {"id":5,"name":"Release","state":"disabled","path":".github/workflows/old.yml"}
            ]})
            .to_string(),
        );
        let found = workflows(&gh, "repos/hhenson/hgl-ai", &names)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 4);
        assert_eq!(found[0].path, ".github/workflows/release.yml");
    }

    #[tokio::test]
    async fn names_returns_only_names_never_values() {
        let gh = FakeGh::default().on(
            "actions/variables?",
            &json!({"total_count":2,"variables":[
                {"name":"TAP_APP_ID","value":"123456"},
                {"name":"OTHER","value":"secret-value"}
            ]})
            .to_string(),
        );
        let found = names(&gh, "repos/hhenson/hgl-ai", "variables")
            .await
            .unwrap();
        assert_eq!(
            found,
            BTreeSet::from(["TAP_APP_ID".to_owned(), "OTHER".to_owned()])
        );
        assert!(
            !gh.calls()
                .iter()
                .any(|call| call.contains("123456") || call.contains("secret-value"))
        );
    }

    #[tokio::test]
    async fn an_unreadable_list_refuses_without_diagnostics() {
        let gh = FakeGh::default().fail("actions/variables?", "gh: Not Found (HTTP 404)");
        let error = names(&gh, "repos/hhenson/hgl-ai", "variables")
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("HTTP 404"), "{error}");
    }
}
