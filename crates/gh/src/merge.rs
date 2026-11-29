//! Merging a pull request at its exact head, through the one path that serves every pull
//! request (#21): `PUT pulls/N/merge-async` with the head's `sha`, a merge commit, a direct
//! merge subject to repository rules, then
//! `GET merge-async/{uuid}` until it reports `merged` or `failed`. It is the API GitHub
//! requires for a stacked pull request; for one, it also merges the open pull requests
//! below it, which the gate rules out by requiring the base `main`. Whether the pull
//! request merged is read back from it by the caller.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::exec::{self, Gh, LandingWrite, MergeRequest};
use crate::{Error, Result};

/// How often an accepted merge is asked about.
pub const POLL_EVERY: Duration = Duration::from_secs(3);
/// How long an accepted merge is polled when the caller gives no deadline.
pub const POLL_LIMIT: Duration = Duration::from_secs(600);

/// The latest an accepted merge started `now` is polled until: the landing's `deadline`
/// (else [`POLL_LIMIT`] from now), and no later than the landing lock's `lease` from now
/// (its `max_age`; zero is no expiry). Taken at the merge, so that a gate that waited
/// longer than the lease does not start the merge already past its bound.
pub fn until(now: Instant, deadline: Option<Instant>, lease: Option<Duration>) -> Instant {
    let u = deadline.unwrap_or(now + POLL_LIMIT);
    match lease.filter(|l| !l.is_zero()) {
        Some(l) => u.min(now + l),
        None => u,
    }
}

/// What a merge request came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// GitHub reported the merge done.
    Merged,
    /// Nothing of ours is pending: refused before it was accepted, or reported `failed`,
    /// `enqueued` or a status this does not know.
    Refused(String),
    /// Accepted and not reported done by the deadline, or its result unreadable: GitHub may
    /// still merge it.
    Pending(String),
}

/// A direct merge pinned to the reviewed commit, subject to GitHub rules.
pub fn body(head: &str) -> Value {
    json!({
        "sha": head,
        "merge_method": "merge",
        "merge_action": "direct_merge",
    })
}

fn status(v: &Value) -> String {
    v.get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn detail<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get("details")
        .and_then(|d| d.get(k))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Only report known statuses. Upstream messages can include arbitrary repository text.
fn terminal(v: &Value) -> Option<Merge> {
    match status(v).as_str() {
        "pending" => None,
        "merged" => Some(Merge::Merged),
        "failed" => Some(Merge::Refused("asynchronous merge failed".into())),
        "enqueued" => Some(Merge::Refused(
            "added to a merge queue, not merged directly".into(),
        )),
        _ => Some(Merge::Refused("asynchronous merge: unknown status".into())),
    }
}

fn approved(review: &Value, request: &MergeRequest) -> bool {
    review["state"] == "APPROVED"
        && review["commit_id"] == request.head
        && by_owner(review, request)
}

fn by_owner(review: &Value, request: &MergeRequest) -> bool {
    review["user"]["login"]
        .as_str()
        .is_some_and(|login| login.eq_ignore_ascii_case(&request.owner))
}

pub(crate) const APPROVAL_BODY: &str = "Approved by the hgl-ai landing gate.";

#[derive(Debug, PartialEq)]
enum OwnerReview {
    Needed,
    ChangesRequested,
    Approved(Option<u64>),
}

/// The bot reads every review page on retry. Only the owner's latest decisive review
/// can satisfy the approval step. GitHub supplies the login and commit ID.
async fn owner_review<G: Gh>(gh: &G, request: &MergeRequest) -> Result<OwnerReview> {
    let text = gh
        .read_bounded(
            &format!("{}/reviews?per_page=100", request.pull),
            true,
            8 * 1024 * 1024,
        )
        .await?;
    let pages = exec::parse_stream("approval reviews", &text)?;
    if pages.is_empty() || !pages.iter().all(Value::is_array) {
        return Err(crate::invalid("unreadable approval reviews"));
    }
    let reviews = exec::flatten(pages);
    let latest = reviews.iter().rev().find(|r| {
        by_owner(r, request)
            && matches!(
                r["state"].as_str(),
                Some("APPROVED" | "DISMISSED" | "CHANGES_REQUESTED")
            )
    });
    Ok(match latest {
        Some(r) if r["state"] == "CHANGES_REQUESTED" => OwnerReview::ChangesRequested,
        Some(r) if approved(r, request) => {
            OwnerReview::Approved(r["id"].as_u64().filter(|_| r["body"] == APPROVAL_BODY))
        }
        _ => OwnerReview::Needed,
    })
}

async fn read_target<G: Gh>(
    gh: &G,
    target: &MergeRequest,
    lock: Option<&crate::lock::LandLock>,
    approval_id: Option<u64>,
) -> Result<Value> {
    let current = gh.read_bounded(&target.pull, false, 512 * 1024).await?;
    let pr: Value =
        serde_json::from_str(&current).map_err(|_| crate::invalid("unreadable landing target"))?;
    if pr["number"] == target.number
        && pr["head"]["sha"]
            .as_str()
            .is_some_and(|sha| hgl_ai_proto::check_head(sha).is_ok() && sha != target.head)
        && let Some(id) = approval_id
    {
        dismiss(gh, target, lock, id).await?;
    }
    Ok(pr)
}

/// Read the repository's live main ref for landing dispatch and the last check before writes.
pub async fn current_main<G: Gh>(gh: &G, full: &str) -> Result<String> {
    let reference = gh
        .read_bounded(
            &format!("repos/{full}/git/ref/heads/main"),
            false,
            64 * 1024,
        )
        .await?;
    let reference: Value = serde_json::from_str(&reference)
        .map_err(|_| crate::invalid("unreadable main reference"))?;
    reference
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| crate::invalid("unreadable main reference"))
}

async fn confirm_target<G: Gh>(
    gh: &G,
    target: &MergeRequest,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    approval_id: Option<u64>,
) -> Result<()> {
    if let Some(b) = bus
        && let Some(h) = b.state_get(crate::state::KEY_HOLD).await?
        && crate::table::hold_active(&h.value, chrono::Utc::now())
    {
        return Err(Error::Hold(
            "landing deferred while GitHub is on hold".into(),
        ));
    }
    let pr = read_target(gh, target, lock, approval_id).await?;
    if pr["number"] != target.number
        || pr["state"] != "open"
        || pr["draft"] != false
        || pr["base"]["ref"] != "main"
        || pr["head"]["sha"] != target.head
    {
        return Err(crate::invalid(
            "pull request or main changed after the gate",
        ));
    }
    // The PR's cached base.sha can lag main in both directions.
    if current_main(gh, &target.full).await? != main {
        return Err(crate::invalid(
            "pull request or main changed after the gate",
        ));
    }
    if let Some(l) = lock {
        l.confirm("approving or merging the gated head").await?;
    }
    Ok(())
}

/// Run under the landing lock after the gate has passed at this head and main.
pub(crate) async fn approve_and_merge<G: Gh>(
    gh: &G,
    request: &MergeRequest,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    deadline: Instant,
    every: Duration,
) -> Result<Merge> {
    let approval_id = match owner_review(gh, request).await? {
        OwnerReview::ChangesRequested => {
            return Ok(Merge::Refused(
                "owner has requested changes on this pull request".into(),
            ));
        }
        OwnerReview::Approved(id) => id,
        OwnerReview::Needed => {
            confirm_target(gh, request, main, bus, lock, None).await?;
            let out = gh.landing_write(request, LandingWrite::Approve).await?;
            if !out.ok {
                return refusal(&out, "GitHub refused the landing approval");
            }
            let review = serde_json::from_str(&out.stdout)
                .map_err(|_| crate::invalid("unreadable landing approval"))?;
            if !approved(&review, request) {
                return Err(crate::invalid(
                    "GitHub did not confirm the owner's approval at the requested head",
                ));
            }
            Some(
                review["id"]
                    .as_u64()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| crate::invalid("missing landing approval ID"))?,
            )
        }
    };
    confirm_target(gh, request, main, bus, lock, approval_id).await?;
    let result = submit_and_poll(gh, request, deadline, every).await;
    // The last head read and the PUT are separate requests. GitHub's sha condition
    // refuses a racing push. Retire only the gate's own review if it became stale.
    if !matches!(result, Ok(Merge::Merged))
        && let Some(id) = approval_id
    {
        read_target(gh, request, lock, Some(id)).await?;
    }
    result
}

async fn dismiss<G: Gh>(
    gh: &G,
    target: &MergeRequest,
    lock: Option<&crate::lock::LandLock>,
    id: u64,
) -> Result<()> {
    // Stale-review dismissal may already have happened on GitHub.
    let path = format!("{}/reviews/{id}", target.pull);
    let review = gh.read_bounded(&path, false, 256 * 1024).await?;
    let r: Value =
        serde_json::from_str(&review).map_err(|_| crate::invalid("unreadable stale approval"))?;
    if r["id"] != id
        || !by_owner(&r, target)
        || r["commit_id"] != target.head
        || r["body"] != APPROVAL_BODY
    {
        return Err(crate::invalid("could not confirm stale landing approval"));
    }
    if r["state"] == "DISMISSED" {
        return Ok(());
    }
    if !approved(&r, target) {
        return Err(crate::invalid("unexpected stale landing approval state"));
    }
    if let Some(lock) = lock {
        lock.confirm("dismissing stale landing approval").await?;
    }
    let out = gh.landing_write(target, LandingWrite::Dismiss(id)).await?;
    let dismissed = |r: &Value| {
        r["id"] == id
            && by_owner(r, target)
            && r["commit_id"] == target.head
            && r["state"] == "DISMISSED"
    };
    if out.ok && serde_json::from_str(&out.stdout).is_ok_and(|r| dismissed(&r)) {
        return Ok(());
    }
    // A concurrent GitHub dismissal or a lost reply is resolved by read-back.
    let readback = gh.read_bounded(&path, false, 256 * 1024).await?;
    if !serde_json::from_str(&readback).is_ok_and(|r| dismissed(&r)) {
        return Err(crate::invalid(
            "could not confirm dismissal of stale landing approval",
        ));
    }
    Ok(())
}

fn refusal(out: &exec::Output, message: &str) -> Result<Merge> {
    if exec::is_rate_limit_text(&out.stderr) || exec::is_rate_limit_text(&out.stdout) {
        return Err(Error::RateLimited("controller landing request".into()));
    }
    if exec::is_auth_text(&out.stderr) || exec::is_auth_text(&out.stdout) {
        return Err(Error::Auth(
            "merge needs the merge token (see install.md)".into(),
        ));
    }
    Ok(Merge::Refused(message.into()))
}

async fn submit_and_poll<G: Gh>(
    gh: &G,
    request: &MergeRequest,
    deadline: Instant,
    every: Duration,
) -> Result<Merge> {
    let out = gh.landing_write(request, LandingWrite::Merge).await?;
    let answer: Option<Value> = serde_json::from_str(out.stdout.trim()).ok();
    let v = match answer {
        Some(v) if out.ok => v,
        // HTTP 409: a merge request is already pending; its uuid and options are the body.
        Some(v) if detail(&v, "uuid").is_some() => {
            let sha = detail(&v, "expected_head_sha").unwrap_or("");
            let method = detail(&v, "merge_method").unwrap_or("");
            if sha != request.head
                || method != "merge"
                || detail(&v, "merge_action") != Some("direct_merge")
                || v["details"].get("bypass_rules").is_some_and(|b| b != false)
            {
                return Ok(Merge::Refused(
                    "another merge request is pending with different landing options".into(),
                ));
            }
            v
        }
        _ if !out.ok => return refusal(&out, "GitHub refused the controller merge request"),
        _ => {
            return Ok(Merge::Pending(
                "merge accepted with an unreadable response".into(),
            ));
        }
    };
    if out.ok && status(&v).is_empty() {
        return Ok(Merge::Pending("merge accepted with no status".into()));
    }
    if let Some(done) = terminal(&v) {
        return Ok(done);
    }
    let Some(id) = detail(&v, "uuid")
        .filter(|id| id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    else {
        return Ok(Merge::Pending(
            "accepted with no details.uuid suitable for polling".into(),
        ));
    };
    let poll = format!("{}/merge-async/{id}", request.pull);
    let mut last = "pending";
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(Merge::Pending(format!("merge {last} at the deadline")));
        }
        tokio::time::sleep(every.min(deadline - now)).await;
        match exec::get(gh, &poll).await {
            Ok(v) => match terminal(&v) {
                Some(done) => return Ok(done),
                None => last = "pending",
            },
            // Not retried: the same credentials are refused again.
            Err(Error::Auth(_)) => return Ok(Merge::Pending("poll credentials refused".into())),
            // A 5xx, a timeout, a rate limit, an unreadable answer: asked again.
            Err(_) => last = "status unreadable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Output;
    use crate::exec::fake::FakeGh;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    const OTHER: &str = "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a";
    const PUT: &str = "-X PUT repos/o/r/pulls/7/merge-async --input -";
    const POLL: &str = "api repos/o/r/pulls/7/merge-async/u-1";
    const MS: Duration = Duration::from_millis(1);

    fn answer(status: &str, details: &str) -> String {
        format!("{{\"status\":\"{status}\",\"details\":{details}}}")
    }

    fn pending_at(sha: &str, method: &str) -> String {
        answer(
            "pending",
            &format!(
                "{{\"uuid\":\"u-1\",\"message\":\"accepted\",\"merge_method\":\"{method}\",\"merge_action\":\"direct_merge\",\"expected_head_sha\":\"{sha}\",\"bypass_rules\":false}}"
            ),
        )
    }

    fn pending() -> String {
        pending_at(HEAD, "merge")
    }

    fn accepted() -> FakeGh {
        FakeGh::default().on(PUT, &pending())
    }

    /// A failed run whose body is `stdout` (as `gh api` prints an error's body).
    fn refused(gh: FakeGh, pattern: &str, stdout: &str, stderr: &str) -> FakeGh {
        gh.rules.lock().unwrap().push((
            pattern.into(),
            Output {
                ok: false,
                stdout: stdout.into(),
                stderr: stderr.into(),
            },
            false,
        ));
        gh
    }

    fn calls(gh: &FakeGh, part: &str) -> usize {
        gh.calls().iter().filter(|c| c.contains(part)).count()
    }

    fn soon(d: Duration) -> Instant {
        Instant::now() + d
    }

    async fn merge<G: Gh>(
        gh: &G,
        full: &str,
        number: u64,
        head: &str,
        deadline: Instant,
        every: Duration,
    ) -> Result<Merge> {
        submit_and_poll(gh, &MergeRequest::new(full, number, head)?, deadline, every).await
    }

    async fn run(gh: &FakeGh, d: Duration) -> Result<Merge> {
        merge(gh, "o/r", 7, HEAD, soon(d), MS).await
    }

    #[tokio::test]
    async fn merge_put_pins_the_head_and_obeys_rules() {
        let gh = accepted().once(POLL, &pending()).on(
            POLL,
            &answer("merged", "{\"message\":\"m\",\"sha\":\"abc\"}"),
        );
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await.unwrap(),
            Merge::Merged
        );
        assert_eq!(calls(&gh, "-X PUT"), 1, "{:?}", gh.calls());
        assert_eq!(calls(&gh, "pulls/7/merge "), 0, "no synchronous merge");
        assert_eq!(calls(&gh, POLL), 2);
        assert!(
            gh.calls()
                .iter()
                .filter(|c| c.contains(POLL))
                .all(|c| !c.contains("-X"))
        );
        let inputs = gh.inputs.lock().unwrap().clone();
        assert_eq!(inputs.len(), 1);
        let sent: Value = serde_json::from_str(&inputs[0].1).unwrap();
        assert_eq!(sent["sha"], HEAD);
        assert_eq!(sent["merge_method"], "merge");
        assert_eq!(sent["merge_action"], "direct_merge");
        assert!(sent.get("bypass_rules").is_none());
    }

    #[tokio::test]
    async fn approval_cannot_merge_after_a_push_or_change_of_main() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        let pr = json!({"number":7, "state":"open","draft":false,
            "base":{"ref":"main","sha":OTHER},"head":{"sha":HEAD}});
        let approval = json!({"id":9,"body":APPROVAL_BODY,"state":"APPROVED","user":{"login":"o"},"commit_id":HEAD});
        let mut dismissed = approval.clone();
        dismissed["state"] = json!("DISMISSED");
        let main_ref = "repos/o/r/git/ref/heads/main";
        for (head_moved, before_approval, expected_posts) in
            [(true, false, 1), (false, false, 1), (false, true, 0)]
        {
            let mut changed = pr.clone(); // base.sha stays cached in every response.
            if head_moved {
                changed["head"]["sha"] = json!("b".repeat(40));
            }
            let reference = |s| json!({"object":{"sha":s}}).to_string();
            let moved = "b".repeat(40);
            let mut gh = FakeGh::default()
                .on("/reviews?per_page", "[]")
                .on("-X POST", &approval.to_string())
                .on("reviews/9/dismissals", &dismissed.to_string())
                .on("reviews/9", &approval.to_string())
                .once("-- repos/o/r/pulls/7", &pr.to_string())
                .on("-- repos/o/r/pulls/7", &changed.to_string());
            if !before_approval {
                gh = gh.once(main_ref, &reference(OTHER));
            }
            let gh = gh.on(main_ref, &reference(&moved));
            let error = approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("changed after the gate"));
            assert_eq!(calls(&gh, "-X POST"), expected_posts);
            assert_eq!(calls(&gh, "-X PUT repos/o/r/pulls/7/merge-async"), 0);
            assert_eq!(calls(&gh, "/dismissals"), usize::from(head_moved));
            assert_eq!(
                calls(&gh, main_ref),
                if head_moved || before_approval { 1 } else { 2 }
            );
        }
    }

    #[tokio::test]
    async fn push_during_merge_put_retires_only_the_gates_approval() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        let pr = json!({"number":7, "state":"open", "draft":false,
            "head":{"sha":HEAD}, "base":{"ref":"main"}});
        let mut changed = pr.clone();
        changed["head"]["sha"] = json!(OTHER);
        for (body, state, expected) in [
            (APPROVAL_BODY, "APPROVED", 1),
            (APPROVAL_BODY, "DISMISSED", 0),
            ("Human owner review", "APPROVED", 0),
        ] {
            let review = json!({"id":9, "user":{"login":"o"}, "commit_id":HEAD, "state":"APPROVED", "body":body});
            let mut current = review.clone();
            current["state"] = json!(state);
            let mut dismissed = current.clone();
            dismissed["state"] = json!("DISMISSED");
            let gh = FakeGh::default()
                .on("/reviews?per_page", &json!([review]).to_string())
                .on("reviews/9/dismissals", &dismissed.to_string())
                .on("reviews/9", &current.to_string())
                .once("-- repos/o/r/pulls/7", &pr.to_string())
                .on("-- repos/o/r/pulls/7", &changed.to_string())
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":OTHER}}).to_string(),
                )
                .fail(PUT, "head changed");
            assert!(matches!(
                approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
                    .await
                    .unwrap(),
                Merge::Refused(_)
            ));
            assert_eq!(calls(&gh, "-X POST"), 0);
            assert_eq!(calls(&gh, PUT), 1);
            assert_eq!(calls(&gh, "/dismissals"), expected);
        }
    }

    #[tokio::test]
    async fn approval_requires_authenticated_owner_state_and_exact_commit() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        let approval = json!({"state":"APPROVED","user":{"login":"O"},"commit_id":HEAD});
        for (field, value) in [
            ("/user/login", "outsider"),
            ("/state", "DISMISSED"),
            ("/commit_id", OTHER),
        ] {
            let mut invalid = approval.clone();
            *invalid.pointer_mut(field).unwrap() = json!(value);
            invalid["body"] = json!("private log: o APPROVED");
            let gh = FakeGh::default()
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":OTHER}}).to_string(),
                )
                .on("/reviews?per_page", &json!([invalid]).to_string())
                .on("-X POST", &invalid.to_string())
                .on(
                    "-- repos/o/r/pulls/7",
                    &json!({"number":7, "state":"open","draft":false,
                    "base":{"ref":"main","sha":OTHER},"head":{"sha":HEAD}})
                    .to_string(),
                );
            let error = approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "GitHub did not confirm the owner's approval at the requested head"
            );
            assert_eq!(calls(&gh, "-X POST"), 1);
            assert_eq!(calls(&gh, "-X PUT"), 0);
        }
        let pages = format!(
            "{}{}",
            json!([approval]),
            json!([{"state":"DISMISSED","user":{"login":"o"},"commit_id":HEAD}])
        );
        assert_eq!(
            owner_review(&FakeGh::default().on("/reviews?", &pages), &target)
                .await
                .unwrap(),
            OwnerReview::Needed
        );
        let gh = FakeGh::default().on(
            "/reviews?",
            &json!([approval,{"state":"CHANGES_REQUESTED","user":{"login":"o"},"commit_id":HEAD}])
                .to_string(),
        );
        assert_eq!(
            approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
                .await
                .unwrap(),
            Merge::Refused("owner has requested changes on this pull request".into())
        );
        assert_eq!(calls(&gh, "-X"), 0);
    }

    #[tokio::test]
    async fn owner_changes_request_survives_a_push_until_resolved() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        let change = json!({"user":{"login":"o"}, "commit_id":OTHER, "state":"CHANGES_REQUESTED"});
        let mut reviews = vec![
            change,
            json!({"user":{"login":"outside"}, "commit_id":HEAD, "state":"APPROVED"}),
            json!({"user":{"login":"o"}, "commit_id":HEAD, "state":"COMMENTED"}),
        ];
        let gh = FakeGh::default().on("/reviews?", &json!(reviews).to_string());
        let result = approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
            .await
            .unwrap();
        assert!(matches!(result, Merge::Refused(_)));
        assert_eq!(calls(&gh, "-X"), 0);

        for (state, commit, want) in [
            ("DISMISSED", OTHER, OwnerReview::Needed),
            ("APPROVED", OTHER, OwnerReview::Needed),
            ("APPROVED", HEAD, OwnerReview::Approved(None)),
        ] {
            reviews.push(json!({"user":{"login":"o"}, "commit_id":commit, "state":state}));
            let gh = FakeGh::default().on("/reviews?", &json!(reviews).to_string());
            assert_eq!(owner_review(&gh, &target).await.unwrap(), want);
            reviews.pop();
        }
    }

    #[tokio::test]
    async fn terminal_answers() {
        let gh = accepted().on(POLL, &answer("failed", "{\"message\":\"Merge conflict\"}"));
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await.unwrap(),
            Merge::Refused("asynchronous merge failed".into())
        );
        let gh = accepted().on(POLL, &answer("enqueued", "{\"message\":\"q\"}"));
        assert!(
            matches!(run(&gh, Duration::from_secs(5)).await.unwrap(), Merge::Refused(m) if m.contains("merge queue"))
        );
        // An unknown status ends the poll at once.
        let gh = accepted().on(POLL, &answer("cancelled", "{\"message\":\"x\"}"));
        assert!(
            matches!(run(&gh, Duration::from_secs(5)).await.unwrap(), Merge::Refused(m) if m.contains("unknown status"))
        );
        assert_eq!(calls(&gh, POLL), 1);
        // Already merged (HTTP 200): no poll.
        let gh = FakeGh::default().on(PUT, &answer("merged", "{\"message\":\"m\"}"));
        assert_eq!(run(&gh, MS).await.unwrap(), Merge::Merged);
        assert_eq!(calls(&gh, POLL), 0);
        // Refused before acceptance (HTTP 400, a draft).
        let gh = FakeGh::default().fail(PUT, "gh: Pull request is a draft (HTTP 400)");
        assert!(
            matches!(run(&gh, MS).await.unwrap(), Merge::Refused(m) if m.contains("refused the controller merge"))
        );
        // Refused credentials and a rate limit on the request are the caller's.
        let gh = FakeGh::default().fail(PUT, "gh: Bad credentials (HTTP 401)");
        assert!(matches!(run(&gh, MS).await, Err(Error::Auth(_))));
        let gh = FakeGh::default().fail(PUT, "gh: API rate limit exceeded (HTTP 403)");
        assert!(matches!(run(&gh, MS).await, Err(Error::RateLimited(_))));
    }

    #[tokio::test]
    async fn transient_poll_failures_are_asked_again() {
        let gh = accepted()
            .push_fail_once(POLL, "gh: Server Error (HTTP 502)")
            .push_fail_once(POLL, "gh: API rate limit exceeded (HTTP 403)")
            .on(POLL, &answer("merged", "{\"message\":\"m\"}"));
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await.unwrap(),
            Merge::Merged
        );
        assert_eq!(calls(&gh, POLL), 3);
        // Refused credentials stop the poll, and the merge may still happen: pending.
        let gh = accepted().fail(POLL, "gh: Bad credentials (HTTP 401)");
        assert!(
            matches!(run(&gh, Duration::from_secs(5)).await.unwrap(), Merge::Pending(m) if m.contains("credentials"))
        );
        assert_eq!(calls(&gh, POLL), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_at_the_deadline() {
        let gh = accepted().on(POLL, &pending());
        let start = Instant::now();
        let d = Duration::from_secs(10);
        let m = merge(&gh, "o/r", 7, HEAD, start + d, Duration::from_secs(3))
            .await
            .unwrap();
        assert!(
            matches!(&m, Merge::Pending(w) if w.contains("pending at the deadline")),
            "{m:?}"
        );
        // Sleeps of 3, 3, 3, then 1 (clamped): four polls, ending at the deadline exactly.
        assert_eq!(calls(&gh, POLL), 4);
        assert_eq!(Instant::now() - start, d);
        // A poll that keeps failing ends pending too, saying why.
        let gh = accepted().fail(POLL, "gh: Server Error (HTTP 502)");
        let m = merge(&gh, "o/r", 7, HEAD, soon(d), Duration::from_secs(3))
            .await
            .unwrap();
        assert!(
            matches!(&m, Merge::Pending(w) if w.contains("status unreadable")),
            "{m:?}"
        );
        // Accepted with no uuid: pending, never polled blindly.
        let gh = FakeGh::default().on(PUT, "{\"status\":\"pending\",\"details\":{}}");
        assert!(
            matches!(run(&gh, d).await.unwrap(), Merge::Pending(w) if w.contains("no details.uuid"))
        );
        assert_eq!(calls(&gh, "merge-async/"), 0);
    }

    /// r1 on #50, minor 4: a call GitHub accepted whose answer cannot be read is not a
    /// refusal; the merge may be happening.
    #[tokio::test]
    async fn an_accepted_call_without_a_readable_answer_is_pending() {
        for answer in [
            "",
            "<html>accepted</html>",
            "{\"details\":{\"uuid\":\"u-1\"}}",
        ] {
            let gh = FakeGh::default().on(PUT, answer);
            let m = run(&gh, MS).await.unwrap();
            assert!(
                matches!(&m, Merge::Pending(w) if w.contains("accepted")),
                "{answer}: {m:?}"
            );
            assert_eq!(calls(&gh, POLL), 0);
        }
    }

    #[tokio::test]
    async fn an_already_pending_request_is_adopted_only_if_it_is_ours() {
        let busy = "gh: a merge request is already pending (HTTP 409)";
        let gh = refused(FakeGh::default(), PUT, &pending(), busy)
            .on(POLL, &answer("merged", "{\"message\":\"m\"}"));
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await.unwrap(),
            Merge::Merged
        );
        assert_eq!(calls(&gh, POLL), 1);
        for (sha, method) in [(OTHER, "merge"), (HEAD, "squash")] {
            let gh = refused(FakeGh::default(), PUT, &pending_at(sha, method), busy);
            let m = run(&gh, Duration::from_secs(5)).await.unwrap();
            assert!(
                matches!(&m, Merge::Refused(w) if w.contains("another merge request is pending")),
                "{m:?}"
            );
            assert_eq!(calls(&gh, POLL), 0, "not polled");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_bound_is_taken_at_the_merge() {
        let min = |m: u64| Duration::from_secs(60 * m);
        let start = Instant::now();
        let deadline = start + min(50);
        let lease = Some(min(30));
        // The gate waited 40 minutes, longer than the lease's max age: the bound is the
        // landing's deadline, 10 minutes on, not the lease from the start (already past).
        tokio::time::advance(min(40)).await;
        let now = Instant::now();
        assert!(start + min(30) < now);
        assert_eq!(until(now, Some(deadline), lease), deadline);
        // The lease from now when it ends first; the default limit with no deadline; a
        // zero max age is no expiry.
        assert_eq!(until(now, Some(now + min(90)), lease), now + min(30));
        assert_eq!(until(now, None, lease), now + POLL_LIMIT);
        assert_eq!(until(now, Some(deadline), Some(Duration::ZERO)), deadline);
        // And the merge started then polls until it is reported merged.
        let gh = accepted()
            .once(POLL, &pending())
            .on(POLL, &answer("merged", "{\"message\":\"m\"}"));
        let m = merge(
            &gh,
            "o/r",
            7,
            HEAD,
            until(now, Some(deadline), lease),
            POLL_EVERY,
        )
        .await
        .unwrap();
        assert_eq!(m, Merge::Merged);
        assert_eq!(calls(&gh, POLL), 2);
    }

    #[tokio::test]
    async fn dry_run_refuses_it() {
        let gh = crate::exec::ReadOnly(accepted());
        assert!(merge(&gh, "o/r", 7, HEAD, soon(MS), MS).await.is_err());
        assert!(gh.0.calls().is_empty());
    }
}
