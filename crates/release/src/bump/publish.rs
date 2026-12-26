//! Checks on the tagged commit and the exact tap PR head. Assets are identified
//! by GitHub's digest of their uploaded bytes, including the checksum sidecars.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use sha2::{Digest, Sha256};

use super::{
    BumpRepo, Release,
    config::{Target, component},
    execute::{Record, wait},
    file_contents, get,
};
use crate::{
    Result, Settings, exec,
    exec::{Gh, GhCli},
    guard::Guard,
    invalid, redacted_gh_error,
};

mod tap;

// Every tap template consumes the complete set of GitHub release assets.
fn assets_first(targets: &[Target]) -> impl Iterator<Item = &Target> {
    let (assets, taps): (Vec<_>, Vec<_>) = targets
        .iter()
        .partition(|target| matches!(target, Target::GithubRelease { .. }));
    assets.into_iter().chain(taps)
}

fn archives(target: &Target, version: &str) -> Vec<(String, String)> {
    let Target::GithubRelease {
        assets, targets, ..
    } = target
    else {
        return vec![];
    };
    let mut result = Vec::new();
    for asset in assets {
        let name = asset.replace("{version}", version);
        if asset.contains("{target}") {
            result.extend(
                targets
                    .iter()
                    .map(|t| (t.clone(), name.replace("{target}", t))),
            );
        } else {
            result.push((name.clone(), name));
        }
    }
    result
}

/// The tap is a sibling of the resolved public source, including for a direct bump.
pub(super) fn resolve_authorized_tap<G: Gh>(
    gh: &G,
    repo_target: &BumpRepo,
    s: &Settings,
    tap_repo: &str,
) -> Result<BumpRepo> {
    let mut resolved = repo_target.resolved.clone();
    resolved.repo = hgl_ai_proto::repo_key(tap_repo);
    // Derive a sibling URL from the same HTTPS origin, never the source's clone URL.
    resolved.clone_url.clear();
    let tap_target = BumpRepo::from_resolved(resolved)?;
    if !tap_repo.eq_ignore_ascii_case(&s.tap.repo) {
        return Err(invalid("homebrew tap target differs from github.tap.repo"));
    }
    if gh.git_read_token().is_some()
        && !gh
            .token_host()
            .is_some_and(|bound| bound.eq_ignore_ascii_case(tap_target.host()))
    {
        return Err(crate::Error::Auth(format!(
            "release owner credential is not bound to tap host {}",
            tap_target.host()
        )));
    }
    if repo_target.web_base().is_empty() {
        return Err(invalid(format!(
            "homebrew tap publication requires web_base on source profile {:?}",
            repo_target.resolved.profile_id
        )));
    }
    Ok(tap_target)
}

/// Render a tap branch name and reject components forbidden in Git refs (including any
/// slash-separated component ending in `.lock`).
fn render_tap_branch(
    branch: Option<&str>,
    branch_prefix: &str,
    formula_name: &str,
    version: &str,
) -> Result<String> {
    let branch = branch
        .map(|b| b.replace("{version}", version))
        .unwrap_or_else(|| format!("{branch_prefix}{formula_name}-{version}"));
    if !branch
        .split('/')
        .all(|part| component(part) && !part.ends_with(".lock"))
    {
        return Err(invalid("invalid tap branch"));
    }
    Ok(branch)
}

/// Check the full set of names, authorize every tap destination, and render the tagged template
/// before creating a bump PR, landing a resumed release, or pushing a tag. A configuration or
/// profile error can then be fixed without publishing a tag.
pub(super) async fn validate_targets<G: Gh>(
    gh: &G,
    repo_target: &BumpRepo,
    s: &Settings,
    release: &Release,
    r: &Record,
    ref_sha: &str,
    working: Option<&crate::forge::Adapter<'_, G>>,
) -> Result<()> {
    let api = repo_target.api();
    let mut names = BTreeSet::new();
    let mut outputs = Outputs::new();
    let has_tap = release
        .targets
        .iter()
        .any(|t| matches!(t, Target::HomebrewTap { .. }));
    let mut report_size = 0;
    for target in assets_first(&release.targets) {
        match target {
            Target::GithubRelease { companions, .. } => {
                for (key, name) in archives(target, &r.next) {
                    if !component(&name)
                        || !names.insert(name.clone())
                        || !names.insert(format!("{name}.sha256"))
                    {
                        return Err(invalid("invalid or duplicate expanded release asset name"));
                    }
                    for extension in companions {
                        let companion = format!("{name}.{extension}");
                        if !component(&companion) || !names.insert(companion) {
                            return Err(invalid("invalid or duplicate release companion name"));
                        }
                    }
                    report_size += name.len() + 80;
                    if report_size > hgl_ai_bus::MAX_NOTE_BYTES / 2 {
                        return Err(invalid("asset report exceeds hub publication limit"));
                    }
                    if has_tap && outputs.insert(key, (name, "0".repeat(64))).is_some() {
                        return Err(invalid("tap template has ambiguous asset targets"));
                    }
                }
            }
            Target::HomebrewTap {
                name,
                repo,
                template,
                formula: formula_name,
                branch,
                ..
            } => {
                let target = resolve_authorized_tap(gh, repo_target, s, repo)?;
                crate::forge::github::app::TapAccess::preflight(
                    gh,
                    s,
                    &target.resolved,
                    r.merge_targets.contains(name),
                )
                .await?;
                let _ =
                    render_tap_branch(branch.as_deref(), &s.branch_prefix, formula_name, &r.next)?;
                let path = template
                    .clone()
                    .unwrap_or_else(|| format!("packaging/{formula_name}.rb.tmpl"));
                let text = match working {
                    Some(forge) => {
                        forge
                            .version_file(&repo_target.resolved.repo, ref_sha, &path)
                            .await?
                    }
                    None => file_contents(gh, &api, ref_sha, &path).await?,
                };
                formula(&text, repo_target, r, &outputs)?;
            }
        }
    }
    Ok(())
}

pub(super) async fn workflow_ids<G: Gh>(gh: &G, api: &str, r: &Release) -> Result<Vec<u64>> {
    Ok(exec::actions::workflows(gh, api, &r.trigger.workflows)
        .await?
        .into_iter()
        .map(|workflow| workflow.id)
        .collect())
}

pub(super) async fn preflight<G: Gh>(gh: &G, api: &str, r: &Release, ref_sha: &str) -> Result<()> {
    let blockers: Vec<Value> = get(
        gh,
        &format!("{api}/issues?state=open&labels=release-blocker&per_page=1"),
        1 << 20,
    )
    .await?;
    if !blockers.is_empty() {
        return Err(invalid(
            "open release-blocker issue or PR; land or resolve it before release",
        ));
    }
    let workflows = exec::actions::workflows(gh, api, &r.trigger.workflows).await?;
    for workflow in &workflows {
        for status in ["queued", "in_progress", "waiting", "requested", "pending"] {
            let page: Value = get(
                gh,
                &format!(
                    "{api}/actions/workflows/{}/runs?status={status}&per_page=1",
                    workflow.id
                ),
                1 << 20,
            )
            .await?;
            if !page["workflow_runs"]
                .as_array()
                .ok_or_else(|| invalid("invalid release workflow response"))?
                .is_empty()
            {
                return Err(invalid(
                    "release workflow already in flight; retry after it finishes",
                ));
            }
        }
    }
    // hgl-ai#1198: every variable and secret the tag workflows read at the release
    // commit must exist; the refusal names each missing one and its owner step.
    let mut required = Vec::new();
    for workflow in &workflows {
        let text = file_contents(gh, api, ref_sha, &workflow.path).await?;
        for requirement in super::preflight::requirements(&text)? {
            if !required.contains(&requirement) {
                required.push(requirement);
            }
        }
    }
    if required.is_empty() {
        return Ok(());
    }
    let variables = exec::actions::names(gh, api, "variables").await?;
    let secrets = exec::actions::names(gh, api, "secrets").await?;
    super::preflight::missing(&required, &variables, &secrets)
}

/// Doctor on the release host (hgl-ai#1198): the tag workflows' variables and
/// secrets at current main of a configured GitHub repository. Concrete over the
/// runner: the release group gains no new [`Gh`] bound.
pub async fn release_variables_at_main(
    gh: &GhCli,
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
    let workflows = exec::actions::workflows(gh, &api, &release.trigger.workflows).await?;
    let mut required = Vec::new();
    for workflow in &workflows {
        let text = file_contents(gh, &api, &main, &workflow.path).await?;
        for requirement in super::preflight::requirements(&text)? {
            if !required.contains(&requirement) {
                required.push(requirement);
            }
        }
    }
    if required.is_empty() {
        return Ok(());
    }
    let variables = exec::actions::names(gh, &api, "variables").await?;
    let secrets = exec::actions::names(gh, &api, "secrets").await?;
    super::preflight::missing(&required, &variables, &secrets)
}

/// A push of main and the tag can share a commit. Discard only a known
/// mismatch. An unresolved row could be the failed or pending tag run.
pub(super) fn tag_runs<'a>(
    runs: &'a [Value],
    tag: &str,
    commit: &str,
    workflow: u64,
    event: Option<&str>,
) -> Result<Vec<&'a Value>> {
    let mut selected = Vec::new();
    for run in runs {
        if run["head_sha"] != commit || event.is_some_and(|e| run["event"] != e) {
            continue;
        }
        let branch = run["head_branch"]
            .as_str()
            .filter(|b| *b == tag || hgl_ai_proto::check_branch(b).is_ok());
        let id = run["workflow_id"].as_u64().filter(|id| *id > 0);
        if branch.is_some_and(|b| b != tag) || id.is_some_and(|id| id != workflow) {
            continue;
        }
        if branch.is_none() || id.is_none() {
            return Err(invalid("unresolved tag workflow run identity"));
        }
        selected.push(run);
    }
    Ok(selected)
}

pub(super) async fn watch<G: Gh>(
    gh: &G,
    api: &str,
    r: &Release,
    tag: &str,
    commit: &str,
    deadline: tokio::time::Instant,
    interval: Duration,
) -> Result<()> {
    for id in workflow_ids(gh, api, r).await? {
        loop {
            let runs = exec::actions::workflow_runs(
                gh,
                &format!(
                    "{api}/actions/workflows/{id}/runs?event=push&head_sha={commit}&per_page=100"
                ),
            )
            .await?;
            let runs = tag_runs(&runs, tag, commit, id, Some("push"))?;
            if let Some(run) = runs
                .iter()
                .find(|r| r["status"] == "completed" && r["conclusion"] != "success")
            {
                let rid = run["id"]
                    .as_u64()
                    .ok_or_else(|| invalid("release workflow returned an invalid run ID"))?;
                return Err(invalid(format!(
                    "release workflow {id} failed in run {rid}; rerun the failed jobs, then rerun gh bump"
                )));
            }
            if !runs.is_empty()
                && runs
                    .iter()
                    .all(|r| r["status"] == "completed" && r["conclusion"] == "success")
            {
                break;
            }
            wait(deadline,interval,"timed out waiting for the configured workflows on the tag; inspect the tagged run and rerun gh bump").await?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

async fn release_assets<G: Gh>(gh: &G, api: &str, tag: &str) -> Result<BTreeMap<String, Asset>> {
    let release: Value = get(gh, &format!("{api}/releases/tags/{tag}"), 4 << 20).await?;
    if release["tag_name"] != tag || release["draft"] != false {
        return Err(invalid("published release for the planned tag is missing"));
    }
    let id = release["id"]
        .as_u64()
        .ok_or_else(|| invalid("invalid published release ID"))?;
    let pages = gh
        .read_bounded(
            &format!("{api}/releases/{id}/assets?per_page=100"),
            true,
            4 << 20,
        )
        .await
        .map_err(crate::redacted_gh_error(
            "could not read published release assets",
        ))?;
    let mut found = BTreeMap::new();
    for page in serde_json::Deserializer::from_str(&pages).into_iter::<Vec<Asset>>() {
        for asset in page.map_err(|_| invalid("invalid release assets response"))? {
            if found.insert(asset.name.clone(), asset).is_some() {
                return Err(invalid("duplicate published asset name"));
            }
        }
    }
    Ok(found)
}

fn uploaded<'a>(assets: &'a BTreeMap<String, Asset>, name: &str) -> Result<&'a Asset> {
    assets
        .get(name)
        .filter(|a| a.state == "uploaded" && a.size != 0)
        .ok_or_else(|| invalid(format!("published release asset {name} missing or empty")))
}

fn checksum<'a>(assets: &'a BTreeMap<String, Asset>, name: &str) -> Result<&'a str> {
    uploaded(assets, name)?
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| {
            d.len() == 64
                && d.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .ok_or_else(|| invalid("published asset lacks a GitHub SHA-256 digest"))
}

fn verify_asset(
    assets: &BTreeMap<String, Asset>,
    name: &str,
    companions: &[String],
) -> Result<String> {
    let digest = checksum(assets, name)?;
    let sidecar = checksum(assets, &format!("{name}.sha256"))?;
    // Verify the uploaded sidecar is precisely a sha256sum line for this asset.
    if !["  ", " *"].iter().any(|sep| {
        hex::encode(Sha256::digest(format!("{digest}{sep}{name}\n").as_bytes())) == sidecar
    }) {
        return Err(invalid(
            "uploaded checksum sidecar differs from the asset's SHA-256",
        ));
    }
    for extension in companions {
        uploaded(assets, &format!("{name}.{extension}"))?;
    }
    Ok(digest.into())
}

type Outputs = BTreeMap<String, (String, String)>;

fn formula(
    template: &str,
    repo_target: &BumpRepo,
    r: &Record,
    outputs: &Outputs,
) -> Result<String> {
    let web_base = repo_target.web_base();
    if web_base.is_empty() {
        return Err(invalid(
            "homebrew tap formula requires a configured forge web_base",
        ));
    }
    let full = repo_target.full();
    let mut expected = template
        .replace("{{repo}}", &full)
        .replace("{{version}}", &r.next);
    for (platform, (asset, digest)) in outputs {
        let url = format!("{web_base}/{full}/releases/download/{}/{asset}", r.tag);
        let url_key = format!("{{{{url:{platform}}}}}");
        let sum_key = format!("{{{{sha256:{platform}}}}}");
        if !expected.contains(&url_key) || !expected.contains(&sum_key) {
            return Err(invalid("tap template does not cover the verified assets"));
        }
        expected = expected.replace(&url_key, &url).replace(&sum_key, digest);
    }
    if outputs.is_empty() || expected.contains("{{") {
        return Err(invalid(
            "tap template contains unresolved asset placeholders",
        ));
    }
    Ok(expected)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn verify<G: Gh>(
    gh: &G,
    s: &Settings,
    guard: Guard<'_>,
    release: &Release,
    repo_target: &BumpRepo,
    r: &Record,
    journal: &mut dyn crate::release_back::version::TapJournal,
    commit: &str,
    deadline: tokio::time::Instant,
    interval: Duration,
) -> Result<(Vec<String>, Vec<String>)> {
    let api = repo_target.api();
    let mut outputs = Outputs::new();
    let mut assets = Vec::new();
    let mut taps = Vec::new();
    let mut published = None;
    for target in assets_first(&release.targets) {
        match target {
            Target::GithubRelease { companions, .. } => {
                let files = published.insert(release_assets(gh, &api, &r.tag).await?);
                for (platform, name) in archives(target, &r.next) {
                    if !component(&name) {
                        return Err(invalid("invalid expanded release asset name"));
                    }
                    let digest = verify_asset(files, &name, companions)?;
                    assets.push(format!("{name} sha256:{digest}"));
                    outputs.insert(platform, (name, digest));
                }
            }
            Target::HomebrewTap {
                name,
                repo,
                formula: formula_name,
                bottle,
                checks,
                template,
                branch,
                ..
            } => {
                let tap_target = resolve_authorized_tap(gh, repo_target, s, repo)?;
                let template_path = template
                    .clone()
                    .unwrap_or_else(|| format!("packaging/{formula_name}.rb.tmpl"));
                let template = file_contents(gh, &api, commit, &template_path).await?;
                let expected = formula(&template, repo_target, r, &outputs)?;
                let branch =
                    render_tap_branch(branch.as_deref(), &s.branch_prefix, formula_name, &r.next)?;
                let tag = bottle.as_ref().map_or(&s.tap.bottle_tag, |b| &b.tag);
                let bottle_asset = format!("{formula_name}-{}.{tag}.bottle.tar.gz", r.next);
                let digest = published
                    .as_ref()
                    .and_then(|files| checksum(files, &bottle_asset).ok());
                let tap = tap::Tap {
                    target: &tap_target,
                    configured_repo: repo,
                    branch: &branch,
                    formula: formula_name,
                    expected: &expected,
                    bottle: bottle.as_ref(),
                    digest,
                    checks,
                    land: r.merge_targets.contains(name),
                };
                let key = format!("tap_progress.{name}");
                let progress = tap::Checkpoint {
                    saved: r.extra.get(&key),
                    key,
                    journal,
                };
                let number =
                    Box::pin(tap.verify(gh, s, guard, deadline, interval, progress)).await?;
                taps.push(tap_target.pull_url(number));
            }
        }
    }
    Ok((assets, taps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::fake::FakeGh,
        forge::{ForgeProvider, ResolvedRepo},
        testutil::settings,
    };

    const MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const WORKFLOW: &str = include_str!("../../../../.github/workflows/release.yml");
    const CONFIG: &str = include_str!("../../../../release.toml");

    pub(super) fn file(body: &str) -> String {
        json!({
            "type": "file",
            "encoding": "base64",
            "content": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, body),
        })
        .to_string()
    }

    /// The preflight's GitHub answers, with the tap App's variable and secret
    /// present unless `missing` (hgl-ai#1198).
    fn scripted(missing: bool) -> FakeGh {
        let names: &[&str] = if missing { &[] } else { &["TAP_APP_ID"] };
        scripted_workflow(WORKFLOW, names, missing)
    }

    fn scripted_workflow(workflow: &str, names: &[&str], missing_key: bool) -> FakeGh {
        let variables = names
            .iter()
            .map(|name| json!({"name":name}))
            .collect::<Vec<_>>();
        let variables = json!({"total_count":names.len(),"variables":variables});
        let secrets = if missing_key {
            json!({"total_count":1,"secrets":[{"name":"TAP_TOKEN"}]})
        } else {
            json!({"total_count":1,"secrets":[{"name":"TAP_APP_PRIVATE_KEY"}]})
        };
        FakeGh::default()
            .on(
                "issues?state=open&labels=release-blocker",
                &json!([]).to_string(),
            )
            .on(
                "actions/workflows?",
                &json!({"workflows":[{"id":4,"name":"Release","state":"active","path":".github/workflows/release.yml"}]})
                    .to_string(),
            )
            .on("/runs?status=", &json!({"workflow_runs":[]}).to_string())
            .on("contents/.github/workflows/release.yml", &file(workflow))
            .on("actions/variables?", &variables.to_string())
            .on("actions/secrets?", &secrets.to_string())
    }

    #[tokio::test(start_paused = true)]
    async fn tag_watch_never_advances_on_a_partial_green_result() {
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let path =
            format!("repos/o/r/actions/workflows/4/runs?event=push&head_sha={MAIN}&per_page=100");
        let row = |id, status, conclusion| {
            json!({
                "id":id, "head_branch":"v1", "head_sha":MAIN, "workflow_id":4, "event":"push",
                "status":status, "conclusion":conclusion
            })
        };
        let first = json!({"total_count":2,"workflow_runs":[row(1,"completed","success")]});
        let linked = format!(
            "HTTP/2 200 OK\r\nLink: <{}/{path}&page=2>; rel=next\r\n\r\n{first}",
            exec::GITHUB_API_BASE
        );
        let gh = || scripted(false).once(&path, &linked);
        let last = |status, conclusion| {
            json!({"total_count":2,"workflow_runs":[row(2,status,conclusion)]}).to_string()
        };
        let malformed = |key: &str, value: Value| {
            let mut failed = row(2, "completed", "failure");
            failed[key] = value;
            let body = json!({"total_count":2, "workflow_runs":[failed]});
            (
                gh().on("&page=2", &body.to_string()),
                "unresolved tag workflow",
            )
        };
        for (reader, reason) in [
            malformed("head_branch", Value::Null),
            malformed("head_branch", json!("")),
            malformed("head_branch", json!(3)),
            malformed("workflow_id", Value::Null),
            malformed("workflow_id", json!("4")),
            malformed("workflow_id", json!(0)),
            (gh().fail("&page=2", "untrusted"), "could not read all"),
            (
                gh().on("&page=2", &last("completed", "failure")),
                "failed in run 2",
            ),
            (gh().on("&page=2", &last("in_progress", "")), "timed out"),
        ] {
            let error = watch(
                &reader,
                "repos/o/r",
                release,
                "v1",
                MAIN,
                tokio::time::Instant::now(),
                Duration::ZERO,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(
                reader
                    .calls()
                    .iter()
                    .filter(|call| call.ends_with("&page=2"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn publication_grant_covers_preflight_and_dispatch_without_owner_api_calls() {
        use crate::bump::GhVersionPort;
        use crate::release_back::version::{VersionPublicPort, VersionRecord};
        let mut s = settings();
        let tap_api = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tap_api.path(), "fixture-tap-fleet").unwrap();
        s.tap.api_token_file = Some(tap_api.path().display().to_string());
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let app = scripted(false)
            .on(
                "installation/repositories?per_page=2",
                r#"{"total_count":1,"repositories":[{"full_name":"hhenson/homebrew-hgraph"}]}"#,
            )
            .on(
                "contents/packaging/hgl-ai.rb.tmpl",
                &file(include_str!("../../../../packaging/hgl-ai.rb.tmpl")),
            )
            .on("dispatches", "");
        let owner = FakeGh::default();
        let port = GhVersionPort::new(
            &owner,
            &app,
            &s,
            (release, 7),
            Guard::new(None, None),
            Duration::ZERO,
            s.resolved_repo("hgl-ai"),
        )
        .unwrap();
        let record: VersionRecord = serde_json::from_value(json!({
            "name":"hgl-ai", "revision":7, "next":"2026.12.1", "tag":"2026.12.1",
            "base":MAIN, "current":"0", "created":"fixture", "tag_intent":false,
            "tagged":false, "merge_targets":[]
        }))
        .unwrap();
        port.preflight("hgl-ai", &record).await.unwrap();
        port.preflight_tag("hgl-ai", &record, MAIN).await.unwrap();
        port.dispatch_release("hgl-ai", "Release", &record.tag, "intent", MAIN)
            .await
            .unwrap();
        assert!(owner.calls().is_empty());
        let grant = crate::forge::github::app::publication_permissions();
        let calls = app.calls();
        for (path, scope, required) in [
            ("/actions/variables?", "variables", "read"),
            ("/actions/secrets?", "secrets", "read"),
            ("/contents/", "contents", "read"),
            ("/issues?", "issues", "read"),
            ("/dispatches", "actions", "write"),
        ] {
            assert!(calls.iter().any(|call| call.contains(path)), "{path}");
            assert_eq!(grant[scope], required);
        }
    }

    /// hgl-ai#1198's acceptance: a missing variable or secret refuses before any
    /// tag push, naming it; with both present, the preflight passes.
    #[tokio::test]
    async fn the_preflight_refuses_missing_variables_and_secrets_naming_each() {
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let missing = scripted(true);
        let error = preflight(&missing, "repos/hhenson/hgl-ai", release, MAIN)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("variable TAP_APP_ID"), "{error}");
        assert!(error.contains("secret TAP_APP_PRIVATE_KEY"), "{error}");
        assert!(error.contains("tap App"), "{error}");
        assert!(error.contains("tap-app-checklist"), "{error}");
        preflight(&scripted(false), "repos/hhenson/hgl-ai", release, MAIN)
            .await
            .unwrap();
        assert!(
            missing
                .calls()
                .iter()
                .all(|call| call.starts_with("api --method GET")),
            "the preflight only reads"
        );
    }

    #[tokio::test]
    async fn preflight_checks_bare_job_and_step_conditions_only_as_expressions() {
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let api = "repos/hhenson/hgl-ai";
        let workflow = r#"jobs:
  tap:
    if: JOB_CONDITION
    env:
      TAP_APP_ID: ${{ vars.TAP_APP_ID }}
      TAP_APP_PRIVATE_KEY: ${{ secrets.TAP_APP_PRIVATE_KEY }}
    steps:
      - if: >-
          STEP_CONDITION
        run: echo 'contains(vars.TAP_CHANNELS, github.ref_name)'
"#;
        let literal = "contains('vars.TAP_CHANNELS', github.ref_name)";
        let condition = "contains(vars.TAP_CHANNELS, github.ref_name)";
        let inputs = |job: &str, step: &str, names: &[&str]| {
            let text = workflow
                .replace("JOB_CONDITION", job)
                .replace("STEP_CONDITION", step);
            scripted_workflow(&text, names, false)
        };
        for (job, step) in [(condition, literal), (literal, condition)] {
            let absent = inputs(job, step, &["TAP_APP_ID"]);
            let error = preflight(&absent, api, release, MAIN)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("variable TAP_CHANNELS"), "{error}");
            let supplied = inputs(job, step, &["TAP_APP_ID", "TAP_CHANNELS"]);
            preflight(&supplied, api, release, MAIN).await.unwrap();
        }
        let literals = inputs(literal, literal, &["TAP_APP_ID"]);
        preflight(&literals, api, release, MAIN).await.unwrap();
    }

    #[tokio::test]
    async fn preflight_checks_nested_inputs_and_ignores_retired_comments() {
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let workflow = r#"env:
  ID: ${{ vars.TAP_APP_ID }}
  KEY: ${{ format('{0}', secrets.TAP_APP_PRIVATE_KEY) }}
  # old input: ${{ secrets.TAP_TOKEN }}
"#;
        let api = "repos/hhenson/hgl-ai";
        for reference in [
            "secrets.TAP_APP_PRIVATE_KEY",
            "Secrets.TAP_APP_PRIVATE_KEY",
            "secrets.tap_app_private_key",
        ] {
            let text = workflow.replace("secrets.TAP_APP_PRIVATE_KEY", reference);
            let missing = scripted_workflow(&text, &["TAP_APP_ID"], true);
            let error = preflight(&missing, api, release, MAIN)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("secret TAP_APP_PRIVATE_KEY"),
                "{reference}: {error}"
            );
            assert!(error.contains("tap App"), "{error}");
            assert!(!error.contains("TAP_APP_ID"), "{error}");
            let present = scripted_workflow(&text, &["TAP_APP_ID"], false);
            preflight(&present, api, release, MAIN).await.unwrap();
        }
        let live = workflow.replace("# old input:", "TOKEN:");
        let retired = scripted_workflow(&live, &["TAP_APP_ID"], false);
        let error = preflight(&retired, api, release, MAIN)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("secret TAP_TOKEN"), "{error}");
    }

    /// The doctor entry reads the workflows at main through the concrete runner
    /// (hgl-ai#1198): a scripted `gh` answers the preflight's endpoints.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn the_release_host_check_reads_the_workflows_at_main() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let workflow_json = dir.path().join("workflow.json");
        std::fs::write(&workflow_json, file(WORKFLOW)).unwrap();
        let program = dir.path().join("gh");
        let draft = dir.path().join("gh.draft");
        std::fs::write(
            &draft,
            format!(
                r#"#!/bin/sh
set -eu
case "$*" in
  *"/actions/workflows?per_page=100")
    printf '{{"workflows":[{{"id":4,"name":"Release","state":"active","path":".github/workflows/release.yml"}}]}}'
    ;;
  *"/actions/variables?per_page=100")
    printf '{{"total_count":1,"variables":[{{"name":"TAP_APP_ID"}}]}}'
    ;;
  *"/actions/secrets?per_page=100")
    printf '{{"total_count":1,"secrets":[{{"name":"TAP_APP_PRIVATE_KEY"}}]}}'
    ;;
  *"/contents/.github/workflows/release.yml?ref="*)
    cat "{workflow_json}"
    ;;
  *"/git/ref/heads/main")
    printf '{{"object":{{"sha":"{main}"}}}}'
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
                main = MAIN,
                workflow_json = workflow_json.display(),
            ),
        )
        .unwrap();
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &program])
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let mut s = settings();
        s.repos.push("hgl-ai".into());
        let gh = GhCli {
            launch: crate::exec::GhLaunch::Release,
            program: program.display().to_string(),
            timeout: std::time::Duration::from_secs(10),
            scrub_env: vec![
                "GH_TOKEN".into(),
                "GH_ENTERPRISE_TOKEN".into(),
                "GITHUB_TOKEN".into(),
                "GITHUB_ENTERPRISE_TOKEN".into(),
                "GH_HOST".into(),
            ],
            ..GhCli::default()
        };
        release_variables_at_main(&gh, &s, "hgl-ai", release)
            .await
            .unwrap();
    }

    struct Unused;
    impl crate::release_back::version::TapJournal for Unused {
        fn save_tap(
            &mut self,
            _: String,
            _: Value,
        ) -> crate::release_back::port::BoxFuture<'_, Result<()>> {
            panic!("verification alone never records a landing")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn release_requires_each_configured_companion_but_no_companion_checksum() {
        let s = settings();
        let source = BumpRepo::resolve(&s, "hgl-ai").unwrap();
        let record: Record = serde_json::from_value(json!({
            "name":"hgl-ai", "base":MAIN, "current":"0", "next":"1", "tag":"1",
            "revision":1, "created":"fixture", "merge_targets":[], "tag_intent":false,
            "tagged":true, "done":false
        }))
        .unwrap();
        let config = CONFIG.rsplit_once("[[release.target]]").unwrap().0;
        let declaration = r#"companions = ["sigstore.json"]"#;
        for invalid in [r#""sha256""#, r#""../bad""#, r#""asc", "asc""#] {
            let text = config.replace(declaration, &format!("companions = [{invalid}]"));
            assert!(crate::release::Config::parse("hgl-ai", &text).is_err());
        }
        for (required, state, size, valid) in [
            (false, "", 0, true),
            (true, "", 0, false),
            (true, "starter", 1, false),
            (true, "uploaded", 0, false),
            (true, "uploaded", 1, true),
        ] {
            let text = if required {
                config.to_owned()
            } else {
                config.replace(declaration, "")
            };
            let parsed = crate::release::Config::parse("hgl-ai", &text).unwrap();
            let crate::release::Entry::Sources(release) = parsed.select("hgl-ai", None).unwrap()
            else {
                panic!("expected explicit version sources")
            };
            let mut assets = Vec::new();
            let digest = "a".repeat(64);
            for (platform, name) in archives(&release.targets[0], "1") {
                let sum = crate::tap::sha256_hex(format!("{digest}  {name}\n").as_bytes());
                assets.push(json!({"name":name,"state":"uploaded","size":1,"digest":format!("sha256:{digest}")}));
                assets.push(json!({"name":format!("{name}.sha256"),"state":"uploaded","size":1,"digest":format!("sha256:{sum}")}));
                let (state, size) = if platform == "aarch64-apple-darwin" {
                    (state, size)
                } else {
                    ("uploaded", 1)
                };
                if !state.is_empty() {
                    assets.push(
                        json!({"name":format!("{name}.sigstore.json"),"state":state,"size":size}),
                    );
                }
            }
            let gh = FakeGh::default()
                .on(
                    "releases/tags/1",
                    r#"{"id":4,"draft":false,"tag_name":"1"}"#,
                )
                .on("releases/4/assets", &json!(assets).to_string());
            let result = verify(
                &gh,
                &s,
                Guard::new(None, None),
                release,
                &source,
                &record,
                &mut Unused,
                MAIN,
                tokio::time::Instant::now(),
                Duration::ZERO,
            )
            .await;
            if valid {
                assert_eq!(result.unwrap().0.len(), 3);
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("darwin.tar.gz.sigstore.json")
                );
            }
        }
    }

    // Both publication paths must work without a working profile for the tap.
    #[tokio::test(start_paused = true)]
    async fn bump_and_publication_report_the_public_tap_with_or_without_a_stanza() {
        use crate::bump::GhVersionPort;
        use crate::release_back::version::{VersionPublicPort, VersionRecord};

        const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const FIRST: &str = "cccccccccccccccccccccccccccccccccccccccc";
        let mut cfg: hgl_ai_config::Config =
            toml::from_str(include_str!("../../../../examples/release-back.toml")).unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .profiles
            .get_mut("github")
            .unwrap()
            .owner = "publisher".into();
        let token = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token.path(), "fixture-tap").unwrap();
        cfg.github.tap.api_token_file = Some(token.path().display().to_string());
        cfg.github.tap.repo = "packages".into();
        cfg.github.repos.push("app".into());
        cfg.release
            .as_mut()
            .unwrap()
            .repos
            .insert("app".into(), Default::default());
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        assert!(!s.resolved_repos.contains_key("packages"));
        assert!(!s.github_serves_any());
        let providers = crate::release_back::port::providers_from_settings(&s, None, None);
        let public = ResolvedRepo::from_config(providers.public.resolved_target("app").unwrap());
        // A direct bump coexists with an unrelated release-back owner on this host.
        cfg.release.as_mut().unwrap().repos.remove("app");
        let forge = cfg.forge.as_mut().unwrap();
        let mut other = forge.profiles["github"].clone();
        other.owner = "unrelated".into();
        forge.profiles.insert("other".into(), other);
        cfg.release.as_mut().unwrap().profile = Some("other".into());
        cfg.forge.as_mut().unwrap().repos.insert(
            "app".into(),
            hgl_ai_config::ForgeRepoOverride {
                profile: Some("github".into()),
                owner: None,
            },
        );
        cfg.validate().unwrap();
        let direct = Settings::from_config(&cfg).unwrap();
        let source = BumpRepo::resolve(&direct, "app").unwrap();
        let release: Release = toml::from_str(
            r#"
[version]
scheme="semver"
tag="{version}"
sources=[{kind="file",path="VERSION"}]
[trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[target]]
name="assets"
kind="github-release"
assets=["tool-{target}.zip"]
targets=["linux"]
checksums="sha256"
[[target]]
name="tap"
kind="homebrew-tap"
repo="Packages"
formula="tool"
flow="workflow-pr"
"#,
        )
        .unwrap();
        let version: VersionRecord = serde_json::from_value(json!({
            "name":"app", "revision":7, "next":"1.0.0", "tag":"1.0.0", "base":MAIN,
            "current":"0", "created":"fixture", "tag_intent":false,"tagged":true,"merge_targets":[]
        }))
        .unwrap();
        let record: Record = serde_json::from_value(json!(version)).unwrap();
        let digest = "d".repeat(64);
        let root = "https://github.com/publisher/app/releases/download/1.0.0";
        let template =
            "  url \"{{url:linux}}\"\n  sha256 \"{{sha256:linux}}\"\n  license \"MIT\"\n\nend\n";
        let rendered = format!(
            "  url \"{root}/tool-linux.zip\"\n  sha256 \"{digest}\"\n  license \"MIT\"\n\nend\n"
        );
        let stanza = format!(
            "  bottle do\n    root_url \"{root}\"\n    sha256 arm64_tahoe: \"{digest}\"\n  end"
        );
        let bottled = crate::tap::place_stanza(&rendered, &stanza, &s.tap.anchor).unwrap();
        let asset = |name: &str, sha: &str| json!({"name":name, "state":"uploaded", "size":1, "digest":format!("sha256:{sha}")});
        let assets = json!([
            asset("tool-linux.zip", &digest),
            asset(
                "tool-linux.zip.sha256",
                &crate::tap::sha256_hex(format!("{digest}  tool-linux.zip\n").as_bytes())
            ),
            asset("tool-1.0.0.arm64_tahoe.bottle.tar.gz", &digest)
        ]);
        let tap = "publisher/packages";
        let pull = json!({
            "number":8, "user":{"login":"publisher"}, "state":"open", "draft":false, "changed_files":1,
            "head":{"ref":"codex/tool-1.0.0","sha":HEAD,"repo":{"full_name":tap}},
            "base":{"ref":"main","sha":MAIN,"repo":{"full_name":tap}}
        });
        let interval = Duration::from_secs(1);
        for found in [&rendered, &bottled] {
            let gh = FakeGh::default()
                .on("installation/repositories", &json!({"total_count":1,"repositories":[{"full_name":tap}]}).to_string())
                .on("publisher/app/releases/tags/", r#"{"id":4,"draft":false,"tag_name":"1.0.0"}"#)
                .on("publisher/app/releases/4/assets", &assets.to_string())
                .on("publisher/app/contents/packaging/tool.rb.tmpl", &file(template))
                .on("publisher/packages/pulls?state=all", &json!([pull]).to_string())
                .on("pulls/8/files", r#"[{"filename":"Formula/tool.rb","status":"added"}]"#)
                .on("pulls/8/commits", &json!([{"sha":FIRST}]).to_string())
                .on("pulls/8", &pull.to_string())
                .on("git/ref/heads/main", &json!({"object":{"sha":MAIN}}).to_string())
                .on("git/trees/", &json!({"truncated":false,"tree":[{"path":"Formula/tool.rb","type":"blob","mode":"100644","sha":HEAD}]}).to_string())
                .on(&format!("contents/Formula/tool.rb?ref={FIRST}"), &file(&rendered))
                .on(&format!("contents/Formula/tool.rb?ref={HEAD}"), &file(found));
            validate_targets(&gh, &source, &direct, &release, &record, MAIN, None)
                .await
                .unwrap();
            let (_, taps) = verify(
                &gh,
                &direct,
                Guard::new(None, None),
                &release,
                &source,
                &record,
                &mut Unused,
                MAIN,
                tokio::time::Instant::now() + interval,
                interval,
            )
            .await
            .unwrap();
            assert_eq!(taps, ["https://github.com/publisher/packages/pull/8"]);
            let port = GhVersionPort::new(
                &gh,
                &gh,
                &s,
                (&release, 7),
                Guard::new(None, None),
                interval,
                public.clone(),
            )
            .unwrap();
            port.preflight("app", &version).await.unwrap();
            let proof = port
                .verify_publication("app", &version, MAIN, &mut Unused)
                .await
                .unwrap();
            assert_eq!(proof.taps, taps);
            assert!(
                gh.calls()
                    .iter()
                    .all(|call| !call.contains("dispatches") && !call.contains("git-push"))
            );
        }
    }

    /// F1 of review r16 (#837): the release workflow opens the tap pull request with the tap
    /// App's token, so its author is the App's bot. It verifies when `[github.tap] pr_author`
    /// names that login, and not otherwise; an owner-authored one is then refused.
    #[tokio::test]
    async fn a_tap_pull_request_opened_by_the_tap_app_verifies_as_configured() {
        const HEAD: &str = "1111111111111111111111111111111111111111";
        const BASE: &str = "2222222222222222222222222222222222222222";
        const MERGE: &str = "3333333333333333333333333333333333333333";
        let formula = "class HglAi < Formula\nend\n";
        let gh_for = |author: &str| {
            let s = settings();
            let tap = format!("{}/homebrew-hgraph", s.owner);
            let pull = json!({
                "number": 8, "user": {"login": author}, "state": "closed", "draft": false,
                "merged": true, "merged_at": "2026-12-04T00:00:00Z", "merge_commit_sha": MERGE,
                "changed_files": 1,
                "head": {"ref": "codex/hgl-ai-2026.12.1", "sha": HEAD, "repo": {"full_name": tap}},
                "base": {"ref": "main", "sha": BASE, "repo": {"full_name": tap}}
            });
            let tree = json!({"truncated": false, "tree": [
                {"path": "Formula/hgl-ai.rb", "type": "blob", "mode": "100644", "sha": HEAD}
            ]});
            let file = json!({
                "type": "file", "encoding": "base64",
                "content": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, formula)
            });
            crate::exec::fake::FakeGh::default()
                .on("pulls?state=all", &json!([pull]).to_string())
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":MERGE}}).to_string(),
                )
                .on(
                    "pulls/8/files",
                    &json!([{"filename": "Formula/hgl-ai.rb", "status": "added"}]).to_string(),
                )
                .on("pulls/8", &pull.to_string())
                .on("git/trees/", &tree.to_string())
                .on("contents/Formula/hgl-ai.rb", &file.to_string())
        };
        let verify = async |s: &Settings, author: &str| {
            let gh = gh_for(author);
            let source = BumpRepo::resolve(s, "hgl-ai").unwrap();
            let target = resolve_authorized_tap(&gh, &source, s, "homebrew-hgraph").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let tap = tap::Tap {
                target: &target,
                configured_repo: "homebrew-hgraph",
                branch: "codex/hgl-ai-2026.12.1",
                formula: "hgl-ai",
                expected: formula,
                bottle: None,
                digest: None,
                checks: &[],
                land: false,
            };
            tap.verify(
                &gh,
                s,
                Guard::new(None, None),
                deadline,
                Duration::from_millis(1),
                tap::Checkpoint {
                    saved: None,
                    key: "tap".into(),
                    journal: &mut Unused,
                },
            )
            .await
        };
        let mut s = settings();
        let token = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token.path(), "fixture-fleet").unwrap();
        s.tap.api_token_file = Some(token.path().display().to_string());
        let app = "hgl-tap[bot]";
        let err = verify(&s, app).await.unwrap_err().to_string();
        assert!(err.contains("PR author"), "{err}");
        let owner = s.owner.clone();
        assert_eq!(
            verify(&s, &owner).await.unwrap(),
            8,
            "unset: the tap's owner"
        );
        s.tap.pr_author = Some(app.into());
        assert_eq!(verify(&s, app).await.unwrap(), 8);
        assert!(verify(&s, &owner).await.is_err(), "set: only the App");
    }

    #[test]
    fn formula_uses_resolved_web_base_and_rejects_empty_web_base() {
        let mut s = settings();
        s.repos = vec!["beta".into()];
        s.resolved_repos.insert(
            "beta".into(),
            ResolvedRepo::new(
                "beta",
                ForgeProvider::Github,
                "ent-owner",
                "https://forge-ent.example.test/service",
                "https://forge-ent.example.test/service/v3",
                "https://forge-ent.example.test/service/ent-owner/beta.git",
            ),
        );
        let target = BumpRepo::resolve(&s, "beta").unwrap();
        let record: Record = serde_json::from_value(json!({
            "name": "beta",
            "base": "0".repeat(40),
            "current": "1.2.3",
            "next": "1.2.4",
            "tag": "v1.2.4",
            "revision": 1,
            "created": "2026-12-03T12:00:00Z",
            "merge_targets": [],
            "head": null,
            "pr": null,
            "landed": null,
            "tag_intent": false,
            "tagged": false,
            "status_after": null,
            "report": null,
            "done": false
        }))
        .unwrap();
        let mut outputs = Outputs::new();
        outputs.insert(
            "linux".into(),
            ("beta-1.2.4-linux.zip".into(), "a".repeat(64)),
        );
        let tmpl = "repo={{repo}} ver={{version}} url={{url:linux}} sha={{sha256:linux}}";
        let rendered = formula(tmpl, &target, &record, &outputs).unwrap();
        assert!(
            rendered.contains(
                "url=https://forge-ent.example.test/service/ent-owner/beta/releases/download/v1.2.4/beta-1.2.4-linux.zip"
            ),
            "expected enterprise asset URL, got: {rendered}"
        );

        s.resolved_repos.get_mut("beta").unwrap().web_base.clear();
        let empty_web_target = BumpRepo::resolve(&s, "beta").unwrap();
        assert!(formula(tmpl, &empty_web_target, &record, &outputs).is_err());
    }

    #[test]
    fn tap_branch_rejects_lock_components() {
        assert_eq!(
            render_tap_branch(Some("release/{version}"), "codex/", "beta", "1.2.4").unwrap(),
            "release/1.2.4"
        );
        assert_eq!(
            render_tap_branch(None, "codex/", "beta", "1.2.4").unwrap(),
            "codex/beta-1.2.4"
        );
        assert_eq!(
            render_tap_branch(Some("release/{version}.LOCK"), "codex/", "beta", "1.2.4").unwrap(),
            "release/1.2.4.LOCK"
        );
        assert_eq!(
            render_tap_branch(Some("release.LOCK/{version}"), "codex/", "beta", "1.2.4").unwrap(),
            "release.LOCK/1.2.4"
        );
        for bad in [
            Some("release/{version}.lock"),
            Some("release.lock/{version}"),
            Some("nested/dir.lock/beta-{version}"),
        ] {
            assert!(
                render_tap_branch(bad, "codex/", "beta", "1.2.4").is_err(),
                "expected lowercase .lock tap branch {bad:?} to be rejected"
            );
        }
        assert!(render_tap_branch(None, "codex.lock/", "beta", "1.2.4").is_err());
    }
}
