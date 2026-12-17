//! Merging a pull request at its exact head through the forge port (FORGE-2).
//!
//! The gate requires a base of `main` and checks open PRs for unlanded commits. Whether
//! the pull request merged is read back from the forge by the caller.

use std::time::Duration;

use tokio::time::Instant;

use crate::exec::Gh;
use crate::forge::{
    self, Forge, Guarded, IssueRef, LandingAttempt, LandingChecks, LandingTarget, MergePoll,
    PullReview, ReviewState,
};
use crate::guard::Guard;
use crate::{Error, Result, Settings};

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

pub(crate) use crate::forge::FAILED;
pub use crate::forge::{Asked, Merge, Stop, Submission};

/// At most [`SHOWN`] characters of a text the forge sent, for a line.
fn bounded(t: &str) -> String {
    match t.char_indices().nth(SHOWN) {
        Some((i, _)) => format!("{}...", &t[..i]),
        None => t.to_string(),
    }
}

/// Characters of an answer shown in a line.
const SHOWN: usize = 200;

/// Saved reasons are already escaped. Check before displaying one read from the hub.
pub(crate) fn is_displayable_failure(text: &str) -> bool {
    // Escaping a rendered line again may only quote its backslashes and quotes.
    text.len() <= SHOWN
        && text.starts_with(FAILED)
        && hgl_ai_proto::redact::redact(text) == text
        && hgl_ai_proto::redact::is_plain(text)
}

pub(crate) fn approved(review: &PullReview, target: &LandingTarget) -> bool {
    approved_as(review, target, review.state)
}

/// Observe the live decision at receipt issuance. A later Forgejo read
/// cannot distinguish silent supersession from a deleted rejection.
pub async fn receipt_owner_approval<G: Gh>(
    gh: &G,
    s: &Settings,
    note: &hgl_ai_proto::Note,
) -> Option<u64> {
    let repo = note.repo.as_deref()?;
    let receipt = crate::state::bound_receipt(s.owner_for(repo), note, false)?;
    if receipt.kind != hgl_ai_proto::ReceiptKind::Review
        || receipt.verdict != hgl_ai_proto::Verdict::Clean
        || note.receipt_checkout.as_ref()?.main != receipt.main
        || !s.gate_rules(repo).owner_bar
        || s.github_serves(repo)
    {
        return None;
    }
    let target = LandingTarget::new(s, repo, receipt.pr, &receipt.head).ok()?;
    let forge = forge::for_repo(gh, s, repo).ok()?;
    let review = forge.latest_owner_review(&target).await.ok()??;
    approved(&review, &target).then_some(review.id)
}

pub(crate) fn approved_at(
    review: &PullReview,
    target: &LandingTarget,
    cutoff: i64,
    observed: Option<u64>,
) -> bool {
    // A later repeat or even a dated dismissal may hide an earlier
    // silent interruption. Only the assigned bridge's original observation
    // can corroborate a now-dismissed approval. Known interruptions win.
    let witnessed = observed == Some(review.id);
    if !witnessed
        && (review.state != ReviewState::Approved
            || review.updated_at.is_none_or(|at| at >= cutoff))
    {
        return false;
    }
    let state = match review.dismissal {
        Some(d) if witnessed && d.first_at.is_none() && review.state == ReviewState::Dismissed => {
            d.decision
        }
        _ => review.decision_at(cutoff),
    };
    approved_as(review, target, state)
}

fn approved_as(review: &PullReview, target: &LandingTarget, state: ReviewState) -> bool {
    state == ReviewState::Approved
        && review.commit.as_deref() == Some(target.head.as_str())
        && review.author.eq_ignore_ascii_case(&target.owner)
}

/// An explicit owner review at this head satisfies the architect sign-off gate.
/// Providers filter out any provider-internal landing-gate approvals in `latest_owner_review`.
pub(crate) async fn owner_signoff<F: Forge>(forge: &F, target: &LandingTarget) -> Result<bool> {
    Ok(forge
        .latest_owner_review(target)
        .await?
        .is_some_and(|review| approved(&review, target)))
}

/// Read the repository's live main ref through the repository's configured forge adapter.
pub async fn current_main_for<G: Gh>(gh: &G, s: &Settings, repo: &str) -> Result<String> {
    let forge = forge::for_repo(gh, s, repo)?;
    forge.landing_main_head(repo).await
}

struct GateLandingChecks<'a, F> {
    forge: &'a F,
    target: &'a LandingTarget,
    main: &'a str,
    guard: Guard<'a>,
    dispatch: Option<(&'a crate::lock::LandLock, &'a crate::progress::Progress)>,
    review: Option<crate::gate::DispatchReview<'a>>,
    approval: std::sync::OnceLock<Option<crate::gate::policy::SolApproval>>,
    submission: std::sync::OnceLock<crate::progress::SubmissionId>,
    automatic: Option<(&'a Settings, &'a str, Option<u64>)>,
    checked_ask: Option<(&'a Settings, crate::land::service::CheckedAsk)>,
    /// The review bot's login, for the gate's rule on which threads block.
    review_bot: &'a str,
    carried: &'a [String],
    declared_closing: &'a [IssueRef],
}

impl<F: Forge> LandingChecks for GateLandingChecks<'_, F> {
    fn expected_tree(&self) -> Option<&str> {
        self.checked_ask.as_ref()?.1.expected_tree()
    }

    async fn check_stack(&self) -> Result<Option<String>> {
        let checked = Guarded::new(self.forge, self.guard);
        let preference = match self.guard.bus() {
            Some(bus) => {
                let train = self
                    .review
                    .as_ref()
                    .is_some_and(|r| r.settings.train_allowed(&self.target.repo));
                crate::gate::order::Preference::for_gate(bus, &self.target.repo, train).await?
            }
            None => Default::default(),
        };
        if preference.dropped(self.target.number, &self.target.head) {
            return Ok(Some("dropped from the train at this head".into()));
        }
        if let Some(pr) = Box::pin(crate::gate::stack::predecessor(
            &checked,
            &self.target.repo,
            self.target.number,
            &self.target.head,
            self.main,
            None,
            &preference,
        ))
        .await?
        {
            return Ok(Some(format!("stacked on #{pr} (not landed)")));
        }
        Ok(None)
    }

    async fn check_automatic(&self) -> Result<Option<String>> {
        let Some((settings, repo, closes)) = self.automatic else {
            return Ok(None);
        };
        let checked = Guarded::new(self.forge, self.guard);
        let eligible = async {
            if checked.landing_main_head(repo).await? != self.main {
                return Ok(false);
            }
            let clear = crate::tier::auto_land_block_with_forge(
                &checked,
                settings,
                repo,
                self.target.number,
                &self.target.head,
                self.guard.bus(),
                closes,
            )
            .await?
            .is_none();
            Ok::<_, Error>(clear && checked.landing_main_head(repo).await? == self.main)
        }
        .await;
        if !matches!(eligible, Ok(true)) {
            if let Err(e) = eligible
                && crate::guard::not_github(&e)
            {
                return Err(e);
            }
            return Ok(Some("automatic landing labels or target changed".into()));
        }
        Ok(None)
    }

    /// FORGE-5: the findings answer read from the forge now, by the gate's rule.
    async fn check_findings(&self) -> Result<Option<String>> {
        let checked = Guarded::new(self.forge, self.guard);
        let list = checked
            .review_threads(&self.target.repo, self.target.number)
            .await?;
        let threads = crate::gate::unresolved_threads(&list, self.review_bot);
        let open = threads.at_landing(&self.target.head, self.carried);
        Ok((open != 0).then(|| format!("{open} unresolved review finding(s) at landing")))
    }

    async fn check_review(&self) -> Result<()> {
        if let (Some(bus), Some(review)) = (self.guard.bus(), &self.review) {
            let checked = Guarded::new(self.forge, self.guard);
            let approval =
                Box::pin(review.confirm(&checked, bus, &self.target.repo, self.main)).await?;
            self.approval
                .set(approval)
                .map_err(|_| crate::invalid("review already checked"))?;
            self.guard.check("confirming review at dispatch").await?;
        }
        Ok(())
    }

    async fn before_dispatch(&self, staged: Option<&str>) -> Result<()> {
        if let (Some(bus), Some((lock, record))) = (self.guard.bus(), self.dispatch) {
            let service = if let Some((_, ask)) = self.checked_ask {
                let merge = staged.ok_or_else(|| crate::invalid("missing staged service merge"))?;
                hgl_ai_proto::check_head(merge)?;
                if record.sent || record.service_ask.is_some() {
                    return Err(crate::invalid("unresolved landing dispatch"));
                }
                Some((
                    ask.key(),
                    crate::progress::Staged {
                        base: self.main.into(),
                        merge: merge.into(),
                        before_push: true,
                        submission_id: None,
                        primary_confirmed: false,
                        adopted_on: None,
                    },
                ))
            } else {
                None
            };
            if self.review.is_some() {
                let approval = self
                    .approval
                    .get()
                    .ok_or_else(|| crate::invalid("missing dispatch review"))?;
                crate::gate::policy::SolApproval::dispatch(
                    bus,
                    lock,
                    &self.target.repo,
                    self.target.number,
                    approval,
                )
                .await?;
            }
            let mut change = crate::intent::dispatch(record, service);
            let (repo, pr) = (&self.target.repo, self.target.number);
            crate::intent::change(bus, lock, repo, pr, &change).await?;
            if let Some((s, ask)) = self.checked_ask {
                let start_push = Box::pin(async {
                    let crate::intent::Change::Write(p) = &mut change else {
                        return Err(crate::invalid("missing service dispatch"));
                    };
                    let stage = p
                        .staged
                        .as_mut()
                        .ok_or_else(|| crate::invalid("missing service stage"))?;
                    let id = crate::land::service::arm_submission(bus, lock, repo).await?;
                    self.submission
                        .set(id)
                        .map_err(|_| crate::invalid("duplicate service dispatch"))?;
                    stage.submission_id = Some(id);
                    stage.before_push = false;
                    crate::intent::change(bus, lock, repo, pr, &change).await
                });
                let result = Box::pin(crate::land::check::before_dispatch(
                    self.forge,
                    s,
                    self.guard,
                    self.target,
                    ask,
                    self.main,
                    start_push,
                    self.review.as_ref(),
                ))
                .await;
                if result.is_err() {
                    self.push_stopped().await?;
                }
                result?;
            }
        } else if self.checked_ask.is_some() {
            return Err(crate::invalid("missing service dispatch lock"));
        }
        Ok(())
    }

    async fn push_stopped(&self) -> Result<()> {
        if let (Some(bus), Some(&id)) = (self.guard.bus(), self.submission.get()) {
            Box::pin(crate::land::service::stopped_submission(
                bus,
                &self.target.repo,
                id,
            ))
            .await?;
        }
        Ok(())
    }

    async fn declared_closing_issues(&self) -> Result<Vec<IssueRef>> {
        Ok(self.declared_closing.to_vec())
    }
}

/// Run under the landing lock after the gate has passed at this head and main.
#[cfg(test)]
pub(crate) async fn approved_request<F: Forge>(
    forge: &F,
    target: &LandingTarget,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    automatic: Option<(&Settings, &str, Option<u64>)>,
    review_bot: &str,
) -> Result<(Submission, LandingAttempt)> {
    approved_request_with(
        forge,
        target,
        main,
        bus,
        lock,
        None,
        None,
        automatic,
        None,
        review_bot,
        &[],
        &[],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn approved_request_with<F: Forge>(
    forge: &F,
    target: &LandingTarget,
    main: &str,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    record: Option<&crate::progress::Progress>,
    review: Option<crate::gate::DispatchReview<'_>>,
    automatic: Option<(&Settings, &str, Option<u64>)>,
    checked_ask: Option<(&Settings, crate::land::service::CheckedAsk)>,
    review_bot: &str,
    carried: &[String],
    declared_closing: &[IssueRef],
) -> Result<(Submission, LandingAttempt)> {
    let guard = Guard::new(bus, lock.map(|l| l as _));
    let dispatch = match (bus, lock, record) {
        (Some(_), Some(lock), Some(record)) => Some((lock, record)),
        _ if checked_ask.is_some() => {
            return Err(crate::invalid(
                "service dispatch requires a locked landing intent",
            ));
        }
        (Some(_), None, Some(_)) => {
            return Err(crate::invalid("dispatch requires the landing lock"));
        }
        _ => None,
    };
    let checks = GateLandingChecks {
        forge,
        target,
        main,
        guard,
        dispatch,
        review,
        approval: Default::default(),
        submission: Default::default(),
        automatic,
        checked_ask,
        review_bot,
        carried,
        declared_closing,
    };
    Box::pin(forge.merge_at_head(target, main, guard, &checks)).await
}

pub(crate) async fn retire_stale_approval<F: Forge>(
    forge: &F,
    target: &LandingTarget,
    bus: Option<&hgl_ai_bus::Bus>,
    lock: Option<&crate::lock::LandLock>,
    attempt: LandingAttempt,
    result: &Merge,
) -> Result<()> {
    forge
        .finish_landing(
            target,
            Guard::new(bus, lock.map(|l| l as _)),
            attempt,
            result,
        )
        .await
}

/// Ask about the accepted request `id` every `every` until `deadline`. With the hub, the
/// hold is read right before each poll (row 13): held, nothing more is asked. Refused
/// credentials, a rate limit, or an unsupported poll operation stop polling immediately:
/// pending, with the stop for the caller.
#[allow(clippy::too_many_arguments)]
pub async fn poll<F: Forge>(
    forge: &F,
    bus: Option<&hgl_ai_bus::Bus>,
    repo: &str,
    number: u64,
    id: &str,
    last: String,
    deadline: Instant,
    every: Duration,
) -> Merge {
    poll_on(
        forge,
        bus,
        repo,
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
                tokio::time::sleep_until(now + (*every).min(*deadline - now)).await;
                Instant::now() < *deadline
            }
            #[cfg(test)]
            Self::Ticks(ticks) => ticks.next().is_some(),
        }
    }

    /// The hold read and provider share the tick's remaining budget.
    async fn within_budget<F: Future>(&self, call: F) -> Option<F::Output> {
        match self {
            Self::Until { deadline, .. } => {
                if Instant::now() >= *deadline {
                    return None;
                }
                let result = tokio::time::timeout_at(*deadline, call).await.ok()?;
                // A ready reply can win the timeout race at the deadline.
                (Instant::now() < *deadline).then_some(result)
            }
            #[cfg(test)]
            Self::Ticks(_) => Some(call.await),
        }
    }
}

pub(crate) async fn poll_on<F: Forge>(
    forge: &F,
    bus: Option<&hgl_ai_bus::Bus>,
    repo: &str,
    number: u64,
    id: &str,
    mut last: String,
    mut schedule: PollSchedule,
) -> Merge {
    let poll = format!("{repo} #{number} merge ({id})");
    let pending = |why: String, stop: Option<Stop>| Merge::Pending {
        uuid: Some(id.to_string()),
        why,
        stop,
    };
    while schedule.next().await {
        if let Some(b) = bus {
            let Some(hold) = schedule.within_budget(crate::intent::hold_now(b)).await else {
                break;
            };
            match hold {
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
        let Some(reply) = schedule
            .within_budget(forge.poll_merge(repo, number, id))
            .await
        else {
            break;
        };
        match reply {
            Ok(MergePoll::Done(done)) => return done,
            Ok(MergePoll::InProgress { status }) => last = status,
            Ok(MergePoll::Retryable { detail }) => last = detail,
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
            // Not retried: provider cannot satisfy poll_merge; retain the submitted merge for
            // reconciliation and preserve the typed Unsupported operation name for the caller.
            Err(Error::Unsupported(op)) => {
                return pending(
                    format!("forge cannot satisfy {op}"),
                    Some(Stop::Unsupported(op)),
                );
            }
            // An unreadable answer: asked again.
            Err(_) => last = "status unreadable".into(),
        }
    }
    pending(format!("{poll}: {last} at the deadline"), None)
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) use tests::approve_and_merge;
#[cfg(test)]
pub(crate) use tests::approve_and_merge_with_forge;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{MergeRequest, Output, fake::FakeGh, http_status};
    use crate::forge::github::{
        APPROVAL_BODY, GithubForge, GithubOwnerReview, merge_failure_reason as failure_reason,
    };
    use crate::testutil::forgejo::Fixture;
    use serde_json::{Value, json};

    pub(crate) async fn approve_and_merge<G: Gh>(
        gh: &G,
        target: &MergeRequest,
        main: &str,
        bus: Option<&hgl_ai_bus::Bus>,
        lock: Option<&crate::lock::LandLock>,
        deadline: Instant,
        every: Duration,
    ) -> Result<Merge> {
        let target = LandingTarget::from_full(&target.full, target.number, &target.head)?;
        let forge = GithubForge::new(gh, &target.owner);
        approve_and_merge_with_forge(&forge, &target, main, bus, lock, deadline, every).await
    }

    pub(crate) async fn approve_and_merge_with_forge<F: Forge>(
        forge: &F,
        target: &LandingTarget,
        main: &str,
        bus: Option<&hgl_ai_bus::Bus>,
        lock: Option<&crate::lock::LandLock>,
        deadline: Instant,
        every: Duration,
    ) -> Result<Merge> {
        let (asked, attempt) = approved_request(forge, target, main, bus, lock, None, "").await?;
        let result = match asked.asked {
            Asked::Done(m) => m,
            Asked::Accepted { uuid, last } => {
                poll_on(
                    forge,
                    bus,
                    &target.repo,
                    target.number,
                    &uuid,
                    last,
                    PollSchedule::Until { deadline, every },
                )
                .await
            }
        };
        retire_stale_approval(forge, target, bus, lock, attempt, &result).await?;
        Ok(result)
    }

    async fn merge<G: Gh>(
        gh: &G,
        full: &str,
        number: u64,
        head: &str,
        deadline: Instant,
        every: Duration,
    ) -> Merge {
        let target = LandingTarget::from_full(full, number, head).unwrap();
        let forge = GithubForge::new(gh, &target.owner);
        match forge.submit_merge_raw(&target).await.map(|s| s.asked) {
            Ok(Asked::Done(m)) => m,
            Ok(Asked::Accepted { uuid, last }) => {
                poll_on(
                    &forge,
                    None,
                    &target.repo,
                    number,
                    &uuid,
                    last,
                    PollSchedule::Until { deadline, every },
                )
                .await
            }
            Err(e) => Merge::NoAnswer {
                why: bounded(&e.to_string()),
                stop: None,
            },
        }
    }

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
                "forge did not confirm the owner's approval at the requested head"
            );
            assert_eq!(calls(&gh, "-X POST"), 1);
            assert_eq!(calls(&gh, "-X PUT"), 0);
        }
        let pages = format!(
            "{}{}",
            json!([approval]),
            json!([{"state":"DISMISSED","user":{"login":"o"},"commit_id":HEAD}])
        );
        let gh = FakeGh::default().on("/reviews?", &pages);
        let forge = GithubForge::new(&gh, "o");
        let landing_target = LandingTarget::from_full("o/r", 7, HEAD).unwrap();
        assert_eq!(
            forge
                .latest_owner_review(&landing_target)
                .await
                .unwrap()
                .map(|r| r.state),
            Some(ReviewState::Dismissed)
        );
        assert!(!owner_signoff(&forge, &landing_target).await.unwrap());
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
    async fn same_patch_preflight_rechecks_bot_findings_on_carried_commits() {
        let target = LandingTarget::from_full("o/r", 7, HEAD).unwrap();
        let ancestor = "a".repeat(40);
        let response = json!({"data":{"repository":{"pullRequest":{"reviewThreads":{
            "pageInfo":{"hasNextPage":false},
            "nodes":[{"id":"thread","isResolved":false,"comments":{"nodes":[{
                "author":{"login":"reviewer","__typename":"Bot"},
                "body":"![P1 Badge](badge) reopened",
                "originalCommit":{"oid":ancestor},
                "commit":{"oid":HEAD},
            }]}}]
        }}}}});
        let gh = accepted().on("reviewThreads", &response.to_string());
        let forge = GithubForge::new(&gh, "o");
        let carried = [OTHER.to_owned(), ancestor];
        let mut checks = GateLandingChecks {
            forge: &forge,
            target: &target,
            main: OTHER,
            guard: Guard::new(None, None),
            dispatch: None,
            review: None,
            approval: Default::default(),
            submission: Default::default(),
            automatic: None,
            checked_ask: None,
            review_bot: "reviewer",
            carried: &[],
            declared_closing: &[],
        };
        assert_eq!(checks.check_findings().await.unwrap(), None);
        checks.carried = &carried;
        assert_eq!(
            checks.check_findings().await.unwrap().as_deref(),
            Some("1 unresolved review finding(s) at landing")
        );
    }

    #[tokio::test]
    async fn a_predecessor_opened_since_the_gate_prevents_merge_dispatch() {
        let fx = Fixture::new(&["r"]);
        let target = LandingTarget::from_full(&fx.s.full("r"), 7, HEAD).unwrap();
        fx.api.set(|r| {
            let peer = "c".repeat(40);
            r.main = OTHER.into();
            r.pull(8, &peer);
            r.pull(7, HEAD);
            r.commit(HEAD, &peer);
            r.reviews.push((
                7,
                json!({"id":1,"user":{"login":fx.s.owner},"state":"APPROVED","commit_id":HEAD}),
                Value::Null,
            ));
        });
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh,&fx.s,"r").unwrap();
            let (submission, _) = approved_request(&forge, &target, OTHER, None, None, None, "")
                .await.unwrap();
            assert!(matches!(submission.asked, Asked::Done(Merge::Refused { why, .. }) if why == "stacked on #8 (not landed)"));
        }).await;
        fx.api.assert_read_only();
    }

    #[tokio::test]
    async fn owner_signoff_requires_a_current_explicit_owner_approval() {
        let fx = Fixture::new(&["r"]);
        let target = LandingTarget::from_full(&fx.s.full("r"), 7, HEAD).unwrap();
        fx.api.state().pull(7, HEAD);
        for (login, commit, accepted) in [
            (&*fx.s.owner, HEAD, true),
            ("other", HEAD, false),
            (&*fx.s.owner, OTHER, false),
        ] {
            fx.api.state().reviews = vec![(
                7,
                json!({"id":1,"user":{"login":login},"commit_id":commit,"state":"APPROVED","body":"agreed"}),
                Value::Null,
            )];
            fx.run(async {
                let forge = crate::forge::for_repo(&fx.gh, &fx.s, "r").unwrap();
                assert_eq!(owner_signoff(&forge, &target).await.unwrap(), accepted);
            })
            .await;
        }
    }

    // Only GitHub posts and filters a synthetic owner approval (#1782).
    #[tokio::test]
    async fn github_gate_approval_is_not_explicit_signoff() {
        let target = LandingTarget::from_full("o/r", 7, HEAD).unwrap();
        let gh = FakeGh::default().on("/reviews?", &json!([{"user":{"login":"o"},"commit_id":HEAD,"state":"APPROVED","body":APPROVAL_BODY}]).to_string());
        assert!(
            !owner_signoff(&GithubForge::new(&gh, "o"), &target)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn owner_changes_request_survives_a_push_until_resolved() {
        let fx = Fixture::new(&["r"]);
        let target = LandingTarget::from_full(&fx.s.full("r"), 7, HEAD).unwrap();
        fx.api.set(|r| {
            r.pull(7, HEAD);
            for (id, login, commit, state) in [
                (1, &*fx.s.owner, OTHER, "REQUEST_CHANGES"),
                (2, "outside", HEAD, "APPROVED"),
                (3, &*fx.s.owner, HEAD, "COMMENT"),
            ] {
                r.reviews.push((
                    7,
                    json!({"id":id,"user":{"login":login},"commit_id":commit,"state":state}),
                    Value::Null,
                ));
            }
        });
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh,&fx.s,"r").unwrap();
            let result = approve_and_merge_with_forge(&forge, &target, OTHER, None, None, soon(MS), MS).await.unwrap();
            assert!(matches!(result, Merge::Refused { .. }));
            for (state, commit, dismissed, expected) in [
                ("REQUEST_CHANGES", OTHER, true, ReviewState::Dismissed),
                ("APPROVED", OTHER, false, ReviewState::Approved),
                ("APPROVED", HEAD, false, ReviewState::Approved),
            ] {
                fx.api.state().reviews.push((7,json!({"id":4,"user":{"login":fx.s.owner},"commit_id":commit,"state":state,"dismissed":dismissed}),Value::Null));
                assert_eq!(forge.latest_owner_review(&target).await.unwrap().unwrap().state, expected);
                assert_eq!(owner_signoff(&forge,&target).await.unwrap(), commit == HEAD);
                fx.api.state().reviews.pop();
            }
        }).await;
        fx.api.assert_read_only();
    }

    #[tokio::test]
    async fn github_owner_review_for_landing_after_changes_requested() {
        let mut reviews = vec![
            json!({"user":{"login":"o"}, "commit_id":OTHER, "state":"CHANGES_REQUESTED"}),
            json!({"user":{"login":"outside"}, "commit_id":HEAD, "state":"APPROVED"}),
            json!({"user":{"login":"o"}, "commit_id":HEAD, "state":"COMMENTED"}),
        ];
        let landing_target = LandingTarget::from_full("o/r", 7, HEAD).unwrap();
        for (state, commit, want) in [
            ("DISMISSED", OTHER, GithubOwnerReview::Needed),
            ("APPROVED", OTHER, GithubOwnerReview::Needed),
            ("APPROVED", HEAD, GithubOwnerReview::Approved(None)),
        ] {
            reviews.push(json!({"user":{"login":"o"}, "commit_id":commit, "state":state}));
            let gh = FakeGh::default().on("/reviews?", &json!(reviews).to_string());
            let forge = GithubForge::new(&gh, "o");
            assert_eq!(
                forge
                    .owner_review_for_landing(&landing_target)
                    .await
                    .unwrap(),
                want
            );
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
    async fn no_poll_at_or_after_the_deadline() {
        for budget in [Duration::ZERO, POLL_EVERY / 2, POLL_EVERY] {
            let gh = accepted().on(POLL, &answer("merged", "{}"));
            let result = merge(&gh, "o/r", 7, HEAD, soon(budget), POLL_EVERY).await;
            assert!(
                matches!(result, Merge::Pending { uuid: Some(id), stop: None, .. } if id == "u-1")
            );
            assert_eq!(calls(&gh, POLL), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reply_ready_at_the_deadline_is_too_late() {
        let deadline = soon(POLL_EVERY);
        let schedule = PollSchedule::Until {
            deadline,
            every: POLL_EVERY,
        };
        let reply = schedule
            .within_budget(tokio::time::sleep_until(deadline))
            .await;
        assert_eq!(reply, None);
    }

    #[tokio::test(start_paused = true)]
    async fn in_flight_poll_is_cancelled_with_the_accepted_id_intact() {
        use tokio::sync::{mpsc, oneshot};

        struct Stalled(mpsc::UnboundedSender<oneshot::Sender<Output>>);
        impl Gh for Stalled {
            async fn exec(&self, args: Vec<String>, _: Option<Vec<u8>>) -> Result<Output> {
                assert!(args.join(" ").contains(POLL));
                let (send, reply) = oneshot::channel();
                self.0.send(send).unwrap();
                Ok(reply.await.unwrap())
            }
        }

        let (send, mut calls) = mpsc::unbounded_channel();
        let gh = Stalled(send);
        let forge = GithubForge::new(&gh, "o");
        let deadline = soon(POLL_EVERY + POLL_EVERY / 2);
        let result = tokio::time::timeout(
            POLL_LIMIT,
            poll(
                &forge,
                None,
                "r",
                7,
                "u-1",
                "accepted".into(),
                deadline,
                POLL_EVERY,
            ),
        )
        .await
        .expect("the stalled call must be cancelled");
        assert_eq!(Instant::now(), deadline);
        assert!(calls.try_recv().unwrap().is_closed());
        assert!(
            matches!(result, Merge::Pending { uuid: Some(id), why, stop: None }
            if id == "u-1" && why.contains("accepted at the deadline"))
        );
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
        // The final second reaches the deadline without scheduling a fourth poll.
        assert_eq!(calls(&gh, POLL), 3);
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
