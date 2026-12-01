//! Merging a pull request at its exact head, through the one path that serves every pull
//! request (#21): `PUT pulls/N/merge-async` with the head's `sha`, a merge commit, a direct
//! merge subject to repository rules, then
//! `GET merge-async/{uuid}` until it reports `merged` or `failed`. It is the API GitHub
//! requires for a stacked pull request; for one, it also merges the open pull requests
//! below it. The gate requires a base of `main` and checks open PRs for unlanded commits. Whether the pull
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

/// What a merge request came to (the intent's rows 2 to 7, hgl-ai#123). Only an answer
/// GitHub gave and was read says the request is not in: a 4xx to the request, or `failed`
/// for its id. Everything else (no exit, EOF, a timeout, 5xx, an answer that cannot be
/// read) may have left with the request in, so the intent is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// GitHub reported the merge done.
    Merged { uuid: Option<String> },
    /// GitHub answered the request itself with HTTP 4xx (another request pending that is
    /// not this one included): this request is not in. It says nothing about an earlier
    /// request of the same intent (row 2a). `stop`: refused credentials or a rate limit,
    /// the caller's once the intent is settled.
    Refused { why: String, stop: Option<Stop> },
    /// Accepted as `uuid`, then reported `failed` for that id: nothing of this request is
    /// pending (row 6).
    Failed {
        uuid: String,
        why: String,
        /// Said by a poll of `uuid` (row 6), not by the merge request's own answer.
        polled: bool,
    },
    /// No answer of GitHub's read: the request may be in (row 3).
    NoAnswer { why: String, stop: Option<Stop> },
    /// Accepted, and not reported done by the deadline, queued, or its result unreadable:
    /// GitHub may still merge it (rows 4, 7). `stop`: the poll was refused credentials or
    /// rate limited, the caller's once the intent is kept.
    Pending {
        uuid: Option<String>,
        why: String,
        stop: Option<Stop>,
    },
    /// Accepted as `uuid`; the hold began before it was polled (row 13): not asked about.
    Held { uuid: String, until: String },
}

/// A failure the caller handles itself: waiting in this attempt does not cure it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Auth(String),
    RateLimited(String),
}

impl Stop {
    /// The stop an error is, its text bounded (GitHub's text, shown in an error line).
    fn of(e: &Error) -> Option<Stop> {
        match e {
            Error::Auth(_) => Some(Stop::Auth("landing credentials refused".into())),
            Error::RateLimited(_) => Some(Stop::RateLimited("landing request".into())),
            _ => None,
        }
    }
    pub fn into_error(self) -> Error {
        match self {
            Stop::Auth(m) => Error::Auth(m),
            Stop::RateLimited(m) => Error::RateLimited(m),
        }
    }
}

impl Merge {
    /// The request's id, when GitHub gave one.
    pub fn uuid(&self) -> Option<&str> {
        match self {
            Merge::Merged { uuid } | Merge::Pending { uuid, .. } => uuid.as_deref(),
            Merge::Failed { uuid, .. } | Merge::Held { uuid, .. } => Some(uuid),
            Merge::Refused { .. } | Merge::NoAnswer { .. } => None,
        }
    }
    /// Whether the request may be in, or is: it got no answer or was accepted (the intent
    /// is `sent` from now on, row 3, 4).
    pub fn may_be_in(&self) -> bool {
        matches!(
            self,
            Merge::Merged { .. }
                | Merge::NoAnswer { .. }
                | Merge::Pending { .. }
                | Merge::Held { .. }
        )
    }
}

/// What the merge request itself came to: an end, or accepted as `uuid`, to
/// be recorded before it is polled ([`poll`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    Done(Merge),
    Accepted { uuid: String, last: String },
}

/// The merge request's answer and any failure it reported before polling.
pub(crate) struct Submission {
    pub asked: Asked,
    pub failure: Option<String>,
}

impl Submission {
    fn new(asked: Asked) -> Self {
        Self {
            asked,
            failure: None,
        }
    }
}

/// A direct merge at the reviewed commit, subject to repository rules.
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

fn request_id(v: &Value) -> Option<&str> {
    detail(v, "uuid")
        .filter(|id| id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn safe_status(v: &Value) -> &'static str {
    match status(v).as_str() {
        "pending" => "pending",
        "failed" => "failed",
        _ => "unknown status",
    }
}

/// At most [`SHOWN`] characters of a text GitHub sent, for a line.
fn bounded(t: &str) -> String {
    match t.char_indices().nth(SHOWN) {
        Some((i, _)) => format!("{}...", &t[..i]),
        None => t.to_string(),
    }
}

/// Characters of an answer shown in a line.
const SHOWN: usize = 200;

pub use crate::exec::http_status;

pub(crate) const FAILED: &str = "asynchronous merge failed";

/// Saved reasons are already escaped. Check before displaying one read from the hub.
pub(crate) fn is_displayable_failure(text: &str) -> bool {
    // Escaping a rendered line again may only quote its backslashes and quotes.
    text.len() <= SHOWN
        && text.starts_with(FAILED)
        && hgl_ai_proto::redact::redact(text) == text
        && hgl_ai_proto::redact::is_plain(text)
}

fn failure_reason(v: &Value) -> String {
    let code = ["reason_code", "code", "error_code", "reason"]
        .into_iter()
        .find_map(|key| match &v["details"][key] {
            Value::String(s) if !s.trim().is_empty() => {
                Some(hgl_ai_proto::redact::single_line(s.trim(), 48))
            }
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    let message = detail(v, "message")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut why = FAILED.to_owned();
    if let Some(code) = code {
        why.push_str(&format!(" [{code}]"));
    }
    if let Some(message) = message {
        why.push_str(": ");
        why.push_str(&hgl_ai_proto::redact::single_line(
            message,
            SHOWN - why.len(),
        ));
    }
    why
}

/// A final answer for the request `uuid`, or `None` while it is `pending` or its status
/// is not one this knows (kept: GitHub may still merge it). `enqueued` is no failure: a
/// queued request may still merge; it is not polled further (WAIT). `failed` with no id to
/// tie it to an accepted request retires nothing.
fn terminal(v: &Value, uuid: Option<&str>, polled: bool) -> Option<Merge> {
    let pending = |why: String| Merge::Pending {
        uuid: uuid.map(String::from),
        why,
        stop: None,
    };
    match status(v).as_str() {
        "merged" => Some(Merge::Merged {
            uuid: uuid.map(String::from),
        }),
        "failed" => {
            let why = failure_reason(v);
            Some(match uuid {
                Some(u) => Merge::Failed {
                    uuid: u.to_string(),
                    why,
                    polled,
                },
                None => pending(format!("{why}, with no id to tie it to the request")),
            })
        }
        "enqueued" => Some(pending(
            "added to a merge queue, not merged directly; it may still merge".into(),
        )),
        _ => None,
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
    let latest = latest_owner_review(gh, request).await?;
    Ok(match latest.as_ref() {
        Some(r) if r["state"] == "CHANGES_REQUESTED" => OwnerReview::ChangesRequested,
        Some(r) if approved(r, request) => {
            OwnerReview::Approved(r["id"].as_u64().filter(|_| r["body"] == APPROVAL_BODY))
        }
        _ => OwnerReview::Needed,
    })
}

/// An explicit owner review at this head satisfies the architect sign-off gate.
pub(crate) async fn owner_signoff<G: Gh>(gh: &G, request: &MergeRequest) -> Result<bool> {
    Ok(latest_owner_review(gh, request)
        .await?
        .is_some_and(|review| approved(&review, request) && review["body"] != APPROVAL_BODY))
}

async fn latest_owner_review<G: Gh>(gh: &G, request: &MergeRequest) -> Result<Option<Value>> {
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
    Ok(exec::flatten(pages).into_iter().rev().find(|r| {
        by_owner(r, request)
            && matches!(
                r["state"].as_str(),
                Some("APPROVED" | "DISMISSED" | "CHANGES_REQUESTED")
            )
    }))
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

/// The PR read starts GitHub's test merge calculation. After a predecessor lands,
/// that read can still report a successful test merge from before main advanced.
pub(crate) async fn test_merge_matches<G: Gh>(
    gh: &G,
    full: &str,
    test_merge: Option<&str>,
    main: &str,
    head: &str,
) -> Result<bool> {
    let Some(test_merge) = test_merge else {
        return Ok(false);
    };
    hgl_ai_proto::check_head(test_merge)?;
    let commit = match gh
        .read_bounded(
            &format!("repos/{full}/git/commits/{test_merge}"),
            false,
            256 * 1024,
        )
        .await
    {
        Err(Error::BoundedReadNotFound) => return Ok(false),
        other => other?,
    };
    let commit: Value =
        serde_json::from_str(&commit).map_err(|_| crate::invalid("unreadable test merge"))?;
    Ok(matches!(
        commit["parents"].as_array().map(Vec::as_slice),
        Some([base, topic]) if base["sha"] == main && topic["sha"] == head
    ))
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
        && let Some(until) = crate::intent::hold_now(b).await?
    {
        return Err(Error::Held {
            until,
            before: "confirming the landing target".into(),
        });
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
            "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)"
                .into(),
        ));
    }
    Ok(Merge::Refused {
        why: message.into(),
        stop: None,
    })
}

/// Run under the landing lock after the gate has passed at this head and main.
pub(crate) async fn approved_request<G: Gh>(
    gh: &G,
    request: &MergeRequest,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    automatic: Option<(&crate::Settings, &str, Option<u64>)>,
) -> Result<(Submission, Option<u64>)> {
    let approval_id = match owner_review(gh, request).await? {
        OwnerReview::ChangesRequested => {
            return Ok((
                Submission::new(Asked::Done(Merge::Refused {
                    why: "owner has requested changes on this pull request".into(),
                    stop: None,
                })),
                None,
            ));
        }
        OwnerReview::Approved(id) => id,
        OwnerReview::Needed => {
            confirm_target(gh, request, main, bus, lock, None).await?;
            let out = gh.landing_write(request, LandingWrite::Approve).await?;
            if !out.ok {
                return Ok((
                    Submission::new(Asked::Done(refusal(
                        &out,
                        "GitHub refused the landing approval",
                    )?)),
                    None,
                ));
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
    // A predecessor can open or move after the original gate, including during approval.
    let checked = crate::guard::Checked::new(gh, crate::guard::Guard::new(bus, lock));
    if let Some(pr) = Box::pin(crate::gate::stack::predecessor(
        &checked,
        &request.full,
        request.number,
        &request.head,
        main,
        None,
    ))
    .await?
    {
        if let Some(id) = approval_id {
            dismiss(&checked, request, lock, id).await?;
        }
        return Ok((
            Submission::new(Asked::Done(Merge::Refused {
                why: format!("stacked on #{pr} (not landed)"),
                stop: None,
            })),
            None,
        ));
    }
    confirm_target(gh, request, main, bus, lock, approval_id).await?;
    if let Some((settings, repo, closes)) = automatic {
        let checked = crate::guard::Checked::new(gh, crate::guard::Guard::new(bus, lock));
        let eligible = async {
            if current_main(&checked, &request.full).await? != main {
                return Ok(false);
            }
            let clear = crate::tier::auto_land_block(
                &checked,
                settings,
                repo,
                request.number,
                &request.head,
                bus,
                closes,
            )
            .await?
            .is_none();
            Ok::<_, Error>(clear && current_main(&checked, &request.full).await? == main)
        }
        .await;
        if !matches!(eligible, Ok(true)) {
            if let Err(e) = eligible
                && crate::guard::not_github(&e)
            {
                return Err(e);
            }
            return Ok((
                Submission::new(Asked::Done(Merge::Refused {
                    why: "automatic landing labels or target changed".into(),
                    stop: None,
                })),
                approval_id,
            ));
        }
    }
    let asked = submit(gh, request).await?;
    Ok((asked, approval_id))
}

pub(crate) async fn retire_stale_approval<G: Gh>(
    gh: &G,
    request: &MergeRequest,
    lock: Option<&crate::lock::LandLock>,
    approval_id: Option<u64>,
    result: &Merge,
) -> Result<()> {
    if !matches!(result, Merge::Merged { .. })
        && let Some(id) = approval_id
    {
        read_target(gh, request, lock, Some(id)).await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn approve_and_merge<G: Gh>(
    gh: &G,
    target: &MergeRequest,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    deadline: Instant,
    every: Duration,
) -> Result<Merge> {
    let (asked, id) = approved_request(gh, target, main, bus, lock, None).await?;
    let result = match asked.asked {
        Asked::Done(m) => m,
        Asked::Accepted { uuid, last } => {
            poll(
                gh,
                bus,
                &target.full,
                target.number,
                &uuid,
                last,
                deadline,
                every,
            )
            .await
        }
    };
    retire_stale_approval(gh, target, lock, id, &result).await?;
    Ok(result)
}

/// Merge `full` (`owner/name`) #`number` at `head`, polling every `every` until `deadline`:
/// [`submit`], then [`poll`] with no hold read. Never an error: what the request came to,
/// for the intent ([`Merge`]).
#[cfg(test)]
async fn merge<G: Gh>(
    gh: &G,
    full: &str,
    number: u64,
    head: &str,
    deadline: Instant,
    every: Duration,
) -> Merge {
    match submit(gh, &MergeRequest::new(full, number, head).unwrap())
        .await
        .map(|s| s.asked)
    {
        Ok(Asked::Done(m)) => m,
        Ok(Asked::Accepted { uuid, last }) => {
            poll(gh, None, full, number, &uuid, last, deadline, every).await
        }
        Err(e) => Merge::NoAnswer {
            why: bounded(&e.to_string()),
            stop: None,
        },
    }
}

/// The merge request itself, `PUT pulls/N/merge-async`. A refusal is GitHub's answer to it
/// with HTTP 4xx, the status as `gh` reports GitHub's (not a status quoted in a message);
/// only HTTP 409 naming our own pending request (this head, a merge commit) is adopted, and
/// only as pending: what else its body says is not that request's result, which only its
/// poll gives. Through the controller transport: `Err` when the lease or the hold stops it
/// before it is sent; nothing is sent then.
async fn submit<G: Gh>(gh: &G, target: &MergeRequest) -> Result<Submission> {
    let head = target.head.as_str();
    let done = |m| Ok(Submission::new(Asked::Done(m)));
    let out = match gh.landing_write(target, LandingWrite::Merge).await {
        Ok(out) => out,
        // Stopped by the check before the call: not sent.
        // Or the guard's hub read failed: not sent either.
        Err(e) if crate::guard::not_github(&e) || matches!(e, Error::Auth(_)) => return Err(e),
        // `gh` did not start, or gave no answer in time: the request may have left.
        Err(e) => {
            return done(Merge::NoAnswer {
                why: "controller merge request got no answer".into(),
                stop: Stop::of(&e),
            });
        }
    };
    let answer: Option<Value> = serde_json::from_str(out.stdout.trim()).ok();
    let code = (!out.ok).then(|| http_status(&out.stderr)).flatten();
    let answered_4xx = code.is_some_and(|c| (400..500).contains(&c));
    let v = match answer {
        Some(v) if out.ok => v,
        // HTTP 409: a merge request is already pending; its uuid and options are the body.
        Some(v) if code == Some(409) && detail(&v, "uuid").is_some() => {
            let sha = detail(&v, "expected_head_sha").unwrap_or("");
            let method = detail(&v, "merge_method").unwrap_or("");
            if sha != head
                || method != "merge"
                || detail(&v, "merge_action") != Some("direct_merge")
                || v["details"].get("bypass_rules").is_some_and(|v| v != false)
            {
                return done(Merge::Refused {
                    why: "another merge request is pending with different landing options".into(),
                    stop: None,
                });
            }
            // Ours, pending: polled for its result, never decided from this body.
            let Some(id) = request_id(&v).map(String::from) else {
                return done(Merge::Pending {
                    uuid: None,
                    why: "already pending with no details.uuid suitable for polling".into(),
                    stop: None,
                });
            };
            return Ok(Submission::new(Asked::Accepted {
                uuid: id,
                last: "pending (already requested)".into(),
            }));
        }
        _ if !out.ok => {
            let why = code
                .map(|c| format!("controller merge request: HTTP {c}"))
                .unwrap_or_else(|| "controller merge request failed".into());
            let stop = match refusal(&out, &why) {
                Err(e) => Stop::of(&e),
                _ if code == Some(429) => Some(Stop::RateLimited(why.clone())),
                _ => None,
            };
            return done(if answered_4xx {
                Merge::Refused { why, stop }
            } else {
                // EOF, a timeout, 5xx, no status or an unclear one: the request may be in.
                Merge::NoAnswer { why, stop }
            });
        }
        // Accepted (a success) without an answer to read: GitHub may be merging it.
        _ => {
            return done(Merge::Pending {
                uuid: None,
                why: "accepted, the answer is not JSON".into(),
                stop: None,
            });
        }
    };
    let id = request_id(&v).map(String::from);
    if out.ok && status(&v).is_empty() {
        return done(Merge::Pending {
            uuid: id,
            why: "accepted with no status".into(),
            stop: None,
        });
    }
    // A success that says `failed` with an id: the request was accepted as that id, and
    // only a poll of it says it failed (row 6; row 2 is a 4xx only: r5's finding 8 on #257).
    if status(&v) == "failed" {
        let why = failure_reason(&v);
        let asked = match id {
            Some(uuid) => Asked::Accepted {
                uuid,
                last: why.clone(),
            },
            None => Asked::Done(Merge::Pending {
                uuid: None,
                why: format!("{why}, with no id to tie it to the request"),
                stop: None,
            }),
        };
        return Ok(Submission {
            asked,
            failure: Some(why),
        });
    }
    if let Some(end) = terminal(&v, id.as_deref(), false) {
        return done(end);
    }
    let Some(id) = id else {
        return done(Merge::Pending {
            uuid: None,
            why: "accepted with no details.uuid suitable for polling".into(),
            stop: None,
        });
    };
    Ok(Submission::new(Asked::Accepted {
        uuid: id,
        last: safe_status(&v).into(),
    }))
}

/// Ask about the accepted request `id` every `every` until `deadline`. With the hub, the
/// hold is read right before each poll (row 13): held, nothing more is asked. Refused
/// credentials or a rate limit stop the poll: pending, with the stop for the caller.
#[allow(clippy::too_many_arguments)]
pub async fn poll<G: Gh>(
    gh: &G,
    bus: Option<&hgl_ai_bus::Bus>,
    full: &str,
    number: u64,
    id: &str,
    last: String,
    deadline: Instant,
    every: Duration,
) -> Merge {
    poll_on(
        gh,
        bus,
        full,
        number,
        id,
        last,
        PollSchedule::Until { deadline, every },
    )
    .await
}

pub(crate) enum PollSchedule {
    Until {
        deadline: Instant,
        every: Duration,
    },
    #[cfg(test)]
    Ticks(std::ops::Range<usize>),
}

#[cfg(test)]
tokio::task_local! {
    // Script poll opportunities without advancing the live JetStream client's clock.
    pub(crate) static POLL_TICKS: std::cell::RefCell<std::ops::Range<usize>>;
}

impl PollSchedule {
    async fn next(&mut self) -> bool {
        match self {
            Self::Until { deadline, every } => {
                let now = Instant::now();
                if now >= *deadline {
                    return false;
                }
                #[cfg(test)]
                if let Ok(next) = POLL_TICKS.try_with(|ticks| ticks.borrow_mut().next().is_some()) {
                    return next;
                }
                tokio::time::sleep((*every).min(*deadline - now)).await;
                true
            }
            #[cfg(test)]
            Self::Ticks(ticks) => ticks.next().is_some(),
        }
    }
}

pub(crate) async fn poll_on<G: Gh>(
    gh: &G,
    bus: Option<&hgl_ai_bus::Bus>,
    full: &str,
    number: u64,
    id: &str,
    mut last: String,
    mut schedule: PollSchedule,
) -> Merge {
    let poll = format!("repos/{full}/pulls/{number}/merge-async/{id}");
    let pending = |why: String, stop: Option<Stop>| Merge::Pending {
        uuid: Some(id.to_string()),
        why,
        stop,
    };
    while schedule.next().await {
        if let Some(b) = bus {
            match crate::intent::hold_now(b).await {
                Ok(Some(until)) => {
                    return Merge::Held {
                        uuid: id.to_string(),
                        until,
                    };
                }
                Ok(None) => {}
                // The hold cannot be read: not asked about; the request may be in.
                Err(e) => {
                    return pending(
                        format!("{poll}: the hold not read ({})", bounded(&e.to_string())),
                        None,
                    );
                }
            }
        }
        match exec::get(gh, &poll).await {
            Ok(v) => match terminal(&v, Some(id), true) {
                Some(done) => return done,
                None => last = safe_status(&v).into(),
            },
            // Stopped before the call: not asked. A hold is HOLD; a lost lease leaves the
            // request as it is, for its next holder.
            Err(Error::Held { until, .. }) => {
                return Merge::Held {
                    uuid: id.to_string(),
                    until,
                };
            }
            Err(e @ (Error::LeaseLost(_) | Error::Bus(_))) => {
                return pending(format!("{poll}: {}", bounded(&e.to_string())), None);
            }
            // Not retried: waiting does not cure them; the merge may still happen.
            Err(e @ (Error::Auth(_) | Error::RateLimited(_))) => {
                return pending(
                    if matches!(e, Error::Auth(_)) {
                        "merge poll credentials refused"
                    } else {
                        "merge poll rate limited"
                    }
                    .into(),
                    Stop::of(&e),
                );
            }
            // A 5xx, a timeout, an unreadable answer: asked again.
            Err(e) => {
                last = exec::http_status(&e.to_string())
                    .map(|c| format!("status unreadable (HTTP {c})"))
                    .unwrap_or_else(|| "status unreadable".into())
            }
        }
    }
    pending(format!("{poll}: {last} at the deadline"), None)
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

    async fn run(gh: &FakeGh, d: Duration) -> Merge {
        merge(gh, "o/r", 7, HEAD, soon(d), MS).await
    }

    fn merged_as(uuid: Option<&str>) -> Merge {
        Merge::Merged {
            uuid: uuid.map(String::from),
        }
    }

    #[tokio::test]
    async fn merge_put_pins_the_head_and_obeys_rules() {
        let gh = accepted().once(POLL, &pending()).on(
            POLL,
            &answer("merged", "{\"message\":\"m\",\"sha\":\"abc\"}"),
        );
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await,
            merged_as(Some("u-1"))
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
                .fail(PUT, "gh: head changed (HTTP 422)");
            assert!(matches!(
                approve_and_merge(&gh, &target, OTHER, None, None, soon(MS), MS)
                    .await
                    .unwrap(),
                Merge::Refused { .. }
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
            Merge::Refused {
                why: "owner has requested changes on this pull request".into(),
                stop: None
            }
        );
        assert_eq!(calls(&gh, "-X"), 0);
    }

    #[tokio::test]
    async fn a_predecessor_opened_since_the_gate_prevents_merge_dispatch() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        let peer = "c".repeat(40);
        let gh = FakeGh::default()
            .on(
                "/reviews?",
                &json!([{"user":{"login":"o"}, "state":"APPROVED", "commit_id":HEAD}]).to_string(),
            )
            .on(
                "pulls?state=open",
                &json!([{"number":8, "head":{"sha":peer}}]).to_string(),
            )
            .on(
                &format!("compare/{OTHER}...{HEAD}"),
                &json!({"ahead_by":2,"commits":[{"sha":peer},{"sha":HEAD}]}).to_string(),
            );
        let (submission, _) = approved_request(&gh, &target, OTHER, None, None, None)
            .await
            .unwrap();
        assert!(
            matches!(submission.asked, Asked::Done(Merge::Refused { why, .. }) if why == "stacked on #8 (not landed)")
        );
        assert_eq!(calls(&gh, "-X PUT"), 0);
    }

    #[tokio::test]
    async fn owner_signoff_requires_a_current_explicit_owner_approval() {
        let target = MergeRequest::new("o/r", 7, HEAD).unwrap();
        for (login, commit, body, accepted) in [
            ("o", HEAD, "agreed", true),
            ("other", HEAD, "agreed", false),
            ("o", OTHER, "agreed", false),
            ("o", HEAD, APPROVAL_BODY, false),
        ] {
            let gh = FakeGh::default().on(
                "/reviews?",
                &json!([{"user":{"login":login},"commit_id":commit,"state":"APPROVED","body":body}]).to_string(),
            );
            assert_eq!(owner_signoff(&gh, &target).await.unwrap(), accepted);
        }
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
        assert!(matches!(result, Merge::Refused { .. }));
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

    #[test]
    fn failed_status_bounds_and_redacts_message_and_code() {
        let details = json!({
            "reason_code": "RULE\nDENIED token=hidden-code",
            "message": format!("review required\r\n\x1b[2J Bearer {} {}", "synthetic".repeat(4), "é".repeat(500))
        });
        let reason = failure_reason(&json!({"details":details}));
        assert!(reason.starts_with(r"asynchronous merge failed [RULE\nDENIED [redacted]]: review required\r\n\u{1b}[2J [redacted] "));
        assert_eq!(
            failure_reason(&json!({"details": {"code": 17}})),
            "asynchronous merge failed [17]"
        );
        assert!(reason.ends_with('…'));
        assert!(reason.len() <= SHOWN);
        assert!(!reason.contains(char::is_control));
        for details in [
            json!({}),
            json!({"message":null}),
            json!({"message":"  "}),
            json!({"message":42}),
        ] {
            assert_eq!(failure_reason(&json!({"details":details})), FAILED);
        }
        assert_eq!(
            failure_reason(&json!({"details":{"code":"REVIEW_REQUIRED"}})),
            "asynchronous merge failed [REVIEW_REQUIRED]"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_answers() {
        let gh = accepted().on(POLL, &answer("failed", "{\"message\":\"Merge conflict\"}"));
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await,
            Merge::Failed {
                uuid: "u-1".into(),
                why: "asynchronous merge failed: Merge conflict".into(),
                polled: true,
            }
        );
        // r5 on #241, finding 7: queued is no failure; a queued request may still merge.
        let gh = accepted().on(POLL, &answer("enqueued", "{\"message\":\"q\"}"));
        let m = run(&gh, Duration::from_secs(5)).await;
        assert!(
            matches!(&m, Merge::Pending { uuid: Some(u), why, stop: None } if u == "u-1" && why.contains("merge queue")),
            "{m:?}"
        );
        assert!(m.may_be_in());
        // r5 on #241, finding 8: a success whose body says failed with no id ties to no
        // accepted request: pending, never a refusal.
        let gh = FakeGh::default().on(
            PUT,
            "{\"status\":\"failed\",\"details\":{\"message\":\"no\"}}",
        );
        let m = run(&gh, MS).await;
        assert!(matches!(&m, Merge::Pending { uuid: None, .. }), "{m:?}");
        // An unknown status is not a refusal: GitHub may still merge it, so it is asked
        // again until the deadline.
        let gh = accepted().on(POLL, &answer("cancelled", "{\"message\":\"x\"}"));
        let m = run(&gh, Duration::from_millis(30)).await;
        assert!(
            matches!(&m, Merge::Pending { uuid: Some(u), why, .. } if u == "u-1" && why.contains("unknown status at the deadline")),
            "{m:?}"
        );
        assert!(calls(&gh, POLL) > 1);
        // Already merged (HTTP 200): no poll.
        let gh = FakeGh::default().on(PUT, &answer("merged", "{\"message\":\"m\"}"));
        assert_eq!(run(&gh, MS).await, merged_as(None));
        assert_eq!(calls(&gh, POLL), 0);
        // Refused before acceptance (HTTP 400, a draft).
        let gh = FakeGh::default().fail(PUT, "gh: Pull request is a draft (HTTP 400)");
        assert!(
            matches!(run(&gh, MS).await, Merge::Refused { why, stop: None } if why.contains("HTTP 400"))
        );
        // Refused credentials and a rate limit on the request are refusals (GitHub
        // answered 4xx), the caller's to stop on.
        let gh = FakeGh::default().fail(PUT, "gh: Bad credentials (HTTP 401)");
        assert!(matches!(
            run(&gh, MS).await,
            Merge::Refused {
                stop: Some(Stop::Auth(_)),
                ..
            }
        ));
        let gh = FakeGh::default().fail(PUT, "gh: API rate limit exceeded (HTTP 403)");
        assert!(matches!(
            run(&gh, MS).await,
            Merge::Refused {
                stop: Some(Stop::RateLimited(_)),
                ..
            }
        ));
        let gh = FakeGh::default().fail(
            PUT,
            "HTTP 405: Pull Request is not mergeable (https://api.github.com/x)",
        );
        assert!(matches!(
            run(&gh, MS).await,
            Merge::Refused { stop: None, .. }
        ));
    }

    /// The addendum on #123, change 1 (r6 on #220): only a 4xx answer read is a refusal.
    /// A nonzero exit with no HTTP status (EOF, a reset, a timeout), 5xx, or a run that did
    /// not happen is no answer: the request may be in.
    #[tokio::test]
    async fn no_answer_is_not_a_refusal() {
        for stderr in [
            "Put \"https://api.github.com/repos/o/r/pulls/7/merge-async\": EOF",
            "Put \"https://api.github.com/repos/o/r/pulls/7/merge-async\": unexpected EOF",
            "read tcp 10.0.0.1:5000->140.82.1.1:443: read: connection reset by peer",
            "gh: Server Error (HTTP 502)",
            "HTTP 503: Service Unavailable (https://api.github.com/x)",
            "",
            "gh: request failed: rate limit exceeded",
        ] {
            let gh = FakeGh::default().fail(PUT, stderr);
            let m = run(&gh, MS).await;
            assert!(matches!(&m, Merge::NoAnswer { .. }), "{stderr}: {m:?}");
            assert!(m.may_be_in(), "{stderr}");
            assert_eq!(calls(&gh, POLL), 0);
        }
        // A rate limit with no HTTP status read: no answer, still the caller's to stop on.
        let gh = FakeGh::default().fail(PUT, "gh: request failed: rate limit exceeded");
        assert!(matches!(
            run(&gh, MS).await,
            Merge::NoAnswer {
                stop: Some(Stop::RateLimited(_)),
                ..
            }
        ));
        // `gh` gave no answer at all (no rule here, as a run that did not start or timed out).
        let m = run(&FakeGh::default(), MS).await;
        assert!(matches!(&m, Merge::NoAnswer { stop: None, .. }), "{m:?}");
    }

    /// GitHub's text in a line is bounded and cut on a character, never at a byte: a 409
    /// body naming a long non-ASCII head and method, a long refusal message.
    #[tokio::test]
    async fn answers_shown_are_bounded() {
        let body = format!(
            "{{\"details\":{{\"uuid\":\"u-9\",\"expected_head_sha\":\"{}\",\"merge_method\":\"{}\"}}}}",
            "é".repeat(300),
            "ü".repeat(500)
        );
        let gh = refused(FakeGh::default(), PUT, &body, "gh: busy (HTTP 409)");
        match run(&gh, MS).await {
            Merge::Refused { why, stop: None } => {
                assert!(why.chars().count() < 400, "{why}");
                assert!(!why.contains(['é', 'ü']), "{why}");
            }
            m => panic!("{m:?}"),
        }
        let long = format!("gh: {} (HTTP 422)", "ø".repeat(5000));
        let gh = FakeGh::default().fail(PUT, &long);
        match run(&gh, MS).await {
            Merge::Refused { why, .. } => assert!(why.chars().count() <= SHOWN + 3, "{why}"),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn the_http_status_read() {
        assert_eq!(http_status("gh: Not Found (HTTP 404)"), Some(404));
        assert_eq!(
            http_status("HTTP 422: Validation Failed (https://x)"),
            Some(422)
        );
        // Lines that disagree: no status read (r5 on #241, finding 8).
        assert_eq!(http_status("gh: x (HTTP 409)\ngh: y (HTTP 502)"), None);
        assert_eq!(http_status("gh: x (HTTP 409)\ngh: y (HTTP 409)"), Some(409));
        // A status quoted inside a message is not GitHub's answer.
        assert_eq!(
            http_status("HTTP 503: upstream returned HTTP 404 (https://api.github.com/x)"),
            Some(503)
        );
        assert_eq!(http_status("gh: upstream returned HTTP 404"), None);
        assert_eq!(
            http_status("gh: upstream said (HTTP 404) (HTTP 503)"),
            Some(503)
        );
        assert_eq!(http_status("HTTP 503: upstream (HTTP 404)"), None);
        assert_eq!(http_status("gh: é (HTTP 404)"), Some(404));
        assert_eq!(http_status("Put \"https://api.github.com/x\": EOF"), None);
        assert_eq!(http_status("HTTP 4044"), None);
        assert_eq!(http_status("XHTTP 404"), None);
        assert_eq!(http_status("HTTP 40"), None);
        assert_eq!(http_status("HTTP é404"), None);
    }

    #[tokio::test]
    async fn transient_poll_failures_are_asked_again() {
        let gh = accepted()
            .push_fail_once(POLL, "gh: Server Error (HTTP 502)")
            .on(POLL, &answer("merged", "{\"message\":\"m\"}"));
        assert_eq!(
            run(&gh, Duration::from_secs(5)).await,
            merged_as(Some("u-1"))
        );
        assert_eq!(calls(&gh, POLL), 2);
        // r5 on #241, finding 9: refused credentials and a rate limit stop the poll; the
        // merge may still happen: pending, the stop typed for the caller.
        let gh = accepted().fail(POLL, "gh: Bad credentials (HTTP 401)");
        let m = run(&gh, Duration::from_secs(5)).await;
        assert!(
            matches!(&m, Merge::Pending { why, stop: Some(Stop::Auth(_)), .. } if why.contains("credentials")),
            "{m:?}"
        );
        assert_eq!(calls(&gh, POLL), 1);
        let gh = accepted().fail(POLL, "gh: API rate limit exceeded (HTTP 403)");
        let m = run(&gh, Duration::from_secs(5)).await;
        assert!(
            matches!(
                &m,
                Merge::Pending {
                    uuid: Some(_),
                    stop: Some(Stop::RateLimited(_)),
                    ..
                }
            ),
            "{m:?}"
        );
        assert_eq!(calls(&gh, POLL), 1);
    }

    /// r5 on #241, findings 8 and 9: only HTTP 409 adopts a pending request; HTTP 429 is a
    /// rate limit; a status quoted in a 5xx message is no refusal; a stop's text is bounded.
    #[tokio::test]
    async fn statuses_are_read_as_github_answered() {
        // A 403 whose body names our pending request: a refusal, not adopted, not polled.
        let busy = "gh: API rate limit exceeded (HTTP 403)";
        let gh = refused(FakeGh::default(), PUT, &pending(), busy).on(POLL, &pending());
        let m = run(&gh, Duration::from_secs(5)).await;
        assert!(
            matches!(
                &m,
                Merge::Refused {
                    stop: Some(Stop::RateLimited(_)),
                    ..
                }
            ),
            "{m:?}"
        );
        assert_eq!(calls(&gh, POLL), 0);
        let gh = FakeGh::default().fail(
            PUT,
            "HTTP 429: Too Many Requests (https://api.github.com/x)",
        );
        let m = run(&gh, MS).await;
        assert!(
            matches!(
                &m,
                Merge::Refused {
                    stop: Some(Stop::RateLimited(_)),
                    ..
                }
            ),
            "{m:?}"
        );
        let gh = FakeGh::default().fail(
            PUT,
            "HTTP 503: upstream returned HTTP 404 (https://api.github.com/x)",
        );
        let m = run(&gh, MS).await;
        assert!(matches!(&m, Merge::NoAnswer { .. }), "{m:?}");
        let long = format!("gh: rate limit {} (HTTP 403)", "x".repeat(5000));
        let gh = FakeGh::default().fail(PUT, &long);
        match run(&gh, MS).await {
            Merge::Refused {
                stop: Some(s), why, ..
            } => {
                let e = s.into_error().to_string();
                assert!(
                    e.len() < 400 && why.len() < 400,
                    "{} {}",
                    e.len(),
                    why.len()
                );
            }
            m => panic!("{m:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_at_the_deadline() {
        let gh = accepted().on(POLL, &pending());
        let start = Instant::now();
        let d = Duration::from_secs(10);
        let m = merge(&gh, "o/r", 7, HEAD, start + d, Duration::from_secs(3)).await;
        assert!(
            matches!(&m, Merge::Pending { uuid: Some(_), why, .. } if why.contains("pending at the deadline")),
            "{m:?}"
        );
        // Sleeps of 3, 3, 3, then 1 (clamped): four polls, ending at the deadline exactly.
        assert_eq!(calls(&gh, POLL), 4);
        assert_eq!(Instant::now() - start, d);
        // A poll that keeps failing ends pending too, saying why.
        let gh = accepted().fail(POLL, "gh: Server Error (HTTP 502)");
        let m = merge(&gh, "o/r", 7, HEAD, soon(d), Duration::from_secs(3)).await;
        assert!(
            matches!(&m, Merge::Pending { why, .. } if why.contains("HTTP 502")),
            "{m:?}"
        );
        // Accepted with no uuid: pending, never polled blindly.
        let gh = FakeGh::default().on(PUT, "{\"status\":\"pending\",\"details\":{}}");
        assert!(
            matches!(run(&gh, d).await, Merge::Pending { uuid: None, why, .. } if why.contains("no details.uuid"))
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
            let m = run(&gh, MS).await;
            assert!(
                matches!(&m, Merge::Pending { why, .. } if why.contains("accepted")),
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
            run(&gh, Duration::from_secs(5)).await,
            merged_as(Some("u-1"))
        );
        assert_eq!(calls(&gh, POLL), 1);
        for (sha, method) in [(OTHER, "merge"), (HEAD, "squash")] {
            let gh = refused(FakeGh::default(), PUT, &pending_at(sha, method), busy);
            let m = run(&gh, Duration::from_secs(5)).await;
            assert!(
                matches!(&m, Merge::Refused { why, .. } if why.contains("another merge request is pending")),
                "{m:?}"
            );
            assert_eq!(calls(&gh, POLL), 0, "not polled");
        }
    }

    #[tokio::test]
    async fn a_matching_pending_request_with_an_unusable_id_stays_pending() {
        let reply = pending().replace("u-1", "invalid/id");
        let gh = refused(FakeGh::default(), PUT, &reply, "gh: busy (HTTP 409)");
        let m = run(&gh, MS).await;
        assert!(matches!(m, Merge::Pending { uuid: None, .. }), "{m:?}");
        assert_eq!(calls(&gh, "merge-async/"), 0);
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
        .await;
        assert_eq!(m, merged_as(Some("u-1")));
        assert_eq!(calls(&gh, POLL), 2);
    }

    #[tokio::test]
    async fn dry_run_refuses_it() {
        let gh = crate::exec::ReadOnly(accepted());
        assert!(matches!(
            merge(&gh, "o/r", 7, HEAD, soon(MS), MS).await,
            Merge::NoAnswer { .. }
        ));
        assert!(gh.0.calls().is_empty());
    }
}
