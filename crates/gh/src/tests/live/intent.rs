//! hgl-ai#123, part 2: the intent's state table ([`crate::intent`]) against a live hub, one
//! test per row or probe, GitHub scripted.

use super::*;
use crate::exec::Output;
use crate::gate::Kind as G;
use crate::intent::Lander;
use crate::progress::Progress;

const EOF: &str = "Put \"https://api.github.com/repos/o/alpha/pulls/7/merge-async\": EOF";
const PENDING: &str =
    "{\"status\":\"pending\",\"details\":{\"uuid\":\"u-1\",\"merge_method\":\"merge\"}}";

fn answer(ok: bool, stdout: &str, stderr: &str) -> Output {
    Output {
        ok,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

/// `alpha#7` at `HEAD`, the gate allowing: the entry read open, the merge request answering
/// `put`, its poll (`u-1`) answering `poll`, every read of the pull request after the entry
/// answering `after`.
fn scripted(put: Output, poll: Option<&str>, after: &str) -> FakeGh {
    let gh = entry_reads_gh(1, |g| g);
    {
        let mut rules = gh.rules.lock().unwrap();
        for r in rules.iter_mut().filter(|r| r.0 == "pulls/7" && !r.2) {
            r.1.stdout = after.into();
        }
        rules.insert(0, ("pulls/7/merge-async --input".into(), put, false));
        if let Some(p) = poll {
            rules.insert(0, ("merge-async/u-1".into(), answer(true, p, ""), false));
        }
    }
    gh
}

/// GitHub after a late merge: every read of the pull request shows it merged as intended.
fn merged_late() -> FakeGh {
    entry_reads_gh(0, |g| g)
}

fn open() -> String {
    fixture("pr-open.json")
}

fn opts(by: Lander) -> land::LandOpts {
    land::LandOpts {
        timeout: Duration::ZERO,
        gate: crate::gate::Opts {
            by,
            merge_poll_ticks: Some(1),
            ..crate::gate::Opts::default()
        },
        ..land::LandOpts::default()
    }
}

async fn setup() -> Option<(Hub, Bus, crate::Settings)> {
    let h = hub()?;
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    Some((h, b, s))
}

async fn record(b: &Bus) -> Option<Progress> {
    crate::progress::read(b, "alpha", 7).await.unwrap()
}

async fn put(b: &Bus, p: &Progress) {
    crate::progress::put_for_test(b, "alpha", 7, p)
        .await
        .unwrap();
}

async fn logged(b: &Bus) -> usize {
    b.state_get(state::KEY_LANDED)
        .await
        .unwrap()
        .map_or(0, |e| e.value.lines().count())
}

/// The late merge finished once: one `landed.log` line, the notes once, the record gone;
/// the same command again finds it landed and adds nothing.
async fn lands_once(b: &Bus, s: &crate::Settings, by: Lander) {
    let gh = merged_late();
    let l = land::merge_once(&gh, s, b, "alpha", 7, HEAD, &opts(by))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Resumed, "{}", l.outcome.line);
    assert_eq!(posts(&gh, "merge-async"), 0, "not merged again");
    assert_eq!(logged(b).await, 1);
    let notes = landed_notes(b).await;
    assert!(!notes.is_empty());
    assert!(record(b).await.is_none());
    let l = land::merge_once(&merged_late(), s, b, "alpha", 7, HEAD, &opts(by))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::AlreadyMerged, "{}", l.outcome.line);
    assert_eq!(logged(b).await, 1, "one line");
    assert_eq!(landed_notes(b).await, notes, "the notes once");
}

/// Row 3 (r6's probe 1, the addendum's change 1; r6 on #220): EOF on the merge request is
/// no answer, not a refusal. The intent is kept and `sent`; WAIT. A later refusal keeps it
/// (row 2a), and the late merge lands once.
#[tokio::test]
async fn eof_on_the_request_keeps_the_intent_and_the_late_merge_lands_once() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(answer(false, "", EOF), None, &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
    assert!(l.outcome.line.contains("no answer"), "{}", l.outcome.line);
    let rec = record(&b).await.expect("the intent is kept");
    assert_eq!(
        (rec.head.as_str(), rec.sent, rec.merge()),
        (HEAD, true, None)
    );
    // Row 2a: the next request is refused; it says nothing about the first.
    let busy = "gh: Pull Request is not mergeable (HTTP 405)";
    let gh = scripted(answer(false, "", busy), None, &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(record(&b).await.is_some_and(|p| p.sent), "kept");
    lands_once(&b, &s, Lander::Controller).await;
}

#[tokio::test]
async fn same_patch_survives_interruption_after_dispatch_before_acknowledgement() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let lock = crate::lock::LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    let gh = scripted(answer(true, PENDING, ""), Some(PENDING), &open());
    let target = crate::forge::LandingTarget::new(&s, "alpha", 7, HEAD).unwrap();
    let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
    let main = "0a".repeat(20);
    let mut prior = Progress::intent(HEAD);
    prior.same_patch = true;
    crate::intent::change(
        &b,
        &lock,
        "alpha",
        7,
        &crate::intent::Change::Write(Box::new(prior.clone())),
    )
    .await
    .unwrap();
    let (submission, _) = crate::merge::approved_request_with(
        &forge,
        &target,
        &main,
        Some(&b),
        Some(&lock),
        Some(&prior),
        None,
        None,
        None,
        "",
        &[],
        &[],
    )
    .await
    .unwrap();
    assert!(matches!(
        submission.asked,
        crate::merge::Asked::Accepted { .. }
    ));
    // Stop before intent::sent records the accepted request.
    lock.release().await;
    let pending = record(&b).await.unwrap();
    assert!(!pending.sent && !pending.pre_dispatch && pending.same_patch);

    // The retry sees an exact review and the PR still open. Its refusal
    // cannot change the marker of the first request, which completes late.
    let retry = scripted(
        answer(false, "", "gh: Validation Failed (HTTP 422)"),
        None,
        &open(),
    );
    let out = land::merge_once(&retry, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(out.outcome.kind(), G::Blocked, "{}", out.outcome.line);
    assert_eq!(posts(&retry, "merge-async"), 1);
    assert!(record(&b).await.unwrap().same_patch);
    lands_once(&b, &s, Lander::Controller).await;
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert!(log.contains("same-patch"), "{log}");
}

/// hgl-ai#1935: a recovered pre-dispatch trial E intent records the UUID on its
/// first actual async acceptance, retires on a failed poll, and lets an exact-head
/// review land without inheriting the carry marker. A resumed post-dispatch intent
/// still suppresses the UUID.
#[tokio::test]
async fn recovered_pre_dispatch_trial_e_intent_retires_on_failed_async_poll() {
    let failed = r#"{"status":"failed","details":{"message":"Merge conflict"}}"#;
    // Post-dispatch recovery (pre_dispatch=false, sent=false): a previous dispatch
    // may have reached the forge, so the UUID is not recorded and the intent stays.
    {
        let Some((_h, b, s)) = setup().await else {
            return;
        };
        let mut uncertain = Progress::intent(HEAD);
        uncertain.same_patch = true;
        uncertain.pre_dispatch = false;
        put(&b, &uncertain).await;
        let gh = scripted(answer(true, PENDING, ""), Some(failed), &open());
        let out = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
            .await
            .unwrap();
        assert_eq!(out.outcome.kind(), G::Blocked, "{}", out.outcome.line);
        let kept = record(&b)
            .await
            .expect("uncertain prior dispatch must stay");
        assert!(kept.sent && kept.uuid.is_none() && kept.same_patch);
    }

    // Pre-dispatch recovery (pre_dispatch=true, sent=false): records UUID and retires.
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut prior = Progress::intent(HEAD);
    prior.same_patch = true;
    assert!(prior.pre_dispatch && !prior.sent);
    put(&b, &prior).await;
    let gh = scripted(answer(true, PENDING, ""), Some(failed), &open());
    let out = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(out.outcome.kind(), G::Blocked, "{}", out.outcome.line);
    assert!(record(&b).await.is_none(), "failed poll must retire intent");
    let raw = b.state_get("landing.alpha.7").await.unwrap().unwrap().value;
    let retired: Progress = serde_json::from_str(&raw).unwrap();
    assert!(retired.retired);
    assert_eq!(retired.uuid.as_deref(), Some("u-1"));

    // A later exact-head review lands cleanly with no same-patch carry marker.
    let gh = scripted(
        answer(true, MERGED_ASYNC, ""),
        None,
        &fixture("pr-merged.json"),
    );
    let landed = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(landed.outcome.kind(), G::Merged, "{}", landed.outcome.line);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(!log.contains("same-patch"), "{log}");
}

/// Rows 4 and 2a (r6's probe 2): accepted and still pending; then a retry whose request is
/// rate limited, and one refused 4xx. The intent stays, `sent` with its uuid; the rate
/// limit is the caller's. The late merge lands once.
#[tokio::test]
async fn accepted_then_a_refused_retry_keeps_the_intent() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(answer(true, PENDING, ""), Some(PENDING), &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
    let rec = record(&b).await.unwrap();
    assert_eq!((rec.sent, rec.uuid.as_deref()), (true, Some("u-1")));
    let limit = "gh: API rate limit exceeded for user ID 1. (HTTP 403)";
    let gh = scripted(answer(false, "", limit), None, &open());
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(matches!(r, Err(Error::RateLimited(_))), "{r:?}");
    for refusal in [
        "gh: Pull Request is not mergeable (HTTP 405)",
        "gh: Validation Failed (HTTP 422)",
    ] {
        let gh = scripted(answer(false, "", refusal), None, &open());
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
            .await
            .unwrap();
        assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    }
    let rec = record(&b).await.expect("kept");
    assert_eq!((rec.sent, rec.uuid.as_deref()), (true, Some("u-1")));
    lands_once(&b, &s, Lander::Controller).await;
}

#[tokio::test]
async fn a_hold_at_github_confirmation_retires_the_controller_intent() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut held: serde_json::Value = serde_json::from_str(&open()).unwrap();
    held["labels"] = serde_json::json!([{"name": "HoLd"}]);
    let gh = scripted(answer(true, PENDING, ""), None, &open());
    // Only the privileged confirmation sees the new hold, after the intent write.
    gh.rules
        .lock()
        .unwrap()
        .iter_mut()
        .find(|(pattern, _, _)| pattern.ends_with("-- repos/hhenson/alpha/pulls/7"))
        .unwrap()
        .1
        .stdout = held.to_string();
    let result = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(result.outcome.kind(), G::Blocked, "{}", result.outcome.line);
    assert!(
        result.outcome.line.contains("merge refused") && result.outcome.line.contains("hold label"),
        "{}",
        result.outcome.line
    );
    assert_eq!(posts(&gh, "merge-async"), 0);
    assert!(record(&b).await.is_none());
}

/// A refused new request is deleted. Its confirmed failed poll leaves a diagnostic.
#[tokio::test]
async fn failed_request_retires_the_intent_with_its_reason() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(
        answer(false, "", "gh: Pull Request is not mergeable (HTTP 405)"),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(record(&b).await.is_none(), "row 2");
    // Row 6: a fresh intent whose request GitHub accepted, then failed: retired.
    let failed = "{\"status\":\"failed\",\"details\":{\"message\":\"Merge conflict\"}}";
    let gh = scripted(answer(true, PENDING, ""), Some(failed), &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(
        l.outcome
            .line
            .contains("asynchronous merge failed: Merge conflict"),
        "{}",
        l.outcome.line
    );
    assert!(record(&b).await.is_none(), "row 6");
    let raw = b.state_get("landing.alpha.7").await.unwrap().unwrap().value;
    let retired: Progress = serde_json::from_str(&raw).unwrap();
    assert!(retired.retired);
    assert_eq!(retired.head, HEAD);
    let failure = retired.last_failure.unwrap();
    assert_eq!(failure.uuid.as_deref(), Some("u-1"));
    assert_eq!(failure.why, "asynchronous merge failed: Merge conflict");
    assert!(
        !crate::progress::record_exists(&b, "alpha", 7)
            .await
            .unwrap()
    );
    // A new attempt over the retired record starts fresh and a 4xx cleans it up.
    let gh = scripted(answer(false, "", "gh: refused (HTTP 405)"), None, &open());
    let retry = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(retry.outcome.kind(), G::Blocked);
    assert_eq!(posts(&gh, "merge-async"), 1);
    assert!(b.state_get("landing.alpha.7").await.unwrap().is_none());
    // An intent sent with no id (an earlier request got no answer): a later request's
    // failure says nothing about that one; kept (r5 on #241, round 2, finding 2).
    let mut sent = Progress::intent(HEAD);
    sent.sent = true;
    put(&b, &sent).await;
    let gh = scripted(answer(true, PENDING, ""), Some(failed), &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    let kept = record(&b).await.unwrap();
    assert!(kept.sent && !kept.retired);
    assert_eq!(kept.uuid, sent.uuid);
    assert_eq!(kept.last_failure.unwrap(), failure);
}

/// Row 8: an intent nothing can merge from goes, whoever lands; one the hub's claims
/// disagree with is kept (row 18).
#[tokio::test]
async fn an_obsolete_intent_is_deleted_by_any_lander() {
    let closed = fixture("pr-open.json").replace("\"state\": \"open\"", "\"state\": \"closed\"");
    assert_ne!(closed, open(), "the fixture's form");
    let other = "b".repeat(40);
    let merged_other = fixture("pr-merged.json").replace(HEAD, &other);
    for (what, pr, by) in [
        ("closed", closed.clone(), Lander::Controller),
        (
            "merged at another head",
            merged_other.clone(),
            Lander::Coordinator,
        ),
    ] {
        let Some((_h, b, s)) = setup().await else {
            return;
        };
        let mut rec = Progress::intent(HEAD).of(Lander::Coordinator);
        rec.sent = true;
        if by == Lander::Coordinator {
            rec.by = Lander::Controller;
        }
        put(&b, &rec).await;
        let gh = FakeGh::default().on("pulls/7", &pr);
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(by))
            .await
            .unwrap();
        assert_eq!(l.outcome.kind(), G::Blocked, "{what}: {}", l.outcome.line);
        assert!(record(&b).await.is_none(), "{what}: deleted");
        // Row 18: with a merge logged, the record is kept.
        put(&b, &rec).await;
        let line = state::landed_line("20261128T000000Z", "alpha", 7, MERGE);
        store::append_bounded(&b, state::KEY_LANDED, &line, 100)
            .await
            .unwrap();
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(by))
            .await
            .unwrap();
        assert_eq!(l.outcome.kind(), G::Blocked, "{what}: {}", l.outcome.line);
        assert_eq!(record(&b).await, Some(rec), "{what}: kept");
    }
    // Open at another head: the intent at the old head goes, and the landing at the head
    // asked for goes on under its own.
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut rec = Progress::intent(&other).of(Lander::Coordinator);
    rec.sent = true;
    put(&b, &rec).await;
    let gh = merge_once_gh_for_test();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Merged, "{}", l.outcome.line);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
    assert!(record(&b).await.is_none());
}

/// `alpha#7` open at `HEAD` on entry, the gate allowing, the merge done at once.
fn merge_once_gh_for_test() -> FakeGh {
    entry_reads_gh(1, |g| g)
}

/// Row 12: the controller takes over the coordinator's intent at the same head, `by` only:
/// `sent` and `uuid` stay, so a refusal keeps it (row 2a). Never the reverse: the
/// coordinator finds the controller's intent BLOCKED, with no merge request.
#[tokio::test]
async fn the_controller_takes_over_the_coordinators_intent_never_the_reverse() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut rec = Progress::intent(HEAD).of(Lander::Coordinator);
    rec.sent = true;
    rec.uuid = Some("u-1".into());
    put(&b, &rec).await;
    let gh = scripted(
        answer(false, "", "gh: Pull Request is not mergeable (HTTP 405)"),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert_eq!(
        posts(&gh, "pulls/7/merge-async"),
        1,
        "the controller's request"
    );
    let now = record(&b).await.expect("kept: 2a");
    assert_eq!(
        (now.by, now.sent, now.uuid.as_deref()),
        (Lander::Controller, true, Some("u-1"))
    );
    let gh = merge_once_gh_for_test();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Coordinator))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(
        l.outcome.line.contains("the controller's"),
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    assert_eq!(record(&b).await.map(|p| p.by), Some(Lander::Controller));
}

/// Rows 5 and 16, and 10 (r6's probe 3 as part 2 has it: the coordinator's sent intent, the
/// pull request open at its head, the gate not allowing): the intent is kept. Merged late,
/// another lander leaves it (BLOCKED; with its merge recorded, before any GitHub call);
/// its owner lands it once.
#[tokio::test]
async fn another_landers_landing_is_left_to_it() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    // No receipt: the gate does not allow.
    register_pr_author(&b, "alpha").await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let mut rec = Progress::intent(HEAD).of(Lander::Coordinator);
    rec.sent = true;
    put(&b, &rec).await;
    let gh = merge_once_gh_for_test();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(!l.outcome.is_landed(), "{}", l.outcome.line);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    // Row 12 before the gate (r5 on #241, finding 6): the gate not allowing leaves the
    // intent the controller's, `sent` kept; row 10: no request.
    let took = record(&b).await.expect("row 10: kept");
    assert_eq!(
        (took.by, took.sent, took.head.as_str()),
        (Lander::Controller, true, HEAD)
    );
    // Merged late: the controller leaves the coordinator's intent (row 5).
    put(&b, &rec).await;
    let gh = merged_late();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(
        l.outcome.line.contains("coordinator's"),
        "{}",
        l.outcome.line
    );
    assert_eq!(record(&b).await, Some(rec.clone()));
    assert_eq!(logged(&b).await, 0);
    // Its merge recorded: no GitHub call at all (row 16), `land` or `merge-if-clean`.
    let merged = Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
    put(&b, &merged).await;
    let gh = merged_late();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert_eq!(record(&b).await, Some(merged));
    // Its owner finishes it, once.
    put(&b, &rec).await;
    lands_once(&b, &s, Lander::Coordinator).await;
}

/// `gh` that raises the hold at the first call matching `trigger`, then answers as `gh`.
struct HoldAt {
    gh: FakeGh,
    bus: Bus,
    trigger: &'static str,
    fired: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for HoldAt {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").contains(self.trigger)
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            store::put_latest(&self.bus, state::KEY_HOLD, "2100-01-01T00:00:00Z")
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

/// A hold raised while reading owner reviews stops the next page and the merge PUT.
#[tokio::test]
async fn hold_between_owner_review_pages_stops_the_merge() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let reviews = "repos/hhenson/alpha/pulls/7/reviews";
    let first = format!(
        "HTTP/2 200 OK\r\nLink: <https://api.github.com/{reviews}?page=2>; rel=\"next\"\r\n\r\n[]"
    );
    let gh = entry_reads_gh(1, |g| g);
    gh.rules
        .lock()
        .unwrap()
        .insert(0, (reviews.into(), answer(true, &first, ""), false));
    let gh = HoldAt {
        gh,
        bus: bus(&h).await,
        trigger: reviews,
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert!(l.outcome.approved());
    let calls = gh.gh.calls();
    assert!(
        calls.last().unwrap().ends_with("reviews?per_page=100"),
        "{calls:?}"
    );
    assert_eq!(posts(&gh.gh, "merge-async"), 0);
    assert!(record(&b).await.is_none());
}

/// Row 13 (the addendum's change 3, r6's P2s): with the hold active there is no GitHub
/// call and no record; a hold raised during the gate stops it before the intent and the
/// merge request; one raised during the request stops it before the read back, the intent
/// kept `sent`.
#[tokio::test]
async fn the_hold_is_read_before_each_transition() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = merge_once_gh_for_test();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert!(record(&b).await.is_none());
    b.state_del(state::KEY_HOLD).await.unwrap();
    // Raised during the gate's checks.
    let gh = HoldAt {
        gh: merge_once_gh_for_test(),
        bus: bus(&h).await,
        trigger: "check-runs",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert_eq!(posts(&gh.gh, "pulls/7/merge-async"), 0);
    assert!(record(&b).await.is_none(), "no intent");
    b.state_del(state::KEY_HOLD).await.unwrap();
    // Raised during the merge request, which is accepted and pending.
    let gh = HoldAt {
        gh: scripted(answer(true, PENDING, ""), Some(PENDING), &open()),
        bus: bus(&h).await,
        trigger: "merge-async --input",
        fired: Default::default(),
    };
    let reads = |gh: &FakeGh| gh.calls().iter().filter(|c| c.ends_with("pulls/7")).count();
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert_eq!(
        reads(&gh.gh),
        2,
        "entry and final target check: {:?}",
        gh.gh.calls()
    );
    assert!(
        gh.gh
            .calls()
            .last()
            .unwrap()
            .contains("merge-async --input")
    );
    // Hub writes are not held (the fencing design, section 2): `sent` and its id are kept,
    // and a refusal after the hold keeps the intent (row 2a).
    let rec = record(&b).await.expect("kept");
    assert_eq!((rec.sent, rec.uuid.as_deref()), (true, Some("u-1")));
    b.state_del(state::KEY_HOLD).await.unwrap();
    let gh = scripted(
        answer(false, "", "gh: Validation Failed (HTTP 422)"),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(record(&b).await.is_some(), "kept after the refusal");
}

/// `intent::record_exists`: true for an intent, a merged record and an unreadable one;
/// false with none, or with only another pull request's; nothing written.
#[tokio::test]
async fn record_exists_reports_any_landing_record() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let exists = |n: u64| crate::intent::record_exists(&b, "alpha", n);
    assert!(!exists(7).await.unwrap());
    crate::progress::put_for_test(&b, "alpha", 8, &Progress::intent(HEAD))
        .await
        .unwrap();
    assert!(!exists(7).await.unwrap(), "another pull request's");
    let mut malformed = Progress::intent(HEAD);
    malformed.retired = true;
    put(&b, &malformed).await;
    assert!(
        exists(7).await.unwrap(),
        "unconfirmed retirement stays unreadable"
    );
    put(&b, &Progress::intent(HEAD)).await;
    let rev = b
        .state_get(&crate::progress::key("alpha", 7))
        .await
        .unwrap()
        .unwrap()
        .revision;
    assert!(exists(7).await.unwrap(), "an intent");
    assert_eq!(
        b.state_get(&crate::progress::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .revision,
        rev,
        "read only"
    );
    put(&b, &Progress::recorded(HEAD, Some(MERGE))).await;
    assert!(exists(7).await.unwrap(), "a merged record");
    store::put_latest(&b, &crate::progress::key("alpha", 7), "not json")
        .await
        .unwrap();
    assert!(exists(7).await.unwrap(), "an unreadable record");
    // r5 at 7f7a88d, finding 12: bytes that are not UTF-8 are a record too: Ok(true).
    let raw = async_nats::connect(&h.url).await.unwrap();
    async_nats::jetstream::new(raw)
        .get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap()
        .put(
            crate::progress::key("alpha", 7),
            vec![0xff, 0xfe, 0x00].into(),
        )
        .await
        .unwrap();
    assert!(
        b.state_get(&crate::progress::key("alpha", 7))
            .await
            .is_err()
    );
    assert!(exists(7).await.unwrap(), "a record that is not UTF-8");
    crate::progress::delete_for_test(&b, "alpha", 7)
        .await
        .unwrap();
    assert!(!exists(7).await.unwrap(), "deleted");
}

/// r5's probes on #241 (review 6101701880), kept as regression tests of its 13 findings.
#[path = "intent_r5.rs"]
mod r5;
