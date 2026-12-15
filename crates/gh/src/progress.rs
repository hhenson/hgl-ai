//! What one landing has done, on the hub: `HGL_STATE/landing.<repo>.<pr>` (docs/protocol.md
//! §8). Written under the landing lock: the intent right before the merge call, the merge
//! commit once GitHub reports the pull request merged, then each step after it. A landing
//! that is tried again and finds the pull request merged resumes from here, so a failure
//! after the merge never leaves `landed.log`, `main`, the `landed` notes, the comment or the
//! pins undone while the command reports success. The record is deleted once every step
//! is done. Only [`crate::intent`] writes or deletes it, by the intent's state table.

use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};

use super::Lander;
use crate::gate::LandedMerge;
use crate::lock::LandLock;
#[cfg(all(test, feature = "integration-tests"))]
use crate::store;
use crate::{Result, state};

/// The steps after a merge, in order. `pins` only for `gh land` of a repository the
/// wrapper's pins follow; it runs after the landing lock is released.
pub const LANDED_LOG: &str = "landed.log";
pub const MAIN: &str = "main";
pub const CONFIG: &str = "repository configuration";
pub const NOTES: &str = "notes";
pub const COMMENT: &str = "comment";
pub const PINS: &str = "pins";

/// A diagnostic for one request. Its UUID can differ from the intent's first UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFailure {
    pub uuid: Option<String>,
    pub why: String,
}

/// Both mains advanced with the reviewed head but the PR head changed.
/// Keep the outcome across lease release until the ask can save its notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeadMoved {
    pub ask: String,
    pub reason: String,
}

/// A submission revision belongs only to the HGL_STATE stream that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubmissionId {
    pub store: i128,
    pub revision: u64,
}

/// The exact commit about to be pushed. Its parents are base and Progress.head.
/// The mirror staging ref can disappear independently of either main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Staged {
    pub base: String,
    pub merge: String,
    /// Positive proof the provider cannot yet have submitted the primary
    /// push. Older dispatches lack this proof and must be reconciled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before_push: bool,
    /// Older journals have only a numeric `submission`. Ignore that field
    /// because a stop for that revision could belong to a previous store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    /// Primary accepted this exact dispatch. The mirror can still be behind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary_confirmed: bool,
    /// A service taking over a direct push can first see main at or past
    /// the merge. Keep that ask's checkpoint distinct from the first parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_on: Option<String>,
}

impl Staged {
    pub fn pushed(&self) -> bool {
        self.primary_confirmed || self.adopted_on.is_some()
    }

    pub fn ask_main(&self) -> &str {
        self.adopted_on.as_deref().unwrap_or(&self.base)
    }
}

/// Both mains contain this merge but the PR closed or changed head or base without
/// acknowledging it. The push identity outlives the ask, even after its
/// history expires. It does not claim that the forge marked the PR merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClosedStage {
    pub ask: String,
    pub merge: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retargeted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Progress {
    /// The head the merge is (or was) for.
    pub head: String,
    /// The merge commit, once GitHub shows the pull request merged as intended: set only
    /// from a [`LandedMerge`] ([`Progress::merged`], [`Progress::set_merged`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge: Option<String>,
    /// Steps done, from the list above.
    #[serde(default)]
    pub done: Vec<String>,
    /// The landing's owner: only it runs the merge request and the steps after it. A record
    /// that does not say is the controller's (it landed alone before the coordinator).
    #[serde(default)]
    pub by: Lander,
    /// A merge request of this intent got no answer or was accepted: it may be in, so no
    /// later refusal deletes the intent (the addendum's row 2a). Never cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sent: bool,
    /// Positive proof that no merge submission has started. Cleared durably
    /// before dispatch. Older records lack this proof even when `sent` is false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) pre_dispatch: bool,
    /// The exact service request that crossed the dispatch fence. A replacement
    /// ask for the same PR and head cannot claim an earlier staged result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) service_ask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) staged: Option<Box<Staged>>,
    /// The id GitHub gave the accepted request, to poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<RequestFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) head_moved: Option<Box<HeadMoved>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) closed_stage: Option<ClosedStage>,
    /// The recorded request failed and read-back confirmed refusal (intent row 6).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retired: bool,
    /// The pull request's branch when the intent was written: a scan of records tells a
    /// pin landing from another without a GitHub read (row 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The landing raises the wrapper's pins after its steps: the record is not retired
    /// before they are ([`crate::intent::retire`]), by any command. Written under the
    /// landing lock before it is let go for the pins.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pins: bool,
    /// `created_at` of the `landed` notes, so a resend carries the same message ids and the
    /// hub drops the copies (PROTO-9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_at: Option<String>,
    /// The `landed` notes' and comment's body as first made: a resend carries it, not one
    /// made again from a title that may have changed, so its message ids and the comment's
    /// first line stay (r5's finding 14 on #257).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_body: Option<String>,
    /// The active revisions imported before the notifications were prepared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_revisions: Vec<(String, u64)>,
    /// Between MAIN and CONFIG, only an explicit false proves that no recipe
    /// write has started. Older records lack this evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recipe_writes_started: Option<bool>,
    /// Recipe refusals saved with CONFIG, before the first notification is prepared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_recipes: Vec<String>,
    /// Bounded report of advisory hosted checks from the gate at merge time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_advisory: Option<String>,
    /// The gate relied on trial E. Retain this through confirmation and restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_patch: bool,
    /// Task resolved before notifying its trees, which may disappear before a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u64>,
    pub updated_at: String,
}

impl Progress {
    /// The intent of a landing by `by` about to merge at `head`: no merge yet, no request
    /// sent.
    pub fn intent_by(head: &str, by: Lander) -> Progress {
        Progress {
            head: head.to_string(),
            merge: None,
            done: Vec::new(),
            by,
            sent: false,
            pre_dispatch: true,
            service_ask: None,
            staged: None,
            uuid: None,
            last_failure: None,
            head_moved: None,
            closed_stage: None,
            retired: false,
            branch: None,
            pins: false,
            notes_at: None,
            landed_body: None,
            config_revisions: Vec::new(),
            recipe_writes_started: None,
            deferred_recipes: Vec::new(),
            hosted_advisory: None,
            same_patch: false,
            task: None,
            updated_at: hgl_ai_proto::utc_now_stamp(),
        }
    }

    /// [`Progress::intent_by`] the controller.
    #[cfg(test)]
    pub(crate) fn intent(head: &str) -> Progress {
        Progress::intent_by(head, Lander::Controller)
    }

    pub(super) fn has_failure(&self, uuid: Option<&str>, why: &str) -> bool {
        self.last_failure
            .as_ref()
            .is_some_and(|f| f.uuid.as_deref() == uuid && f.why == why)
    }

    pub(super) fn record_failure(&mut self, uuid: Option<&str>, why: &str) {
        self.last_failure = Some(RequestFailure {
            uuid: uuid.map(str::to_owned),
            why: why.to_owned(),
        });
    }

    /// The record of a merge GitHub showed as intended, the landing `by`'s.
    pub fn merged(m: &LandedMerge, by: Lander) -> Progress {
        let mut p = Progress::intent_by(m.head(), by);
        p.set_merged(m);
        p
    }

    /// The merge commit recorded, if any: evidence only with a pull request read that
    /// confirms it ([`crate::gate::confirm_merge`]).
    pub fn merge(&self) -> Option<&str> {
        self.merge.as_deref()
    }

    pub(crate) fn pending_dispatch(&self) -> bool {
        self.service_ask.is_some() && self.merge.is_none() && self.closed_stage.is_none()
    }

    pub(crate) fn verified_closure(&self) -> Option<&ClosedStage> {
        self.closed_stage.as_ref().filter(|closed| {
            !self.pre_dispatch
                && self.by == Lander::Controller
                && closed.ask.starts_with(hgl_ai_proto::LANDER_ASK_PREFIX)
                && self.service_ask.as_ref() == Some(&closed.ask)
                && self.staged.as_ref().is_none_or(|s| s.merge == closed.merge)
                && hgl_ai_proto::check_head(&self.head).is_ok()
                && hgl_ai_proto::check_head(&closed.merge).is_ok()
        })
    }

    /// Record `m` as this landing's merge: its head and merge commit.
    pub fn set_merged(&mut self, m: &LandedMerge) {
        self.head = m.head().to_string();
        self.merge = Some(m.merge().to_string());
        self.pre_dispatch = false;
        self.updated_at = hgl_ai_proto::utc_now_stamp();
    }

    /// A record as a test writes it, its merge given as is.
    #[cfg(test)]
    pub(crate) fn recorded(head: &str, merge: Option<&str>) -> Progress {
        let mut p = Progress::intent(head);
        p.merge = merge.map(String::from);
        p
    }

    /// The same record, `by`'s.
    #[cfg(test)]
    pub(crate) fn of(mut self, by: Lander) -> Progress {
        self.by = by;
        self
    }

    pub fn has(&self, step: &str) -> bool {
        // An older record can already have notified its seats or only owe pins.
        if step == CONFIG && (self.landed_body.is_some() || (self.has(NOTES) && self.has(COMMENT)))
        {
            return true;
        }
        self.done.iter().any(|d| d == step)
    }

    pub fn mark(&mut self, step: &str) {
        if !self.has(step) {
            self.done.push(step.to_string());
        }
        self.updated_at = hgl_ai_proto::utc_now_stamp();
    }
}

/// `landing.<repo>.<pr>`
pub fn key(repo: &str, pr: u64) -> String {
    format!("landing.{repo}.{pr}")
}

/// Previous heads pushed to both mains but never acknowledged. Kept apart
/// from the live intent so that its refusal or retirement cannot erase them.
pub(crate) type ClosedPushes = std::collections::BTreeMap<String, String>;

pub(super) fn closed_key(repo: &str, pr: u64) -> String {
    format!("landing.{repo}.closed-{pr}")
}

pub(crate) async fn closed_pushes(bus: &Bus, repo: &str, pr: u64) -> Result<ClosedPushes> {
    let Some(entry) = bus.state_get(&closed_key(repo, pr)).await? else {
        return Ok(ClosedPushes::new());
    };
    let pushes: ClosedPushes = serde_json::from_str(&entry.value)
        .map_err(|_| crate::invalid("unreadable closed landing history"))?;
    for (head, merge) in &pushes {
        hgl_ai_proto::check_head(head)?;
        hgl_ai_proto::check_head(merge)?;
    }
    Ok(pushes)
}

pub async fn read(bus: &Bus, repo: &str, pr: u64) -> Result<Option<Progress>> {
    #[cfg(test)]
    fault(bus, "read").await?;
    let e = match bus.state_get(&key(repo, pr)).await {
        Ok(Some(e)) => e,
        Ok(None) => return Ok(None),
        // Obtained, but its bytes are not UTF-8: unreadable as malformed JSON is (row 17),
        // not a failed read (r5's finding 15 on #257). A store failure stays the error.
        Err(hgl_ai_bus::BusError::Undecodable { .. }) => {
            tracing::warn!(
                "{}: a landing record that is not UTF-8; left as it is",
                key(repo, pr)
            );
            return Ok(Some(Progress::default()));
        }
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_str::<Progress>(&e.value) {
        Ok(p) if !p.retired => Ok(Some(p)),
        Ok(p)
            if hgl_ai_proto::check_head(&p.head).is_ok()
                && p.merge().is_none()
                && p.sent
                && p.uuid.is_some()
                && p.last_failure.as_ref().is_some_and(|f| f.uuid == p.uuid) =>
        {
            Ok(None)
        }
        Ok(_) => Ok(Some(Progress::default())), // malformed retirement: row 17
        Err(err) => {
            // Unreadable: a record with no head, never evidence and never deleted by a
            // tool (the intent's row 17): the verdict is BLOCKED.
            tracing::warn!(
                "{}: unreadable landing record ({err}); left as it is",
                key(repo, pr)
            );
            Ok(Some(Progress::default()))
        }
    }
}

/// A verified closure guards later adoption but has no merge or steps in flight.
pub async fn record_exists(bus: &Bus, repo: &str, pr: u64) -> Result<bool> {
    Ok(!matches!(
        super::state_of(read(bus, repo, pr).await?.as_ref()),
        super::State::None | super::State::Closed
    ))
}

/// Write the record, fenced by the landing lock ([`LandLock::record_write`]): refused once
/// another holder's epoch (or any other write under `landing.<repo>.`) came since this
/// holder's last write. Only [`crate::intent`] calls it.
pub(crate) async fn write(
    bus: &Bus,
    lock: &LandLock,
    repo: &str,
    pr: u64,
    p: &Progress,
) -> Result<()> {
    #[cfg(test)]
    fault(
        bus,
        if p.merge().is_some() {
            "merged"
        } else if p.sent {
            "sent"
        } else if p.pending_dispatch()
            && p.staged
                .as_ref()
                .is_some_and(|s| !s.before_push && !s.pushed())
        {
            "start_push"
        } else {
            "intent"
        },
    )
    .await?;
    let text = serde_json::to_string(p).expect("a landing record encodes");
    lock.record_write(bus, &key(repo, pr), Some(&text)).await
}

/// Delete the record, fenced. Only [`crate::intent`] calls it.
pub(crate) async fn delete(bus: &Bus, lock: &LandLock, repo: &str, pr: u64) -> Result<()> {
    lock.record_write(bus, &key(repo, pr), None).await
}

/// A test's injected hub failure: `test.fault.<what>` set fails the read or write `what`
/// once it is reached (`read`; `intent`, `start_push`, `sent`, `merged` writes; `step` writes).
#[cfg(test)]
pub(crate) async fn fault(bus: &Bus, what: &str) -> Result<()> {
    // An unreadable hub injects nothing: the operation itself meets it.
    if let Ok(Some(_)) = bus.state_get(&format!("test.fault.{what}")).await {
        return Err(crate::Error::Invalid(format!("injected {what} failure")));
    }
    Ok(())
}

/// A blind write, for a test to set the hub up.
#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn put_for_test(bus: &Bus, repo: &str, pr: u64, p: &Progress) -> Result<()> {
    let text = serde_json::to_string(p).expect("a landing record encodes");
    store::put_latest(bus, &key(repo, pr), &text).await?;
    Ok(())
}

/// A blind delete, for a test to set the hub up.
#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn delete_for_test(bus: &Bus, repo: &str, pr: u64) -> Result<()> {
    bus.state_del(&key(repo, pr)).await?;
    Ok(())
}

/// Whether `landed.log` holds a line for `repo #pr` (at `merge`, when given).
pub fn log_has(log: &str, repo: &str, pr: u64, merge: Option<&str>) -> bool {
    log_merges(log, repo, pr).any(|m| merge.is_none_or(|want| m.eq_ignore_ascii_case(want)))
}

/// The merge commit of the newest `landed.log` line for `repo #pr`.
pub fn log_merge(log: &str, repo: &str, pr: u64) -> Option<String> {
    log_merges(log, repo, pr).last().map(String::from)
}

/// The merge commits of the `landed.log` lines for `repo #pr` in `log`, oldest first.
pub fn log_merges_of(log: &str, repo: &str, pr: u64) -> Vec<String> {
    log_merges(log, repo, pr).map(String::from).collect()
}

/// The merge commits of the `landed.log` lines for `repo #pr`, oldest first.
fn log_merges<'a>(log: &'a str, repo: &'a str, pr: u64) -> impl Iterator<Item = &'a str> {
    let number = format!("#{pr}");
    log.lines().filter_map(move |l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        (w.len() >= 4 && w[1] == repo && w[2] == number).then(|| w[3])
    })
}

/// [`log_merges_of`] over the hub's `landed.log`.
pub async fn logged_merges(bus: &Bus, repo: &str, pr: u64) -> Result<Vec<String>> {
    Ok(bus
        .state_get(state::KEY_LANDED)
        .await?
        .map(|e| log_merges_of(&e.value, repo, pr))
        .unwrap_or_default())
}

/// [`log_has`] over the hub's `landed.log`.
pub async fn landed(bus: &Bus, repo: &str, pr: u64, merge: Option<&str>) -> Result<bool> {
    Ok(bus
        .state_get(state::KEY_LANDED)
        .await?
        .is_some_and(|e| log_has(&e.value, repo, pr, merge)))
}

/// [`log_merge`] over the hub's `landed.log`.
pub async fn landed_merge(bus: &Bus, repo: &str, pr: u64) -> Result<Option<String>> {
    Ok(bus
        .state_get(state::KEY_LANDED)
        .await?
        .and_then(|e| log_merge(&e.value, repo, pr)))
}

/// Hub landing-progress reader backed by [`read`] and [`logged_merges`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HubProgress;

impl crate::bump::LandingProgress for HubProgress {
    async fn active_landing_head(&self, bus: &Bus, repo: &str, pr: u64) -> Result<Option<String>> {
        Ok(read(bus, repo, pr).await?.map(|p| p.head))
    }

    async fn logged_merges(&self, bus: &Bus, repo: &str, pr: u64) -> Result<Vec<String>> {
        logged_merges(bus, repo, pr).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_the_log() {
        let mut p = Progress::intent("h");
        assert!(!p.has(MAIN));
        p.mark(MAIN);
        p.mark(MAIN);
        assert_eq!(p.done, [MAIN]);
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Progress>(&text).unwrap(), p);
        assert!(text.contains("\"by\":\"controller\""), "{text}");
        assert!(!text.contains("sent") && !text.contains("uuid"), "{text}");
        // Legacy records are the controller's. They cannot prove no dispatch.
        let old: Progress =
            serde_json::from_str("{\"head\":\"h\",\"done\":[],\"updated_at\":\"t\"}").unwrap();
        assert!(!old.pre_dispatch);
        assert_eq!(
            (old.by, old.sent, old.uuid),
            (Lander::Controller, false, None)
        );
        let mut c = Progress::intent_by("h", Lander::Coordinator);
        c.sent = true;
        c.uuid = Some("u-1".into());
        let text = serde_json::to_string(&c).unwrap();
        assert!(text.contains("\"by\":\"coordinator\"") && text.contains("\"sent\":true"));
        assert_eq!(serde_json::from_str::<Progress>(&text).unwrap(), c);
        // An owner this does not know: unreadable, not taken for the controller's.
        assert!(serde_json::from_str::<Progress>(&text.replace("coordinator", "x")).is_err());
        assert!(hgl_ai_proto::check_state_key(&key("hgl-compiler", 1037)).is_ok());
        let log = "20260105T120000Z alpha #7 m7\n20260105T120100Z alpha #70 m70\n";
        assert!(log_has(log, "alpha", 7, None));
        assert!(log_has(log, "alpha", 7, Some("m7")));
        assert!(!log_has(log, "alpha", 7, Some("m8")));
        assert!(!log_has(log, "alpha", 8, None));
        assert!(!log_has(log, "beta", 7, None));
        assert_eq!(log_merge(log, "alpha", 7).as_deref(), Some("m7"));
        assert_eq!(log_merge(log, "alpha", 70).as_deref(), Some("m70"));
        assert_eq!(log_merge(log, "alpha", 8), None);
    }
}
