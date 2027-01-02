//! Task branch claim (`doc.forge.branch.v1`) and wrong-branch Ready repair
//! (`cmd.roles.turn.v5` `request.mend`, hgl-ai#8803).
use crate::{
    Result, TaskFile, TreeError, Trees, check_head,
    distil::document,
    job::{Job, build_id, flow, id, matches},
    soft_limit::Control,
    work::{LOCK_WAIT, WorkLock, args, merge_heads, operation, read_work, write_work},
};
use anyhow::{Context as _, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

/// A branch name that the forge adaptor and tree commands accept, and never `main`.
// new-copy: exception: independent unit without kit change; matches forge branch_ok
pub fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && branch != "main"
        && !branch.starts_with('-')
        && !branch.starts_with("refs/")
        && !branch.contains("..")
        && !branch.ends_with('.')
        && branch.len() <= 255
        && branch.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.ends_with(".lock")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// `doc.forge.branch.v1`: the forge adaptor's claimed branch for one task and life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchDoc {
    pub repo: String,
    pub issue: u64,
    pub branch: String,
    pub pr: Option<u64>,
    pub life: u64,
}

impl BranchDoc {
    /// Validate a `doc.forge.branch.v1` document against the task's repository, issue and life.
    pub fn parse_for(
        value: &Value,
        repo: &str,
        issue: u64,
        life: Option<u64>,
    ) -> anyhow::Result<Self> {
        let obj = value
            .as_object()
            .context("doc.forge.branch is not an object")?;
        let doc_repo = obj
            .get("repo")
            .and_then(Value::as_str)
            .context("doc.forge.branch missing repo")?;
        let doc_issue = obj
            .get("issue")
            .and_then(Value::as_u64)
            .context("doc.forge.branch missing issue")?;
        let doc_branch = obj
            .get("branch")
            .and_then(Value::as_str)
            .context("doc.forge.branch missing branch")?;
        let doc_life = obj
            .get("life")
            .and_then(Value::as_u64)
            .context("doc.forge.branch missing life")?;
        let doc_pr = match obj.get("pr") {
            None => None,
            Some(v) => {
                let n = v
                    .as_u64()
                    .filter(|&n| n > 0 && n != issue)
                    .context("doc.forge.branch has invalid pr")?;
                Some(n)
            }
        };
        ensure!(
            doc_repo == repo && doc_issue == issue,
            "doc.forge.branch names {doc_repo}#{doc_issue}, not {repo}#{issue}"
        );
        let want_life = life.unwrap_or(0);
        ensure!(
            doc_life == want_life,
            "doc.forge.branch is of life {doc_life}, not {want_life}"
        );
        ensure!(
            branch_ok(doc_branch),
            "doc.forge.branch names an invalid branch"
        );
        Ok(Self {
            repo: doc_repo.to_owned(),
            issue: doc_issue,
            branch: doc_branch.to_owned(),
            pr: doc_pr,
            life: doc_life,
        })
    }
}

/// Read `doc.forge.branch.<repo>.<issue>` through the bridge relay.
/// A missing document, mismatched life or older bridge refusing `doc.forge.*` returns `None`.
pub(crate) async fn read_claimed(j: &Job, control: &mut Control<'_>) -> Option<BranchDoc> {
    let bridge = control.bridge.clone()?;
    let token = match hgl_ai_kit::hub::key_token(j.repo()) {
        Ok(token) => token,
        Err(e) => {
            tracing::warn!("cannot encode repository for doc.forge.branch: {e}");
            return None;
        }
    };
    let key = format!("doc.forge.branch.{token}.{}", j.issue());
    let value = match control.step(document(&bridge, &key)).await {
        Ok(Value::Null) => return None,
        Ok(value) => value,
        Err(e) => {
            tracing::warn!("could not read {key}: {e}");
            return None;
        }
    };
    match BranchDoc::parse_for(&value, j.repo(), j.issue(), j.life) {
        Ok(doc) => Some(doc),
        Err(e) => {
            tracing::warn!("ignoring {key}: {e}");
            None
        }
    }
}

/// Raw `request.mend` deserialized during `Job::parse` (schema-level presence of all three fields).
#[derive(Debug, Clone, Deserialize)]
pub struct Request {
    pub ready: Value,
    pub refusal: Value,
    pub branch: Value,
}

impl Request {
    /// Enforce the JSON schema of `request.mend` (`cmd.roles.turn.v5`, `evt.roles.ready.v1`,
    /// `evt.forge.refused.v1`, `doc.forge.branch.v1`) during `Job::parse` (exit 1 on mismatch).
    pub fn check_schema(&self) -> anyhow::Result<()> {
        check_ready_schema(&self.ready)?;
        check_refusal_schema(&self.refusal)?;
        check_branch_schema(&self.branch)?;
        Ok(())
    }
}

fn check_ready_schema(ready: &Value) -> anyhow::Result<()> {
    let obj = ready.as_object().context("mend.ready must be an object")?;
    ensure!(
        obj.get("env").is_some_and(Value::is_object),
        "mend.ready.env must be an object"
    );
    let body = obj
        .get("body")
        .and_then(Value::as_object)
        .context("mend.ready.body must be an object")?;
    ensure!(
        body.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "mend.ready.body.text must be a non-empty string"
    );
    if let Some(headline) = body.get("headline") {
        ensure!(
            headline.as_str().is_some_and(|s| {
                !s.is_empty() && s.chars().count() <= 160 && !s.contains(['\n', '\r'])
            }),
            "mend.ready.body.headline is invalid"
        );
    }
    if let Some(branch) = body.get("branch") {
        ensure!(
            branch.as_str().is_some_and(|s| !s.is_empty()),
            "mend.ready.body.branch must be a non-empty string"
        );
    }
    if let Some(over) = body.get("override") {
        ensure!(
            over.as_str().is_some_and(id),
            "mend.ready.body.override is invalid"
        );
    }
    if let Some(tested) = body.get("tested") {
        let tested = tested
            .as_object()
            .context("mend.ready.body.tested must be an object")?;
        ensure!(
            tested
                .get("run")
                .and_then(Value::as_str)
                .is_some_and(build_id)
                && tested
                    .get("build")
                    .and_then(Value::as_str)
                    .is_some_and(build_id),
            "mend.ready.body.tested must hold valid run and build ids"
        );
    }
    if let Some(rule) = body.get("rule") {
        ensure!(flow(rule), "mend.ready.body.rule is invalid");
    }
    if let Some(authors) = body.get("ready_authors") {
        let authors = authors
            .as_object()
            .context("mend.ready.body.ready_authors must be an object")?;
        let task = authors
            .get("task")
            .and_then(Value::as_object)
            .context("mend.ready.body.ready_authors.task must be an object")?;
        ensure!(
            task.get("repo")
                .and_then(Value::as_str)
                .is_some_and(|r| matches(r, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$"))
                && task
                    .get("issue")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n >= 1)
                && authors
                    .get("families")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().all(|f| {
                        f.as_str()
                            .is_some_and(|s| matches(s, r"^[a-z][a-z0-9-]{0,22}$"))
                    })),
            "mend.ready.body.ready_authors is invalid"
        );
    }
    Ok(())
}

fn check_refusal_schema(refusal: &Value) -> anyhow::Result<()> {
    let obj = refusal
        .as_object()
        .context("mend.refusal must be an object")?;
    ensure!(
        obj.get("env").is_some_and(Value::is_object),
        "mend.refusal.env must be an object"
    );
    let body = obj
        .get("body")
        .and_then(Value::as_object)
        .context("mend.refusal.body must be an object")?;
    ensure!(
        body.get("ready").and_then(Value::as_str).is_some_and(id),
        "mend.refusal.body.ready is invalid"
    );
    ensure!(
        matches!(
            body.get("cause").and_then(Value::as_str),
            Some(
                "not-served"
                    | "unbound"
                    | "no-scope"
                    | "outside"
                    | "branch"
                    | "moved"
                    | "comparison"
                    | "closed"
                    | "forge"
            )
        ),
        "mend.refusal.body.cause is invalid"
    );
    if let Some(branch) = body.get("expected_branch") {
        ensure!(
            branch
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 255),
            "mend.refusal.body.expected_branch is invalid"
        );
    }
    ensure!(
        matches!(
            body.get("to").and_then(Value::as_str),
            Some("worker" | "operator")
        ),
        "mend.refusal.body.to is invalid"
    );
    ensure!(
        body.get("line").and_then(Value::as_str).is_some_and(|s| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| matches!(c, '\u{00}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
        }),
        "mend.refusal.body.line is invalid"
    );
    if let Some(paths) = body.get("paths") {
        ensure!(
            paths
                .as_array()
                .is_some_and(|a| a.iter().all(|p| p.as_str().is_some_and(|s| !s.is_empty()))),
            "mend.refusal.body.paths is invalid"
        );
    }
    Ok(())
}

fn check_branch_schema(branch: &Value) -> anyhow::Result<()> {
    let obj = branch
        .as_object()
        .context("mend.branch must be an object")?;
    ensure!(
        obj.get("repo")
            .and_then(Value::as_str)
            .is_some_and(|r| matches(r, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$")),
        "mend.branch.repo is invalid"
    );
    ensure!(
        obj.get("issue")
            .and_then(Value::as_u64)
            .is_some_and(|n| n >= 1),
        "mend.branch.issue must be a positive integer"
    );
    ensure!(
        obj.get("branch")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 255),
        "mend.branch.branch is invalid"
    );
    if let Some(pr) = obj.get("pr") {
        ensure!(
            pr.as_u64().is_some_and(|n| n >= 1),
            "mend.branch.pr must be a positive integer"
        );
    }
    ensure!(
        obj.get("life").and_then(Value::as_u64).is_some(),
        "mend.branch.life must be a non-negative integer"
    );
    Ok(())
}

/// Validated `cmd.roles.turn.v5` `request.mend`, checked before any mutation.
#[derive(Debug, Clone)]
pub struct Checked {
    pub refusal_id: String,
    pub ready_head: String,
    pub expected_branch: String,
    pub ready_body: Value,
    pub ready_about: Value,
}

fn optional_pr(about: &Value, issue: u64, what: &str) -> anyhow::Result<Option<u64>> {
    match about.get("pr") {
        None => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|&n| n > 0 && n != issue)
                .with_context(|| format!("{what} has invalid pr"))?;
            Ok(Some(n))
        }
    }
}

impl Checked {
    /// Enforce every reader check of `cmd.roles.turn.v5` `request.mend` before touching any tree.
    pub fn validate(j: &Job, raw: &Request) -> anyhow::Result<Self> {
        ensure!(
            j.role == "implementor"
                && j.seat["kind"] == "worker"
                && j.seat["role"] == "impl"
                && j.target["kind"] == "tree"
                && j.target.get("review").is_none_or(|r| r == false)
                && j.target.get("tree").is_none()
                && j.notes.is_none()
                && j.ready.is_none()
                && j.owed.is_none(),
            "mend requires an implementor task tree without notes, override or owed"
        );
        let ready_env = raw
            .ready
            .get("env")
            .and_then(Value::as_object)
            .context("mend.ready missing env")?;
        let ready_body = raw
            .ready
            .get("body")
            .filter(|v| v.is_object())
            .context("mend.ready missing body")?;
        ensure!(
            ready_env.get("kind").and_then(Value::as_str) == Some("evt.roles.ready")
                && ready_env.get("v").and_then(Value::as_u64) == Some(1),
            "mend.ready must be evt.roles.ready v1"
        );
        let ready_id = ready_env
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| id(s))
            .context("mend.ready missing valid env.id")?;
        let ready_about = ready_env
            .get("about")
            .filter(|v| v.is_object())
            .context("mend.ready missing env.about")?;
        ensure!(
            ready_about["repo"].as_str() == Some(j.repo())
                && ready_about["issue"].as_u64() == Some(j.issue()),
            "mend.ready names another task"
        );
        let ready_head = ready_about["head"]
            .as_str()
            .context("mend.ready missing env.about.head")?;
        check_head(ready_head).context("mend.ready has invalid env.about.head")?;
        let ready_pr = optional_pr(ready_about, j.issue(), "mend.ready.env.about")?;
        ensure!(
            ready_body.get("ready_authors").is_none(),
            "mend.ready.body carries v2-only ready_authors"
        );
        ensure!(
            ready_body["text"].as_str().is_some_and(|s| !s.is_empty()),
            "mend.ready.body missing non-empty text"
        );
        let ready_branch = ready_body["branch"]
            .as_str()
            .filter(|b| !b.is_empty() && b.len() <= 255)
            .context("mend.ready.body missing branch")?;

        let refusal_env = raw
            .refusal
            .get("env")
            .and_then(Value::as_object)
            .context("mend.refusal missing env")?;
        let refusal_body = raw
            .refusal
            .get("body")
            .filter(|v| v.is_object())
            .context("mend.refusal missing body")?;
        ensure!(
            refusal_env.get("kind").and_then(Value::as_str) == Some("evt.forge.refused")
                && refusal_env.get("v").and_then(Value::as_u64) == Some(1),
            "mend.refusal must be evt.forge.refused v1"
        );
        let refusal_id = refusal_env
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| id(s))
            .context("mend.refusal missing valid env.id")?;
        let refusal_about = refusal_env
            .get("about")
            .filter(|v| v.is_object())
            .context("mend.refusal missing env.about")?;
        ensure!(
            refusal_about["repo"].as_str() == Some(j.repo())
                && refusal_about["issue"].as_u64() == Some(j.issue()),
            "mend.refusal names another task"
        );
        if let Some(head) = refusal_about.get("head") {
            ensure!(
                head.as_str() == Some(ready_head),
                "mend.refusal head does not match mend.ready head"
            );
        }
        let refusal_pr = optional_pr(refusal_about, j.issue(), "mend.refusal.env.about")?;
        ensure!(
            refusal_body["ready"].as_str() == Some(ready_id),
            "mend.refusal.body.ready does not match mend.ready.env.id"
        );
        ensure!(
            refusal_body["cause"].as_str() == Some("branch")
                && refusal_body["to"].as_str() == Some("worker"),
            "mend.refusal must have cause `branch` and to `worker`"
        );
        let expected_branch = refusal_body["expected_branch"]
            .as_str()
            .filter(|b| branch_ok(b))
            .context("mend.refusal missing valid expected_branch")?;

        let branch = BranchDoc::parse_for(&raw.branch, j.repo(), j.issue(), j.life)?;
        ensure!(
            branch.branch == expected_branch,
            "mend.refusal.body.expected_branch does not match mend.branch.branch"
        );
        ensure!(
            ready_branch != expected_branch,
            "mend.ready.body.branch already equals claimed branch {expected_branch}"
        );
        for pair in [
            (ready_pr, refusal_pr),
            (ready_pr, branch.pr),
            (refusal_pr, branch.pr),
        ] {
            if let (Some(a), Some(b)) = pair {
                ensure!(a == b, "mend pull requests disagree: #{a} vs #{b}");
            }
        }
        Ok(Self {
            refusal_id: refusal_id.to_owned(),
            ready_head: ready_head.to_owned(),
            expected_branch: expected_branch.to_owned(),
            ready_body: ready_body.clone(),
            ready_about: ready_about.clone(),
        })
    }

    /// Build the replacement `evt.roles.ready` draft preserving every field except `body.branch`.
    pub fn ready_message(&self) -> Value {
        let mut body = self.ready_body.clone();
        body["branch"] = json!(self.expected_branch);
        json!({
            "kind": "evt.roles.ready",
            "body": body,
            "about": self.ready_about,
        })
    }
}

/// Outcome of the local Git + origin push/switch part of mending a checkout to a claimed branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Origin holds the work head on the claimed branch and the clean checkout is switched to it.
    Mended,
    /// Uncommitted changes or a Git operation in progress: nothing pushed or switched.
    Dirty(String),
    /// Checkout HEAD differs from the expected Ready head: nothing pushed or switched.
    WrongHead { actual: String, expected: String },
    /// Work head does not contain the remote claimed branch head: nothing pushed or switched.
    NotContaining {
        head: String,
        remote_head: String,
        branch: String,
    },
    /// Origin lookup or push failed / remained uncertain: nothing switched.
    PushFailed(String),
    /// Push succeeded, but switching the local branch failed.
    SwitchFailed(String),
}

impl Outcome {
    pub(crate) fn not_containing_reason(head: &str, branch: &str, remote_head: &str) -> String {
        format!(
            "the work head {head} does not contain claimed branch {branch} at head {remote_head}; no further turn starts"
        )
    }
}

impl Trees {
    /// Verify cleanliness (and optional exact HEAD), check containment of `target_branch` on
    /// origin, push `HEAD` to `refs/heads/{target_branch}` if needed, and switch the clean
    /// checkout to `target_branch`. Registration with `tree set-branch` follows once `WorkLock`
    /// is released.
    pub(crate) async fn mend_git(
        &self,
        dir: &Path,
        file: &TaskFile,
        expected_head: Option<&str>,
        target_branch: &str,
    ) -> Result<Outcome> {
        if !branch_ok(target_branch) {
            return Err(TreeError::Invalid(format!(
                "invalid target branch {target_branch}"
            )));
        }
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let src = self.checkout.clone();
        let Some(git_dir) = self.git.checkout_git_dir(&src)? else {
            return Err(TreeError::Invalid("the tree has no checkout".into()));
        };
        if let Some(op) = operation(&git_dir) {
            return Ok(Outcome::Dirty(format!(
                "a {op} is in progress; nothing was switched or pushed"
            )));
        }
        if merge_heads(&git_dir)?.is_some() {
            return Ok(Outcome::Dirty(
                "a merge is in progress; nothing was switched or pushed".into(),
            ));
        }
        let changed = self.raw_changed(&src)?;
        if !changed.is_empty() {
            let count = crate::nul_paths(&changed).count();
            return Ok(Outcome::Dirty(format!(
                "the checkout has {count} uncommitted change(s); nothing was switched or pushed"
            )));
        }
        let actual = self.rev(&src, "HEAD")?;
        check_head(&actual)?;
        if let Some(expected) = expected_head
            && actual != expected
        {
            return Ok(Outcome::WrongHead {
                actual,
                expected: expected.to_owned(),
            });
        }
        let remote = match self.origin_head(file, target_branch).await {
            Ok(remote) => remote,
            Err(e) => {
                return Ok(Outcome::PushFailed(format!(
                    "could not read claimed branch {target_branch} on origin: {}",
                    self.diagnostic(&e.to_string())
                )));
            }
        };
        if let Some(remote_head) = &remote
            && !self.holds(&src, &actual, remote_head)?
        {
            return Ok(Outcome::NotContaining {
                head: actual,
                remote_head: remote_head.clone(),
                branch: target_branch.to_owned(),
            });
        }
        if remote.as_deref() != Some(actual.as_str()) {
            let mut push = args(&["push", "--porcelain", "--no-verify", "origin"]);
            push.push(format!("{actual}:refs/heads/{target_branch}"));
            let out = match self.git.remote_output(&src, &push).await {
                Ok(out) => out,
                Err(e) => {
                    return Ok(Outcome::PushFailed(format!(
                        "push to claimed branch {target_branch} did not complete: {}",
                        self.diagnostic(&e.to_string())
                    )));
                }
            };
            if !out.ok {
                let now = self.origin_head(file, target_branch).await.ok().flatten();
                if now.as_deref() != Some(actual.as_str()) {
                    let why = out
                        .stdout
                        .lines()
                        .find(|l| l.starts_with('!'))
                        .or_else(|| out.stderr.lines().find(|l| !l.trim().is_empty()))
                        .unwrap_or("no message");
                    return Ok(Outcome::PushFailed(format!(
                        "push to claimed branch {target_branch} failed: {}",
                        self.diagnostic(why)
                    )));
                }
            }
        }
        let on = self.git.output(&src, ["symbolic-ref", "--quiet", "HEAD"])?;
        let current = on.stdout.trim().strip_prefix("refs/heads/");
        if current != Some(target_branch) {
            let local_ref = format!("refs/heads/{target_branch}^{{commit}}");
            let existing = self
                .git
                .output(&src, ["rev-parse", "--verify", "--quiet", &local_ref])?;
            if existing.ok {
                let local_tip = existing.stdout.trim();
                if check_head(local_tip).is_ok() && !self.holds(&src, &actual, local_tip)? {
                    return Ok(Outcome::SwitchFailed(format!(
                        "local branch {target_branch} at {local_tip} is not contained in {actual}"
                    )));
                }
            }
            let switched = self.git.output(
                &src,
                args(&["switch", "--no-guess", "-C", target_branch, &actual]),
            )?;
            if !switched.ok {
                let why = switched
                    .stderr
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("git switch failed");
                return Ok(Outcome::SwitchFailed(format!(
                    "could not switch clean checkout to {target_branch}: {}",
                    self.diagnostic(why)
                )));
            }
            let now_on = self.git.output(&src, ["symbolic-ref", "--quiet", "HEAD"])?;
            let now_branch = now_on.stdout.trim().strip_prefix("refs/heads/");
            let now_head = self.rev(&src, "HEAD")?;
            if now_branch != Some(target_branch) || now_head != actual {
                return Ok(Outcome::SwitchFailed(format!(
                    "checkout stood at {now_head} on {:?} after switching to {target_branch}",
                    now_branch
                )));
            }
        }
        Ok(Outcome::Mended)
    }

    /// Update `work.json` and clear any stale owed pin on the previous local branch after
    /// `tree set-branch` has registered `target_branch`.
    pub(crate) fn finish_mend_work(
        &self,
        dir: &Path,
        old_local: Option<&str>,
        target_branch: &str,
        head: &str,
    ) -> Result<()> {
        let _lock = WorkLock::take(dir, LOCK_WAIT)?;
        let mut rec = read_work(dir)?;
        rec.branch = Some(target_branch.to_owned());
        rec.pushed = Some(head.to_owned());
        rec.pending = None;
        rec.held = None;
        rec.held_at = None;
        write_work(dir, &rec)?;
        if let Some(old) = old_local.filter(|old| *old != target_branch) {
            let _ = self.keep(&self.checkout, old, None);
        }
        let _ = self.keep(&self.checkout, target_branch, None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{Job, contract};

    fn v5_example(kind: &str, name: &str) -> Value {
        contract(&format!(
            "roles/cmd.roles.turn.v5.examples/{kind}/{name}.json"
        ))["request"]
            .take()
    }

    #[test]
    fn branch_doc_validates_examples_and_rejects_mismatches() {
        let before = contract("forge/doc.forge.branch.v1.examples/ok/before-pull-request.json");
        let parsed = BranchDoc::parse_for(&before, "team_demo", 7, None).unwrap();
        assert_eq!(parsed.branch, "v3/q7-first");
        assert_eq!(parsed.pr, None);
        assert_eq!(parsed.life, 0);

        let with_pr = contract("forge/doc.forge.branch.v1.examples/ok/with-pull-request.json");
        let parsed = BranchDoc::parse_for(&with_pr, "demo", 12, Some(120345)).unwrap();
        assert_eq!(parsed.branch, "v3/q12-task");
        assert_eq!(parsed.pr, Some(40));
        assert_eq!(parsed.life, 120345);

        // Life, repo and issue mismatches are refused.
        assert!(BranchDoc::parse_for(&with_pr, "demo", 12, None).is_err());
        assert!(BranchDoc::parse_for(&with_pr, "demo", 12, Some(999)).is_err());
        assert!(BranchDoc::parse_for(&with_pr, "other", 12, Some(120345)).is_err());
        assert!(BranchDoc::parse_for(&with_pr, "demo", 13, Some(120345)).is_err());

        // Main branch and pr == issue are refused.
        let mut main = with_pr.clone();
        main["branch"] = json!("main");
        assert!(BranchDoc::parse_for(&main, "demo", 12, Some(120345)).is_err());
        let mut own_pr = with_pr.clone();
        own_pr["pr"] = json!(12);
        assert!(BranchDoc::parse_for(&own_pr, "demo", 12, Some(120345)).is_err());
        let mut null_pr = with_pr;
        null_pr["pr"] = Value::Null;
        assert!(BranchDoc::parse_for(&null_pr, "demo", 12, Some(120345)).is_err());

        for bad in ["negative-life", "pull-request-zero", "without-branch"] {
            let v = contract(&format!(
                "forge/doc.forge.branch.v1.examples/bad/{bad}.json"
            ));
            assert!(BranchDoc::parse_for(&v, "demo", 12, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn mend_validation_enforces_every_reader_check_and_rewrites_only_branch() {
        for name in [
            "mend-wrong-branch-ready",
            "mend-work-does-not-contain-branch",
        ] {
            let v = v5_example("ok", name);
            let j = Job::parse(&v).unwrap();
            let checked = Checked::validate(&j, j.mend.as_ref().unwrap()).unwrap();
            assert_eq!(checked.expected_branch, "v3/q12-task");
            assert_eq!(checked.refusal_id, "refused-8865-7c1e");
            let msg = checked.ready_message();
            assert_eq!(msg["kind"], "evt.roles.ready");
            assert_eq!(msg["body"]["branch"], "v3/q12-task");
            assert_eq!(msg["body"]["tested"], v["mend"]["ready"]["body"]["tested"]);
            assert_eq!(msg["body"]["text"], v["mend"]["ready"]["body"]["text"]);
            assert_eq!(msg["about"], v["mend"]["ready"]["env"]["about"]);
        }

        let base = v5_example("ok", "mend-wrong-branch-ready");
        let mutations: &[(&str, Value)] = &[
            ("/mend/ready/env/kind", json!("evt.roles.done")),
            ("/mend/ready/env/v", json!(2)),
            ("/mend/refusal/env/kind", json!("evt.forge.pr")),
            ("/mend/refusal/env/v", json!(2)),
            ("/mend/refusal/body/ready", json!("other-ready")),
            ("/mend/refusal/body/cause", json!("moved")),
            ("/mend/refusal/body/to", json!("operator")),
            ("/mend/refusal/body/expected_branch", json!("main")),
            ("/mend/refusal/body/expected_branch", json!("other-branch")),
            ("/mend/ready/body/branch", json!("v3/q12-task")),
            ("/mend/ready/env/about/repo", json!("other")),
            ("/mend/refusal/env/about/issue", json!(99)),
            ("/mend/refusal/env/about/head", json!("0".repeat(40))),
            ("/mend/refusal/env/about/pr", json!(41)),
            ("/mend/branch/pr", json!(41)),
            ("/mend/branch/life", json!(0)),
        ];
        for (ptr, val) in mutations {
            let mut bad = base.clone();
            *bad.pointer_mut(ptr).unwrap() = val.clone();
            let j = Job::parse(&bad).unwrap();
            assert!(
                Checked::validate(&j, j.mend.as_ref().unwrap()).is_err(),
                "{ptr} = {val}"
            );
        }

        let mut missing_head = base.clone();
        missing_head["mend"]["ready"]["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("head");
        let j = Job::parse(&missing_head).unwrap();
        assert!(Checked::validate(&j, j.mend.as_ref().unwrap()).is_err());

        // v2-only ready_authors is schema-valid on evt.roles.ready.v1 but refused by the reader.
        let mut with_v2_authors = base.clone();
        with_v2_authors["mend"]["ready"]["body"]["ready_authors"] =
            json!({"task": {"repo": "demo", "issue": 12}, "families": ["claude"]});
        let j = Job::parse(&with_v2_authors).unwrap();
        assert!(Checked::validate(&j, j.mend.as_ref().unwrap()).is_err());

        // Reader-bad contract examples parse as schema-valid and fail Checked::validate (prep-failed).
        let life_mismatch = contract(
            "roles/cmd.roles.turn.v5.examples/reader-bad/branch-life-mismatch.json",
        )["request"]
            .take();
        let j = Job::parse(&life_mismatch).unwrap();
        assert!(Checked::validate(&j, j.mend.as_ref().unwrap()).is_err());

        let expected_main = contract(
            "forge/evt.forge.refused.v1.examples/reader-bad/expected-branch-for-main.json",
        );
        let mut main_refusal = base.clone();
        main_refusal["mend"]["refusal"] = expected_main;
        let j = Job::parse(&main_refusal).unwrap();
        assert!(Checked::validate(&j, j.mend.as_ref().unwrap()).is_err());

        // Schema-invalid mend payloads fail Job::parse (exit 1) rather than reaching prep-failed.
        let schema_bad: &[(&str, Value)] = &[
            ("/mend/ready/body/text", json!("")),
            ("/mend/ready/body/headline", json!("line1\nline2")),
            ("/mend/ready/body/headline", json!("x".repeat(161))),
            ("/mend/ready/body/tested/run", json!("bad-run")),
            ("/mend/ready/body/rule/rev", json!(-1)),
            ("/mend/ready/body/branch", json!("")),
            ("/mend/refusal/body/line", json!("")),
            ("/mend/refusal/body/line", json!("bad\nline")),
            ("/mend/refusal/body/cause", json!("unknown-cause")),
            ("/mend/refusal/body/to", json!("controller")),
            ("/mend/branch/issue", json!(0)),
            ("/mend/branch/life", json!(-1)),
            ("/mend/branch/pr", json!(0)),
            ("/mend/branch/branch", json!("")),
        ];
        for (ptr, val) in schema_bad {
            let mut bad = base.clone();
            *bad.pointer_mut(ptr).unwrap() = val.clone();
            assert!(
                Job::parse(&bad).is_err(),
                "expected Job::parse error for {ptr} = {val}"
            );
        }
        for bad_name in ["negative-life", "pull-request-zero", "without-branch"] {
            let mut bad = base.clone();
            bad["mend"]["branch"] = contract(&format!(
                "forge/doc.forge.branch.v1.examples/bad/{bad_name}.json"
            ));
            assert!(
                Job::parse(&bad).is_err(),
                "expected Job::parse error for branch/{bad_name}"
            );
        }
    }

    #[tokio::test]
    async fn mend_git_pushes_and_switches_when_clean_and_work_contains_claimed_branch() {
        let f = crate::scripted::fixture();
        let work = "b".repeat(40);
        let remote = "a".repeat(40);
        f.script.expect(&[
            ("status --porcelain=v1 -z", 0, ""),
            ("rev-parse --verify HEAD^{commit}", 0, &format!("{work}\n")),
            (
                "ls-remote origin refs/heads/v3/q12-task",
                0,
                &format!("{remote}\trefs/heads/v3/q12-task\n"),
            ),
            ("fetch --quiet origin +refs/heads/v3/q12-task", 0, ""),
            (&format!("merge-base --is-ancestor {remote} {work}"), 0, ""),
            (
                &format!("push --porcelain --no-verify origin {work}:refs/heads/v3/q12-task"),
                0,
                "",
            ),
            ("symbolic-ref --quiet HEAD", 0, "refs/heads/topic\n"),
            (
                "rev-parse --verify --quiet refs/heads/v3/q12-task^{commit}",
                1,
                "",
            ),
            (&format!("switch --no-guess -C v3/q12-task {work}"), 0, ""),
            ("symbolic-ref --quiet HEAD", 0, "refs/heads/v3/q12-task\n"),
            ("rev-parse --verify HEAD^{commit}", 0, &format!("{work}\n")),
        ]);
        let out = f
            .trees
            .mend_git(&f.dir, &f.file, Some(&work), "v3/q12-task")
            .await
            .unwrap();
        assert_eq!(out, Outcome::Mended);
        f.script.done();
    }

    #[tokio::test]
    async fn mend_git_refuses_when_work_does_not_contain_claimed_branch() {
        let f = crate::scripted::fixture();
        let work = "b".repeat(40);
        let remote = "c".repeat(40);
        f.script.expect(&[
            ("status --porcelain=v1 -z", 0, ""),
            ("rev-parse --verify HEAD^{commit}", 0, &format!("{work}\n")),
            (
                "ls-remote origin refs/heads/v3/q12-task",
                0,
                &format!("{remote}\trefs/heads/v3/q12-task\n"),
            ),
            ("fetch --quiet origin +refs/heads/v3/q12-task", 0, ""),
            (&format!("merge-base --is-ancestor {remote} {work}"), 1, ""),
        ]);
        let out = f
            .trees
            .mend_git(&f.dir, &f.file, Some(&work), "v3/q12-task")
            .await
            .unwrap();
        assert_eq!(
            out,
            Outcome::NotContaining {
                head: work,
                remote_head: remote,
                branch: "v3/q12-task".into(),
            }
        );
        f.script.done();
    }

    #[tokio::test]
    async fn mend_git_refuses_dirty_checkout_and_wrong_head_without_switching() {
        let f = crate::scripted::fixture();
        f.script
            .expect(&[("status --porcelain=v1 -z", 0, " M src/lib.rs\0")]);
        let out = f
            .trees
            .mend_git(&f.dir, &f.file, Some(&"b".repeat(40)), "v3/q12-task")
            .await
            .unwrap();
        assert!(matches!(out, Outcome::Dirty(_)), "{out:?}");
        f.script.done();

        let actual = "d".repeat(40);
        let expected = "e".repeat(40);
        f.script.expect(&[
            ("status --porcelain=v1 -z", 0, ""),
            (
                "rev-parse --verify HEAD^{commit}",
                0,
                &format!("{actual}\n"),
            ),
        ]);
        let out = f
            .trees
            .mend_git(&f.dir, &f.file, Some(&expected), "v3/q12-task")
            .await
            .unwrap();
        assert_eq!(out, Outcome::WrongHead { actual, expected });
        f.script.done();
    }
}
