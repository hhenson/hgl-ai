//! Checks on the tagged commit and the exact tap PR head. Assets are identified
//! by GitHub's digest of their uploaded bytes, including the checksum sidecars.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    BumpRepo, Release,
    config::{TapFlow, Target, component},
    execute::{Record, check_pull, sha, wait, write},
    file_contents, get,
};
use crate::{
    Result, Settings, exec,
    exec::{Gh, GhCli},
    guard::Guard,
    invalid, redacted_gh_error,
};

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

/// Resolve and authorize a Homebrew tap target against the source release's host and owner
/// credential so unsupported providers or cross-host taps fail before any tag is pushed.
fn resolve_authorized_tap<G: Gh>(
    gh: &G,
    repo_target: &BumpRepo,
    s: &Settings,
    tap_repo: &str,
) -> Result<BumpRepo> {
    let tap_target = BumpRepo::resolve(s, tap_repo)?;
    if !tap_target.host().eq_ignore_ascii_case(repo_target.host()) {
        return Err(crate::Error::Unsupported("homebrew_tap_cross_host".into()));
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
    if tap_target.web_base().is_empty() {
        return Err(invalid(
            "homebrew tap publication requires a configured tap web_base",
        ));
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
            Target::GithubRelease { .. } => {
                for (key, name) in archives(target, &r.next) {
                    if !component(&name)
                        || !names.insert(name.clone())
                        || !names.insert(format!("{name}.sha256"))
                    {
                        return Err(invalid("invalid or duplicate expanded release asset name"));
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
                repo,
                template,
                formula: formula_name,
                flow,
                branch,
                ..
            } => {
                if !matches!(flow, TapFlow::WorkflowPr) {
                    return Err(invalid("no execution adapter for this publish target"));
                }
                let _ = resolve_authorized_tap(gh, repo_target, s, repo)?;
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
        for requirement in super::preflight::requirements(&text) {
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
        for requirement in super::preflight::requirements(&text) {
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

fn checksum<'a>(assets: &'a BTreeMap<String, Asset>, name: &str) -> Result<&'a str> {
    let asset = assets
        .get(name)
        .filter(|a| a.state == "uploaded" && a.size != 0)
        .ok_or_else(|| invalid("published release asset or sidecar missing or empty"))?;
    asset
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

fn verify_asset(assets: &BTreeMap<String, Asset>, name: &str) -> Result<String> {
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
    commit: &str,
    merge_targets: &[String],
    taps_by_repo: Option<&BTreeMap<String, G>>,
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
            Target::GithubRelease { .. } => {
                let files = published.insert(release_assets(gh, &api, &r.tag).await?);
                for (platform, name) in archives(target, &r.next) {
                    if !component(&name) {
                        return Err(invalid("invalid expanded release asset name"));
                    }
                    let digest = verify_asset(files, &name)?;
                    assets.push(format!("{name} sha256:{digest}"));
                    outputs.insert(platform, (name, digest));
                }
            }
            Target::HomebrewTap {
                name,
                repo,
                formula: formula_name,
                flow: TapFlow::WorkflowPr,
                template,
                branch,
                ..
            } => {
                let tap_client = match taps_by_repo {
                    Some(clients) => clients
                        .get(repo)
                        .ok_or_else(|| invalid("missing tap client"))?,
                    None => gh,
                };
                let tap_target = resolve_authorized_tap(tap_client, repo_target, s, repo)?;
                let template_path = template
                    .clone()
                    .unwrap_or_else(|| format!("packaging/{formula_name}.rb.tmpl"));
                let template = file_contents(gh, &api, commit, &template_path).await?;
                let expected = formula(&template, repo_target, r, &outputs)?;
                let branch =
                    render_tap_branch(branch.as_deref(), &s.branch_prefix, formula_name, &r.next)?;
                // The bottle `tap release` publishes to this release, by GitHub's digest of
                // its uploaded bytes: a stanza on the tap pull request must name it.
                let bottle_asset = format!(
                    "{formula_name}-{}.{}.bottle.tar.gz",
                    r.next, s.tap.bottle_tag
                );
                let bottle = published
                    .as_ref()
                    .and_then(|files| checksum(files, &bottle_asset).ok())
                    .map(str::to_owned);
                let number = verify_tap(
                    tap_client,
                    s,
                    guard,
                    &tap_target,
                    &branch,
                    formula_name,
                    &expected,
                    bottle.as_deref(),
                    merge_targets.contains(name),
                    deadline,
                    interval,
                )
                .await?;
                taps.push(tap_target.pull_url(number));
            }
            _ => return Err(invalid("no execution adapter for this publish target")),
        }
    }
    Ok((assets, taps))
}

#[allow(clippy::too_many_arguments)]
async fn verify_tap<G: Gh>(
    gh: &G,
    s: &Settings,
    guard: Guard<'_>,
    tap_target: &BumpRepo,
    branch: &str,
    formula_name: &str,
    expected: &str,
    bottle: Option<&str>,
    merge: bool,
    deadline: tokio::time::Instant,
    interval: Duration,
) -> Result<u64> {
    let tap = tap_target.full();
    let api = tap_target.api();
    let tap_owner = tap_target.owner();
    // FORGE-12: the release workflow opens the tap pull request with the tap App's token, so
    // GitHub names the App's bot as its author; the branch, repository and formula bind it.
    let tap_author = s.tap.pr_author_or(tap_owner);
    let path = format!("Formula/{formula_name}.rb");
    let matches: Vec<Value> = get(
        gh,
        &format!("{api}/pulls?state=all&base=main&head={tap_owner}:{branch}&per_page=2"),
        1 << 20,
    )
    .await?;
    let [pr] = matches.as_slice() else {
        return Err(invalid(
            "expected one workflow-created tap PR; inspect the release tap job and resume",
        ));
    };
    let number = pr["number"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("invalid tap PR number"))?;
    let head = sha(&pr["head"]["sha"])?.to_string();
    loop {
        let pr_path = format!("{api}/pulls/{number}");
        let pr: Value = get(gh, &pr_path, 1 << 20).await?;
        check_pull(&pr, &tap, branch, &head, tap_author)?;
        if pr["changed_files"] != 1 {
            return Err(invalid("tap PR must change only the configured formula"));
        }
        let base = sha(&pr["base"]["sha"])?;
        // GitHub's PR file list retains the original diff after the PR merges.
        // Bracket this mutable endpoint with reads of the exact PR head and base.
        let files: Vec<Value> = get(gh, &format!("{pr_path}/files?per_page=2"), 2 << 20).await?;
        if files.len() != 1
            || files[0]["filename"] != path
            || !matches!(files[0]["status"].as_str(), Some("added" | "modified"))
        {
            return Err(invalid(
                "tap PR includes changes outside the configured formula",
            ));
        }
        super::files::regular_formula(gh, &api, &head, &path).await?;
        let found = file_contents(gh, &api, &head, &path).await?;
        tap_formula(gh, s, &api, &pr_path, &path, expected, &found, bottle).await?;
        let latest: Value = get(gh, &pr_path, 1 << 20).await?;
        check_pull(&latest, &tap, branch, &head, tap_author)?;
        if latest["base"]["sha"] != base || latest["merged"] != pr["merged"] {
            return Err(invalid("tap PR changed during formula verification; retry"));
        }
        if pr["merged"] == true {
            let landed = sha(&pr["merge_commit_sha"])?;
            super::files::regular_formula(gh, &api, landed, &path).await?;
            let merged = file_contents(gh, &api, landed, &path).await?;
            if merged != found {
                return Err(invalid("merged tap formula differs from verified release"));
            }
            return Ok(number);
        }
        if pr["state"] != "open" || pr["draft"] != false {
            return Err(invalid("tap PR is closed or a draft"));
        }
        if tap_target.main_head(gh).await? != base {
            return Err(invalid("tap main moved while verifying; rerun gh bump"));
        }
        if !merge {
            return Ok(number);
        }
        if pr["mergeable_state"] == "clean"
            && pr["mergeable"] == true
            && green(gh, &api, &head).await?
        {
            let latest: Value = get(gh, &pr_path, 1 << 20).await?;
            check_pull(&latest, &tap, branch, &head, tap_author)?;
            if latest["base"]["sha"] != base || latest["mergeable_state"] != "clean" {
                return Err(invalid("tap base or mergeability changed; rerun gh bump"));
            }
            let response = write(
                gh,
                guard,
                "PUT",
                &format!("{pr_path}/merge"),
                json!({"sha":head}),
                "merging verified tap PR at its exact head",
            )
            .await?;
            if response["merged"] != true {
                return Err(invalid("GitHub refused the tap merge; rerun gh bump"));
            }
            continue;
        }
        wait(
            deadline,
            interval,
            "tap CI is pending or merge is blocked; resolve the tap PR and rerun gh bump",
        )
        .await?;
    }
}

/// FORGE-12: a tap pull request's formula is the rendered one exactly, or that plus the bottle
/// stanza the bottle run added, with the formula commit (the pull request's first) unchanged
/// and the stanza's digest that of the published bottle. Anything else fails.
#[allow(clippy::too_many_arguments)]
async fn tap_formula<G: Gh>(
    gh: &G,
    s: &Settings,
    api: &str,
    pr_path: &str,
    path: &str,
    expected: &str,
    found: &str,
    bottle: Option<&str>,
) -> Result<()> {
    let differs =
        || invalid("tap formula differs from the tagged template and verified asset checksums");
    match crate::tap::check_formula(expected, found, &s.tap.anchor, &s.tap.bottle_tag, bottle) {
        Ok(crate::tap::TapFormula::Exact) => Ok(()),
        Ok(crate::tap::TapFormula::Stanza) => {
            let commits: Vec<Value> =
                get(gh, &format!("{pr_path}/commits?per_page=100"), 2 << 20).await?;
            let first = commits
                .first()
                .map(|c| sha(&c["sha"]))
                .transpose()?
                .ok_or_else(differs)?;
            if file_contents(gh, api, first, path).await? != expected {
                return Err(invalid(
                    "tap pull request's formula commit differs from the rendered formula",
                ));
            }
            Ok(())
        }
        Err(_) => Err(differs()),
    }
}

async fn green<G: Gh>(gh: &G, api: &str, head: &str) -> Result<bool> {
    let checks: Value = get(
        gh,
        &format!("{api}/commits/{head}/check-runs?filter=latest&per_page=100"),
        3 << 20,
    )
    .await?;
    let checks_list = checks["check_runs"]
        .as_array()
        .ok_or_else(|| invalid("invalid tap check runs"))?;
    if checks["total_count"].as_u64() != Some(checks_list.len() as u64) {
        return Err(invalid("incomplete tap checks response"));
    }
    let statuses: Value = get(
        gh,
        &format!("{api}/commits/{head}/status?per_page=100"),
        3 << 20,
    )
    .await?;
    if statuses["sha"] != head {
        return Err(invalid("tap statuses refer to another head"));
    }
    let status_list = statuses["statuses"]
        .as_array()
        .ok_or_else(|| invalid("invalid tap statuses"))?;
    let mut has_check = !status_list.is_empty() && statuses["state"] == "success";
    if !status_list.is_empty() && !has_check {
        return Ok(false);
    }
    for c in checks_list {
        if c["head_sha"] != head || c["status"] != "completed" {
            return Ok(false);
        }
        match c["conclusion"].as_str() {
            Some("success") => has_check = true,
            Some("neutral" | "skipped") => (),
            _ => return Ok(false),
        }
    }
    Ok(has_check)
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

    fn file(body: &str) -> String {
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
        let variables = if missing {
            json!({"total_count":0,"variables":[]})
        } else {
            json!({"total_count":1,"variables":[{"name":"TAP_APP_ID"}]})
        };
        let secrets = if missing {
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
            .on("contents/.github/workflows/release.yml", &file(WORKFLOW))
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
        let s = settings();
        let config = crate::release::Config::parse("hgl-ai", CONFIG).unwrap();
        let crate::release::Entry::Sources(release) = config.select("hgl-ai", None).unwrap() else {
            panic!("expected explicit version sources")
        };
        let app = scripted(false)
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
            release,
            Guard::new(None, None),
            Duration::ZERO,
            s.resolved_repo("hgl-ai"),
        )
        .unwrap();
        let record: VersionRecord =
            serde_json::from_value(json!({"next":"2026.12.1","tag":"2026.12.1"})).unwrap();
        port.preflight("hgl-ai", &record, MAIN).await.unwrap();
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
        let error = preflight(&scripted(true), "repos/hhenson/hgl-ai", release, MAIN)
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
            scripted(true)
                .calls()
                .iter()
                .all(|call| call.starts_with("api --method GET")),
            "the preflight only reads"
        );
    }

    /// The doctor entry reads the workflows at main through the concrete runner
    /// (hgl-ai#1198): a scripted `gh` answers the preflight's endpoints.
    #[tokio::test]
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
                    "pulls/8/files",
                    &json!([{"filename": "Formula/hgl-ai.rb", "status": "added"}]).to_string(),
                )
                .on("pulls/8", &pull.to_string())
                .on("git/trees/", &tree.to_string())
                .on("contents/Formula/hgl-ai.rb", &file.to_string())
        };
        let verify = async |s: &Settings, author: &str| {
            let gh = gh_for(author);
            let target = BumpRepo::resolve(s, "homebrew-hgraph").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            verify_tap(
                &gh,
                s,
                Guard::new(None, None),
                &target,
                "codex/hgl-ai-2026.12.1",
                "hgl-ai",
                formula,
                None,
                false,
                deadline,
                Duration::from_millis(1),
            )
            .await
        };
        let mut s = settings();
        s.repos.push("homebrew-hgraph".into());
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
