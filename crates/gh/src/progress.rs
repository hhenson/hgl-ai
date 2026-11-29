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
#[cfg(test)]
use crate::store;
use crate::{Result, state};

/// The steps after a merge, in order. `pins` only for `gh land` of a repository the
/// wrapper's pins follow; it runs after the landing lock is released.
pub const LANDED_LOG: &str = "landed.log";
pub const MAIN: &str = "main";
pub const NOTES: &str = "notes";
pub const COMMENT: &str = "comment";
pub const PINS: &str = "pins";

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
    /// The id GitHub gave the accepted request, to poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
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
            uuid: None,
            branch: None,
            pins: false,
            notes_at: None,
            updated_at: hgl_ai_proto::utc_now_stamp(),
        }
    }

    /// [`Progress::intent_by`] the controller.
    #[cfg(test)]
    pub(crate) fn intent(head: &str) -> Progress {
        Progress::intent_by(head, Lander::Controller)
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

    /// Record `m` as this landing's merge: its head and merge commit.
    pub fn set_merged(&mut self, m: &LandedMerge) {
        self.head = m.head().to_string();
        self.merge = Some(m.merge().to_string());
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

pub async fn read(bus: &Bus, repo: &str, pr: u64) -> Result<Option<Progress>> {
    Ok(read_rev(bus, repo, pr).await?.0)
}

/// [`read`], with the revision the record was read at (0: absent). A change made on what
/// was read is conditioned on it ([`write`], [`delete`]).
pub async fn read_rev(bus: &Bus, repo: &str, pr: u64) -> Result<(Option<Progress>, u64)> {
    #[cfg(test)]
    fault(bus, "read").await?;
    let Some(e) = bus.state_get(&key(repo, pr)).await? else {
        return Ok((None, 0));
    };
    match serde_json::from_str(&e.value) {
        Ok(p) => Ok((Some(p), e.revision)),
        Err(err) => {
            // Unreadable: a record with no head, never evidence and never deleted by a
            // tool (the intent's row 17): the verdict is BLOCKED.
            tracing::warn!(
                "{}: unreadable landing record ({err}); left as it is",
                key(repo, pr)
            );
            Ok((Some(Progress::default()), e.revision))
        }
    }
}

/// The error for a record that is no longer at the revision a change was decided on:
/// another lander wrote or deleted it, and it is left as it is.
fn changed(repo: &str, pr: u64) -> crate::Error {
    crate::Error::LeaseLost(format!(
        "the landing record {} changed since it was read (another lander's); left as it is",
        key(repo, pr)
    ))
}

/// Write the record only if it is still at `rev` (0: only if absent), the revision the
/// change was decided on; returns the new revision. Only [`crate::guard`] calls it.
pub(crate) async fn write(bus: &Bus, repo: &str, pr: u64, p: &Progress, rev: u64) -> Result<u64> {
    #[cfg(test)]
    fault(
        bus,
        if p.merge().is_some() {
            "merged"
        } else if p.sent {
            "sent"
        } else {
            "intent"
        },
    )
    .await?;
    let text = serde_json::to_string(p).expect("a landing record encodes");
    match bus.state_update(&key(repo, pr), &text, rev).await {
        Ok(r) => Ok(r),
        Err(hgl_ai_bus::BusError::Conflict { .. }) => Err(changed(repo, pr)),
        Err(e) => Err(e.into()),
    }
}

/// Delete the record only if it is still at `rev`; at 0 (read absent) nothing is deleted.
/// Only [`crate::guard`] calls it.
pub(crate) async fn delete(bus: &Bus, repo: &str, pr: u64, rev: u64) -> Result<()> {
    if rev == 0 {
        return Ok(());
    }
    match bus.state_update(&key(repo, pr), "", rev).await {
        Ok(_) => Ok(()),
        Err(hgl_ai_bus::BusError::Conflict { .. }) => Err(changed(repo, pr)),
        Err(e) => Err(e.into()),
    }
}

/// A test's injected hub failure: `test.fault.<what>` set fails the read or write `what`
/// once it is reached (`read`; `intent`, `sent`, `merged` writes; `step` writes).
#[cfg(test)]
pub(crate) async fn fault(bus: &Bus, what: &str) -> Result<()> {
    if bus
        .state_get(&format!("test.fault.{what}"))
        .await?
        .is_some()
    {
        return Err(crate::Error::Invalid(format!("injected {what} failure")));
    }
    Ok(())
}

/// A blind write, for a test to set the hub up.
#[cfg(test)]
pub(crate) async fn put_for_test(bus: &Bus, repo: &str, pr: u64, p: &Progress) -> Result<()> {
    let text = serde_json::to_string(p).expect("a landing record encodes");
    store::put_latest(bus, &key(repo, pr), &text).await?;
    Ok(())
}

/// A blind delete, for a test to set the hub up.
#[cfg(test)]
pub(crate) async fn delete_for_test(bus: &Bus, repo: &str, pr: u64) -> Result<()> {
    bus.state_del(&key(repo, pr)).await?;
    Ok(())
}

/// Whether `landed.log` holds a line for `repo #pr` (at `merge`, when given).
pub fn log_has(log: &str, repo: &str, pr: u64, merge: Option<&str>) -> bool {
    log_merges(log, repo, pr).any(|m| merge.is_none_or(|want| m == want))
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
        // A record written before `by`, `sent` and `uuid`: the controller's, not sent.
        let old: Progress =
            serde_json::from_str("{\"head\":\"h\",\"done\":[],\"updated_at\":\"t\"}").unwrap();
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
