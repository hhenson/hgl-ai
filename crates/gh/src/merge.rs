//! Merging a pull request at its exact head, through the one path that serves every pull
//! request (#21): `PUT pulls/N/merge-async` with the head's `sha`, a merge commit, a direct
//! merge (not a queue) and the ruleset bypass (`merge_by_admin`), then
//! `GET merge-async/{uuid}` until it reports `merged` or `failed`. It is the API GitHub
//! requires for a stacked pull request; for one, it also merges the open pull requests
//! below it, which the gate rules out by requiring the base `main`. Whether the pull
//! request merged is read back from it by the caller.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::exec::{self, Gh};
use crate::guard::Guard;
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
            Error::Auth(m) => Some(Stop::Auth(bounded(m))),
            Error::RateLimited(m) => Some(Stop::RateLimited(bounded(m))),
            _ => None,
        }
    }
    /// The stop of a failed run: its error's, or a rate limit for HTTP 429.
    fn of_run(e: &Error, code: Option<u16>) -> Option<Stop> {
        Stop::of(e)
            .or_else(|| (code == Some(429)).then(|| Stop::RateLimited(bounded(&e.to_string()))))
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

/// What the merge request itself came to ([`request`]): an end, or accepted as `uuid`, to
/// be recorded before it is polled ([`poll`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    Done(Merge),
    Accepted { uuid: String, last: String },
}

/// The request's body: `bypass_rules` is a JSON boolean (`-f` would send the string).
pub fn body(head: &str) -> Value {
    json!({
        "sha": head,
        "merge_method": "merge",
        "merge_action": "direct_merge",
        "bypass_rules": true,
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

/// What the answer says (`details.message`), else the answer itself, bounded.
fn message(v: &Value) -> String {
    let m = detail(v, "message")
        .map(String::from)
        .unwrap_or_else(|| v.to_string());
    bounded(&m)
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
            let why = format!("asynchronous merge failed: {}", message(v));
            Some(match uuid {
                Some(u) => Merge::Failed {
                    uuid: u.to_string(),
                    why,
                    polled,
                },
                None => pending(format!("{why}, with no id to tie it to the request")),
            })
        }
        "enqueued" => Some(pending(format!(
            "added to a merge queue, not merged directly; it may still merge: {}",
            message(v)
        ))),
        _ => None,
    }
}

/// Merge `full` (`owner/name`) #`number` at `head`, polling every `every` until `deadline`:
/// [`request`], then [`poll`] with no hold read. Never an error: what the request came to,
/// for the intent ([`Merge`]).
pub async fn merge<G: Gh>(
    gh: &G,
    full: &str,
    number: u64,
    head: &str,
    deadline: Instant,
    every: Duration,
) -> Merge {
    match request(gh, &Guard::new(None, None), full, number, head).await {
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
/// poll gives. Sent through `g` ([`Guard`]): `Err` when the lease or the hold stops it
/// before it is sent; nothing is sent then.
pub async fn request<G: Gh>(
    gh: &G,
    g: &Guard<'_>,
    full: &str,
    number: u64,
    head: &str,
) -> Result<Asked> {
    let path = format!("repos/{full}/pulls/{number}/merge-async");
    let done = |m| Ok(Asked::Done(m));
    let (out, shown) = match g.gh_send_json(gh, "PUT", &path, &body(head)).await? {
        Ok(r) => r,
        // Stopped by the check before the call: not sent.
        // Or the guard's hub read failed: not sent either.
        Err(e) if crate::guard::not_github(&e) => return Err(e),
        // `gh` did not start, or gave no answer in time: the request may have left.
        Err(e) => {
            return done(Merge::NoAnswer {
                why: bounded(&format!("{path}: {e}")),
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
            if sha != head || method != "merge" {
                return done(Merge::Refused {
                    why: format!(
                        "another merge request is pending (head {}, method {}), not this one at {}",
                        sha.chars().take(8).collect::<String>(),
                        if method.is_empty() {
                            "none".to_string()
                        } else {
                            bounded(method)
                        },
                        crate::short(head)
                    ),
                    stop: None,
                });
            }
            // Ours, pending: polled for its result, never decided from this body.
            let Some(id) = detail(&v, "uuid").map(String::from) else {
                unreachable!("matched with a uuid");
            };
            return Ok(Asked::Accepted {
                uuid: id,
                last: "pending (already requested)".into(),
            });
        }
        _ if !out.ok => {
            let e = exec::failure(shown, &out);
            let why = bounded(&e.to_string());
            let stop = Stop::of_run(&e, code);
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
                why: format!(
                    "{path}: accepted, the answer is not JSON: {}",
                    bounded(out.stdout.trim())
                ),
                stop: None,
            });
        }
    };
    let id = detail(&v, "uuid").map(String::from);
    if out.ok && status(&v).is_empty() {
        return done(Merge::Pending {
            uuid: id,
            why: format!(
                "{path}: accepted with no status: {}",
                bounded(&v.to_string())
            ),
            stop: None,
        });
    }
    // A success that says `failed` with an id: the request was accepted as that id, and
    // only a poll of it says it failed (row 6; row 2 is a 4xx only: r5's finding 8 on #257).
    if status(&v) == "failed"
        && let Some(id) = &id
    {
        return Ok(Asked::Accepted {
            uuid: id.clone(),
            last: format!("failed in the request's answer ({})", message(&v)),
        });
    }
    if let Some(end) = terminal(&v, id.as_deref(), false) {
        return done(end);
    }
    let Some(id) = id else {
        return done(Merge::Pending {
            uuid: None,
            why: format!(
                "accepted with no details.uuid to poll: {}",
                bounded(&v.to_string())
            ),
            stop: None,
        });
    };
    Ok(Asked::Accepted {
        uuid: id,
        last: bounded(&status(&v)),
    })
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
    mut last: String,
    deadline: Instant,
    every: Duration,
) -> Merge {
    let poll = format!("repos/{full}/pulls/{number}/merge-async/{id}");
    let pending = |why: String, stop: Option<Stop>| Merge::Pending {
        uuid: Some(id.to_string()),
        why,
        stop,
    };
    loop {
        let now = Instant::now();
        if now >= deadline {
            return pending(format!("{poll}: {last} at the deadline"), None);
        }
        tokio::time::sleep(every.min(deadline - now)).await;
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
                None => last = bounded(&status(&v)),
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
                return pending(format!("{poll}: {}", bounded(&e.to_string())), Stop::of(&e));
            }
            // A 5xx, a timeout, an unreadable answer: asked again.
            Err(e) => last = format!("unreadable ({})", bounded(&e.to_string())),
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
                "{{\"uuid\":\"u-1\",\"message\":\"accepted\",\"merge_method\":\"{method}\",\"merge_action\":\"direct_merge\",\"expected_head_sha\":\"{sha}\",\"bypass_rules\":true}}"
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
    async fn one_call_with_the_bypass_as_a_boolean() {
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
        assert_eq!(
            sent["bypass_rules"],
            Value::Bool(true),
            "a boolean, not \"true\""
        );
    }

    #[tokio::test]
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
            matches!(&m, Merge::Pending { uuid: Some(u), why, .. } if u == "u-1" && why.contains("cancelled at the deadline")),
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
                assert!(
                    why.contains("éééééééé,") || why.contains("head éééééééé"),
                    "{why}"
                );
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
