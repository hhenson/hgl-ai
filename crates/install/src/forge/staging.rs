//! Landing staging order and reconcile fence (FORGE-15):
//!
//! 1. Refuse to land while `HGL_STATE/forge.reconcile.<repo>` is present.
//! 2. Push the merge commit to the second host as `refs/landing/<change>`.
//! 3. Move `main` on the forge (and mark the PR landed).
//! 4. Move `main` on the second host.
//! 5. Acknowledge (`landed.log` and `landed` note).
//! 6. Delete `refs/landing/<change>` only after the change has landed or closed.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hgl_ai_bus::{Bus, BusError, Lease};
use hgl_ai_proto::{check_head, check_state_key, land_lock_key, repo_key};
use serde_json::json;
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;

use crate::forge::api::{Client, Req};
use crate::forge::backup::restore_marker_path;
use crate::sys::{Cmd, System};
use crate::{Error, Result, other};

pub const LANDING_REF_PREFIX: &str = "refs/landing/";
pub const RECOVERED_BRANCH_PREFIX: &str = "recovered/";

struct LeaseShared {
    lease: Mutex<Option<Lease>>,
    lost: AtomicBool,
}

/// Exclusive per-repository landing/reconcile lease (`HGL_LOCKS/lock.land.<repo>`) with
/// background renewal and explicit pre-step [`ForgeLease::confirm`] verification.
pub struct ForgeLease {
    name: String,
    shared: Arc<LeaseShared>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl ForgeLease {
    /// Acquire `HGL_LOCKS/lock.land.<repo>` and spawn periodic renewal inside `locks_max_age`.
    pub async fn acquire(bus: &Bus, repo: &str, holder: &str) -> Result<Self> {
        let name = land_lock_key(repo);
        check_state_key(&name).map_err(|e| other(e.to_string()))?;
        let max_age = bus.locks_max_age().await?;
        let every = (max_age / 3).clamp(Duration::from_millis(25), Duration::from_secs(60));
        let lease = bus
            .lock_acquire(&name, holder)
            .await
            .map_err(|e| other(format!("landing lock {name} unavailable: {e}")))?;
        let shared = Arc::new(LeaseShared {
            lease: Mutex::new(Some(lease)),
            lost: AtomicBool::new(false),
        });
        let (stop, mut stopped) = oneshot::channel();
        let bg = shared.clone();
        let bg_name = name.clone();
        let task = tokio::spawn(async move {
            let mut lost = false;
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = tokio::time::sleep(every), if !lost => {
                        let mut guard = bg.lease.lock().await;
                        if let Some(l) = guard.as_mut() {
                            match l.refresh().await {
                                Ok(()) => {}
                                Err(BusError::LeaseLost { .. }) => {
                                    bg.lost.store(true, Ordering::SeqCst);
                                    *guard = None;
                                    lost = true;
                                }
                                Err(e) => {
                                    eprintln!("warning: refreshing {bg_name}: {e}");
                                }
                            }
                        } else {
                            lost = true;
                        }
                    }
                }
            }
            if let Some(l) = bg.lease.lock().await.take()
                && !bg.lost.load(Ordering::SeqCst)
            {
                let _ = l.release().await;
            }
        });
        Ok(Self {
            name,
            shared,
            stop: Some(stop),
            task: Some(task),
        })
    }

    /// Refresh and prove the lease is still ours right before executing `step`.
    pub async fn confirm(&self, step: &str) -> Result<()> {
        if self.shared.lost.load(Ordering::SeqCst) {
            return Err(other(format!(
                "landing lock {} lost before {step}",
                self.name
            )));
        }
        let mut guard = self.shared.lease.lock().await;
        let Some(lease) = guard.as_mut() else {
            self.shared.lost.store(true, Ordering::SeqCst);
            return Err(other(format!(
                "landing lock {} lost before {step}",
                self.name
            )));
        };
        match lease.refresh().await {
            Ok(()) => Ok(()),
            Err(BusError::LeaseLost { .. }) => {
                self.shared.lost.store(true, Ordering::SeqCst);
                *guard = None;
                Err(other(format!(
                    "landing lock {} expired or taken before {step}",
                    self.name
                )))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Stop background renewal and release the lease if still ours.
    pub async fn release(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ForgeLease {
    fn drop(&mut self) {
        self.stop.take();
    }
}

/// `HGL_STATE/forge.reconcile.<repo>`: present after a restore until the reconcile pass ends.
pub fn reconcile_fence_key(repo: &str) -> String {
    format!("forge.reconcile.{}", repo_key(repo))
}

/// `HGL_STATE/forge.max_number.<repo>`: monotonic high-water numbering floor in hub state.
pub fn max_number_key(repo: &str) -> String {
    format!("forge.max_number.{}", repo_key(repo))
}

/// `HGL_STATE/forge.restore_archive.<repo>`: tracks that `restore_from_dump` archived `repo`
/// (distinguishing restore fencing from an operator's explicit repository archive).
pub fn restore_archive_key(repo: &str) -> String {
    format!("forge.restore_archive.{}", repo_key(repo))
}

/// Read the durable numbering high-water mark for `repo` (0 if unset).
pub async fn read_max_number(bus: &Bus, repo: &str) -> Result<u64> {
    let key = max_number_key(repo);
    Ok(bus
        .state_get(&key)
        .await?
        .and_then(|e| e.value.trim().parse::<u64>().ok())
        .unwrap_or(0))
}

/// Monotonically raise `HGL_STATE/forge.max_number.<repo>` to at least `floor`.
pub async fn bump_max_number(bus: &Bus, repo: &str, floor: u64) -> Result<u64> {
    let key = max_number_key(repo);
    check_state_key(&key).map_err(|e| other(e.to_string()))?;
    for _ in 0..8 {
        match bus.state_get(&key).await? {
            Some(cur) => {
                let cur_n = cur.value.trim().parse::<u64>().unwrap_or(0);
                if cur_n >= floor {
                    return Ok(cur_n);
                }
                match bus
                    .state_update(&key, &floor.to_string(), cur.revision)
                    .await
                {
                    Ok(_) => return Ok(floor),
                    Err(BusError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            None => match bus.state_create(&key, &floor.to_string()).await {
                Ok(_) => return Ok(floor),
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            },
        }
    }
    Err(other(format!("conflict updating {key} to {floor}")))
}

/// Mark `repo` as awaiting reconciliation (nothing may land until cleared).
pub async fn set_reconcile_fence(bus: &Bus, repo: &str, reason: &str) -> Result<()> {
    bus.state_put(&reconcile_fence_key(repo), reason).await?;
    Ok(())
}

/// Arm `HGL_STATE/forge.reconcile.<repo>` across every configured repository before admitting
/// landers to a restored hub.
pub async fn arm_restore_fences(
    bus: &Bus,
    f: &hgl_ai_config::ForgeInstall,
    reason: &str,
) -> Result<()> {
    for repo in &f.repos {
        set_reconcile_fence(bus, repo, reason).await?;
    }
    Ok(())
}

/// Clear the reconcile fence once the pass finishes cleanly.
pub async fn clear_reconcile_fence(bus: &Bus, repo: &str) -> Result<()> {
    bus.state_del(&reconcile_fence_key(repo)).await?;
    Ok(())
}

/// Read the active reconcile fence for `repo`, if any.
pub async fn reconcile_fence(bus: &Bus, repo: &str) -> Result<Option<String>> {
    Ok(bus
        .state_get(&reconcile_fence_key(repo))
        .await?
        .map(|e| e.value))
}

/// Fail closed when `repo` has an active reconcile fence (or pre-reconcile restore marker on disk).
pub async fn assert_reconciled_at(
    sys: &dyn System,
    bus: &Bus,
    repo: &str,
    data_dir: Option<&Path>,
) -> Result<()> {
    if let Some(dir) = data_dir {
        let marker = restore_marker_path(dir, repo);
        if sys.exists(&marker) {
            return Err(other(format!(
                "landing refused for {repo}: restore marker {} is awaiting `forge reconcile`",
                marker.display()
            )));
        }
    }
    if let Some(why) = reconcile_fence(bus, repo).await? {
        return Err(other(format!(
            "landing refused for {repo}: reconcile pass has not finished ({why})"
        )));
    }
    Ok(())
}

/// Fail closed when `repo` has an active reconcile fence (FORGE-15: nothing lands before the pass ends).
pub async fn assert_reconciled(bus: &Bus, repo: &str) -> Result<()> {
    if let Some(why) = reconcile_fence(bus, repo).await? {
        return Err(other(format!(
            "landing refused for {repo}: reconcile pass has not finished ({why})"
        )));
    }
    Ok(())
}

/// Shared restore admission check on the forge: refuses any repository left archived by restore
/// until `forge reconcile` establishes the hub fence and unarchives it.
pub async fn check_forge_admission(
    http: &Client,
    owner: &str,
    repo: &str,
    token: &str,
) -> Result<()> {
    let repo_path = format!("/repos/{owner}/{repo}");
    let r = http
        .send(Req::get(&repo_path, token))
        .await
        .map_err(|e| other(format!("GET {repo_path}: {e}")))?;
    if !r.ok() {
        return Err(other(format!(
            "landing admission check GET {repo_path} answered {}",
            r.status
        )));
    }
    let archived = r
        .json()
        .and_then(|v| v["archived"].as_bool())
        .unwrap_or(false);
    if archived {
        return Err(other(format!(
            "landing refused for {repo}: restored repository is archived awaiting `forge reconcile`"
        )));
    }
    Ok(())
}

fn check_change_id(change: &str) -> Result<()> {
    if change.is_empty()
        || change.len() > 128
        || change.starts_with('/')
        || change.ends_with('/')
        || change.contains("..")
        || change.contains("//")
        || change.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        return Err(other(format!("invalid staging change id {change:?}")));
    }
    Ok(())
}

/// Full Git ref for staging `change` on the second host: `refs/landing/<change>`.
pub fn landing_ref(change: &str) -> Result<String> {
    check_change_id(change)?;
    Ok(format!("{LANDING_REF_PREFIX}{change}"))
}

/// Recovery branch name on the forge for an orphaned staged ref: `recovered/<change>`.
pub fn recovered_branch(change: &str) -> Result<String> {
    check_change_id(change)?;
    Ok(format!("{RECOVERED_BRANCH_PREFIX}{change}"))
}

/// Canonical `<change>` identifier for PR `#pr`.
pub fn pr_change_id(pr: u64) -> String {
    pr.to_string()
}

/// Extract a PR number from `<change>` when `<change>` is `<pr>` or `<pr>-...` / `<pr>/...`.
pub fn parse_pr_from_change(change: &str) -> Option<u64> {
    let digits_end = change
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(change.len());
    if digits_end == 0 {
        return None;
    }
    if let Some(next) = change[digits_end..].chars().next()
        && !matches!(next, '-' | '/')
    {
        return None;
    }
    change[..digits_end].parse().ok()
}

/// Build a `git` command in `work_dir` with optional `(user, token)` passed via environment
/// variables and credential helper (never in argv or `Cmd::Display`, PC-4).
pub(crate) fn git_cmd(work_dir: &Path, auth: Option<(&str, &str)>, args: &[&str]) -> Cmd {
    let mut cmd = Cmd::new("git")
        .cwd(work_dir)
        .args(args.iter().copied())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some((user, token)) = auth {
        cmd = cmd
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "credential.helper")
            .env("GIT_CONFIG_VALUE_0", "")
            .env("GIT_CONFIG_KEY_1", "credential.helper")
            .env(
                "GIT_CONFIG_VALUE_1",
                "!f() { test \"$1\" = get && printf 'username=%s\\npassword=%s\\n' \"$HGL_FORGE_USER\" \"$HGL_FORGE_TOKEN\"; }; f",
            )
            .env("HGL_FORGE_USER", user)
            .env("HGL_FORGE_TOKEN", token);
    }
    cmd
}

fn redact_token(text: &str, token: Option<&str>) -> String {
    match token {
        Some(t) if !t.is_empty() => text.replace(t, "[redacted]"),
        _ => text.to_string(),
    }
}

pub(crate) fn run_git(
    sys: &dyn System,
    work_dir: &Path,
    auth: Option<(&str, &str)>,
    args: &[&str],
) -> Result<String> {
    let cmd = git_cmd(work_dir, auth, args);
    let out = sys.run(&cmd).map_err(|e| Error::Command {
        cmd: cmd.to_string(),
        status: "not started".into(),
        detail: redact_token(&e.to_string(), auth.map(|(_, t)| t)),
    })?;
    if out.ok() {
        Ok(out.stdout)
    } else {
        Err(Error::Command {
            cmd: cmd.to_string(),
            status: out.status_text(),
            detail: redact_token(&out.detail(), auth.map(|(_, t)| t)),
        })
    }
}

pub(crate) fn query_git(
    sys: &dyn System,
    work_dir: &Path,
    auth: Option<(&str, &str)>,
    args: &[&str],
) -> Result<String> {
    let cmd = git_cmd(work_dir, auth, args);
    let out = sys.query(&cmd).map_err(|e| Error::Command {
        cmd: cmd.to_string(),
        status: "not started".into(),
        detail: redact_token(&e.to_string(), auth.map(|(_, t)| t)),
    })?;
    if out.ok() {
        Ok(out.stdout)
    } else {
        Err(Error::Command {
            cmd: cmd.to_string(),
            status: out.status_text(),
            detail: redact_token(&out.detail(), auth.map(|(_, t)| t)),
        })
    }
}

/// Step 1: Push the merge commit `merge_sha` to the second host as `refs/landing/<change>`.
pub fn push_staged_ref(
    sys: &dyn System,
    work_dir: &Path,
    mirror_url: &str,
    merge_sha: &str,
    change: &str,
) -> Result<()> {
    check_head(merge_sha).map_err(|e| other(e.to_string()))?;
    let r = landing_ref(change)?;
    let spec = format!("{merge_sha}:{r}");
    run_git(sys, work_dir, None, &["push", "--force", mirror_url, &spec])?;
    Ok(())
}

/// Step 2a: Move `main_branch` on the forge to `merge_sha`.
pub fn push_forge_main(
    sys: &dyn System,
    work_dir: &Path,
    forge_git_url: &str,
    auth: Option<(&str, &str)>,
    merge_sha: &str,
    main_branch: &str,
) -> Result<()> {
    check_head(merge_sha).map_err(|e| other(e.to_string()))?;
    let spec = format!("{merge_sha}:refs/heads/{main_branch}");
    run_git(sys, work_dir, auth, &["push", forge_git_url, &spec])?;
    Ok(())
}

/// Step 2b: Mark `pr` as landed in the forge database at `merge_sha` (using `manually-merged`).
/// Idempotent when `pr` is already closed and merged.
pub async fn mark_pr_landed(
    http: &Client,
    owner: &str,
    repo: &str,
    pr: u64,
    merge_sha: &str,
    lander_token: &str,
    admin_token: Option<&str>,
) -> Result<()> {
    check_head(merge_sha).map_err(|e| other(e.to_string()))?;
    let merge_path = format!("/repos/{owner}/{repo}/pulls/{pr}/merge");
    let body = json!({
        "Do": "manually-merged",
        "MergeCommitID": merge_sha,
    })
    .to_string();
    let r = http
        .send(Req::with("POST", &merge_path, lander_token, &body))
        .await
        .map_err(|e| other(format!("POST {merge_path}: {e}")))?;
    if r.ok() {
        return Ok(());
    }
    if r.status == 405
        && let Some(adm) = admin_token
    {
        let repo_path = format!("/repos/{owner}/{repo}");
        let patch = http
            .send(Req::with(
                "PATCH",
                &repo_path,
                adm,
                r#"{"allow_manual_merge":true}"#,
            ))
            .await
            .map_err(|e| other(format!("PATCH {repo_path}: {e}")))?;
        if !patch.ok() {
            return Err(other(format!(
                "PATCH {repo_path}: the forge answered {}",
                patch.status
            )));
        }
        let retry = http
            .send(Req::with("POST", &merge_path, lander_token, &body))
            .await
            .map_err(|e| other(format!("POST {merge_path}: {e}")))?;
        if retry.ok() {
            return Ok(());
        }
    }
    // Check if an earlier attempt already marked it merged (PC-10).
    let pr_path = format!("/repos/{owner}/{repo}/pulls/{pr}");
    if let Ok(cur) = http.send(Req::get(&pr_path, lander_token)).await
        && cur.ok()
        && let Some(v) = cur.json()
        && v["merged"].as_bool() == Some(true)
    {
        return Ok(());
    }
    Err(other(format!(
        "POST {merge_path}: the forge answered {}",
        r.status
    )))
}

/// Step 3: Move `main_branch` on the second host to `merge_sha`.
pub fn push_mirror_main(
    sys: &dyn System,
    work_dir: &Path,
    mirror_url: &str,
    merge_sha: &str,
    main_branch: &str,
) -> Result<()> {
    check_head(merge_sha).map_err(|e| other(e.to_string()))?;
    let spec = format!("{merge_sha}:refs/heads/{main_branch}");
    run_git(sys, work_dir, None, &["push", mirror_url, &spec])?;
    Ok(())
}

/// Step 5: Delete `refs/landing/<change>` on the second host (only after the change has landed or closed).
pub fn delete_staged_ref(
    sys: &dyn System,
    work_dir: &Path,
    mirror_url: &str,
    change: &str,
) -> Result<()> {
    let r = landing_ref(change)?;
    let spec = format!(":{r}");
    run_git(sys, work_dir, None, &["push", mirror_url, &spec])?;
    Ok(())
}

/// List all `refs/landing/<change>` refs currently on `mirror_url`, sorted as `(change, sha)`.
pub fn list_staged_refs(
    sys: &dyn System,
    work_dir: &Path,
    mirror_url: &str,
) -> Result<Vec<(String, String)>> {
    let out = query_git(
        sys,
        work_dir,
        None,
        &["ls-remote", mirror_url, "refs/landing/*"],
    )?;
    let mut items = Vec::new();
    for line in out.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(refname)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let Some(change) = refname.strip_prefix(LANDING_REF_PREFIX)
            && check_head(sha).is_ok()
        {
            items.push((change.to_string(), sha.to_string()));
        }
    }
    items.sort();
    Ok(items)
}

/// Parameters for [`stage_and_land`].
pub struct StageTarget<'a> {
    pub repo: &'a str,
    pub owner: &'a str,
    pub pr: u64,
    pub change: &'a str,
    pub main_branch: &'a str,
    pub forge_git_url: &'a str,
    pub lander_user: &'a str,
    pub lander_token: &'a str,
    pub admin_token: Option<&'a str>,
    pub mirror_url: &'a str,
    pub merge_sha: &'a str,
    pub work_dir: &'a Path,
    pub data_dir: Option<&'a Path>,
}

/// FORGE-15 landing order (called by slice 3c):
/// 1. Acquire `HGL_LOCKS/lock.land.<repo>` and check restore marker + `forge.reconcile.<repo>`.
/// 2. Confirm lease + fence right before each step:
///    - Record `forge.max_number.<repo>` >= `pr`.
///    - Push `merge_sha` to `mirror_url` as `refs/landing/<change>`.
///    - Push `merge_sha` to `forge_git_url` `refs/heads/<main_branch>` and mark PR landed.
///    - Push `merge_sha` to `mirror_url` `refs/heads/<main_branch>`.
///    - Run `acknowledge` (writes `landed.log` and sends `landed`).
///    - Delete `refs/landing/<change>` only after `acknowledge` succeeds.
pub async fn stage_and_land<F, Fut>(
    sys: &dyn System,
    bus: &Bus,
    http: &Client,
    t: &StageTarget<'_>,
    acknowledge: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let lease = ForgeLease::acquire(bus, t.repo, "forge-lander").await?;
    let guard = |step: &'static str| async {
        lease.confirm(step).await?;
        assert_reconciled_at(sys, bus, t.repo, t.data_dir).await?;
        check_forge_admission(http, t.owner, t.repo, t.lander_token).await
    };
    let res: Result<()> = async {
        guard("record max number").await?;
        bump_max_number(bus, t.repo, t.pr).await?;

        guard("push staged ref").await?;
        push_staged_ref(sys, t.work_dir, t.mirror_url, t.merge_sha, t.change)?;

        guard("push forge main").await?;
        push_forge_main(
            sys,
            t.work_dir,
            t.forge_git_url,
            Some((t.lander_user, t.lander_token)),
            t.merge_sha,
            t.main_branch,
        )?;

        guard("mark PR landed").await?;
        mark_pr_landed(
            http,
            t.owner,
            t.repo,
            t.pr,
            t.merge_sha,
            t.lander_token,
            t.admin_token,
        )
        .await?;

        guard("push mirror main").await?;
        push_mirror_main(sys, t.work_dir, t.mirror_url, t.merge_sha, t.main_branch)?;

        guard("acknowledge landing").await?;
        acknowledge().await?;

        guard("delete staged ref").await?;
        delete_staged_ref(sys, t.work_dir, t.mirror_url, t.change)?;
        Ok(())
    }
    .await;
    lease.release().await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::api::testutil::{api_path, reply, scripted, token};
    use crate::sys::Output;
    use crate::sys::fake::Fake;
    use hgl_ai_forge::http::Method;

    #[test]
    fn landing_ref_and_change_pr_parsing() {
        assert_eq!(landing_ref("42").unwrap(), "refs/landing/42");
        assert_eq!(recovered_branch("42").unwrap(), "recovered/42");
        assert!(landing_ref("").is_err());
        assert!(landing_ref("../x").is_err());
        assert!(landing_ref("42 bad").is_err());
        assert_eq!(parse_pr_from_change("42"), Some(42));
        assert_eq!(parse_pr_from_change("42-abcd1234"), Some(42));
        assert_eq!(parse_pr_from_change("42/head"), Some(42));
        assert_eq!(parse_pr_from_change("abc"), None);
        assert_eq!(parse_pr_from_change("42x"), None);
    }

    #[test]
    fn git_errors_never_leak_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let secret = "topsecret999";
        sys.on(move |_| Output::failure(128, format!("auth failed for {secret}")));
        let err = push_forge_main(
            &sys,
            dir.path(),
            "https://forge.example/fleet/one.git",
            Some(("lander", secret)),
            &"a".repeat(40),
            "main",
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains(secret), "{err}");
    }

    #[tokio::test]
    async fn mark_pr_landed_enables_manual_merge_on_405_and_is_idempotent() {
        let attempts = std::sync::Mutex::new(0u32);
        let (http, _) = scripted(move |r| match (r.method, api_path(r.url)) {
            (Method::Post, Some(p)) if p.ends_with("/pulls/7/merge") => {
                let mut n = attempts.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    reply(405, r#"{"message":"not allowed"}"#)
                } else {
                    reply(200, "")
                }
            }
            (Method::Patch, Some("/repos/fleet/one")) => {
                assert_eq!(token(r.authorization), Some("admtok"));
                reply(200, "{}")
            }
            other => panic!("unexpected {:?} {r:?}", other.0),
        });
        mark_pr_landed(
            &http,
            "fleet",
            "one",
            7,
            &"b".repeat(40),
            "landtok",
            Some("admtok"),
        )
        .await
        .unwrap();
    }
}
