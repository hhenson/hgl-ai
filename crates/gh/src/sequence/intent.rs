//! The durable start of one successor: claimed with the predecessor's proof in one CAS,
//! published once under a stable message ID, then observed queued and admitted.

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, Lease, NOTES_MAX_AGE};
use hgl_ai_proto::{Kind, Note, Seat, TaskClass, TaskKey, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use super::{Item, LandingProof};
use crate::{Result, invalid};

/// How the assigned seat starts the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Start {
    /// The predecessor's landing removed the seat's tree: a fresh `assign` from the landed
    /// merge (PROTO-14 lets an assign newer than the recorded end start the task again).
    Assign,
    /// The seat keeps a live tree on another branch: a task-addressed note to that tree.
    Note,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Delivery {
    /// Persisted before publishing. Recovery reconciles the message ID before any resend.
    Claimed,
    /// Only a send conditional on this stream tail is authorized. The next
    /// holder closes that position before it can replace the authorization.
    Publishing {
        after: u64,
        #[serde(default)]
        stream_created: Option<String>,
    },
    /// The broker accepted the note at this stream sequence.
    Queued { seq: u64, at: String },
    /// The seat's bridge took the note into a tree or turn.
    Admitted {
        seq: u64,
        at: String,
        evidence: String,
    },
    /// Not retained and too old to resend safely: a visible delivery block.
    Ambiguous {
        since: String,
        /// Known queued sequence or the only possible slot of an uncertain send.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        /// A reservation without a publish acknowledgement needs message ID evidence.
        #[serde(default)]
        candidate: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub item: String,
    pub generation: u64,
    pub recipient: Seat,
    pub sender: Seat,
    pub start: Start,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TaskClass>,
    pub message_id: String,
    pub claimed_at: String,
    /// Legacy callers set claimed_at from an unbounded local clock.
    #[serde(default)]
    pub hub_claim: bool,
    /// The claimant's lease holder name.
    pub by: String,
    pub delivery: Delivery,
}

impl Intent {
    pub(super) fn check(&self) -> Result<()> {
        if self.message_id.is_empty()
            || self.message_id.len() > 256
            || self.by.is_empty()
            || self.by.len() > 256
            || parse_stamp(&self.claimed_at).is_none()
            || self.recipient.is_reserved()
        {
            return Err(invalid("invalid sequence start intent"));
        }
        Ok(())
    }

    /// Still owes a publish or a recovery decision.
    pub fn outstanding(&self) -> bool {
        matches!(
            self.delivery,
            Delivery::Claimed | Delivery::Publishing { .. } | Delivery::Ambiguous { .. }
        )
    }

    /// Under the sequence lease, recover an outstanding start before publishing
    /// or replacing its ID. Absence proves nothing beyond stream retention.
    pub(super) async fn reconcile_delivery(
        &self,
        bus: &Bus,
        lease: &mut Lease,
    ) -> Result<Delivery> {
        if let Delivery::Publishing {
            after,
            stream_created,
        } = &self.delivery
        {
            // Resolve even a timed-out publish by its one possible position.
            // Once closed, neither an old process nor a delayed broker request
            // can turn this negative observation into a publication.
            let seq = after
                .checked_add(1)
                .ok_or_else(|| invalid("invalid note position"))?;
            return Ok(
                match bus
                    .close_note_position(
                        stream_created.as_deref(),
                        *after,
                        &self.recipient,
                        &self.message_id,
                    )
                    .await?
                {
                    Some(true) => Delivery::Queued {
                        seq,
                        at: utc_stamp(Utc::now()),
                    },
                    Some(false) => Delivery::Claimed,
                    None => Delivery::Ambiguous {
                        since: utc_stamp(Utc::now()),
                        seq: Some(seq),
                        candidate: true,
                    },
                },
            );
        }
        if let Some(sent) = bus
            .retained_note(Some(&self.recipient), 1, &self.message_id)
            .await?
        {
            return Ok(Delivery::Queued {
                seq: sent.seq,
                at: utc_stamp(Utc::now()),
            });
        }
        let now = hub_time(lease).await?;
        if self.delivery == Delivery::Claimed && !self.within_retention(now) {
            return Ok(Delivery::Ambiguous {
                since: utc_stamp(now),
                seq: None,
                candidate: false,
            });
        }
        Ok(self.delivery.clone())
    }

    /// Measure at scan completion. Signing time cannot bound the age of a
    /// legacy claim, which may have been published by another process.
    fn within_retention(&self, hub_now: DateTime<Utc>) -> bool {
        self.hub_claim
            && parse_stamp(&self.claimed_at).is_some_and(|claimed| {
                (0..NOTES_MAX_AGE.as_secs() as i64).contains(&(hub_now - claimed).num_seconds())
            })
    }

    /// A manual binding supersedes an unresolved claim. Expiry can
    /// remove a queued note without erasing its broker acknowledgement.
    pub(super) fn confirmed_publication(mut self) -> Option<Self> {
        match self.delivery {
            Delivery::Queued { .. } => {}
            Delivery::Ambiguous {
                seq: Some(seq),
                candidate: false,
                ..
            } => {
                self.delivery = Delivery::Queued {
                    seq,
                    at: utc_stamp(Utc::now()),
                };
            }
            _ => return None,
        }
        Some(self)
    }

    pub fn queued_seq(&self) -> Option<u64> {
        match self.delivery {
            Delivery::Queued { seq, .. } | Delivery::Admitted { seq, .. } => Some(seq),
            _ => None,
        }
    }
}

pub(super) async fn hub_time(lease: &mut Lease) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(lease.refresh_timestamp().await?, 0)
        .ok_or_else(|| invalid("invalid hub timestamp"))
}

/// Stable across retries, restarts and racing publishers for the same claim.
pub fn message_id(digest: &str, generation: u64, item: &str, recipient: &Seat) -> String {
    format!("sequence-start/{digest}/g{generation}/{item}/{recipient}")
}

/// The one instruction for the claimed item. Rebuilt identically from the record on recovery.
pub fn instruction(
    task: &TaskKey,
    target_branch: &str,
    intent: &Intent,
    item: &Item,
    predecessor: &Item,
    proof: &LandingProof,
    last: bool,
) -> Note {
    let kind = match intent.start {
        Start::Assign => Kind::Assign,
        Start::Note => Kind::Note,
    };
    let parent = if last {
        "This is the final item: its pull request may close the parent issue."
    } else {
        "Keep the parent issue open: do not use a closing keyword for it."
    };
    let body = format!(
        "[sequence] Start sequence item {id}\n\
         Task {repo}#{issue}, item {id}, after {prev}: PR #{pr} at {head} merged as {merge} \
         into {target_branch} (acknowledged {at}).\n\
         Branch from the landed {target_branch} at {merge} and open one pull request for this \
         item through the normal review route. {parent}\n\n\
         {instructions}\n",
        id = item.id,
        repo = task.repo,
        issue = task.issue,
        prev = predecessor.id,
        pr = proof.binding.pr,
        head = proof.binding.head,
        merge = proof.merge,
        at = proof.acknowledged_at,
        instructions = item.instructions.trim_end(),
    );
    let mut note = Note::new(intent.sender.clone(), intent.recipient.clone(), kind, body);
    note.created_at = intent.claimed_at.clone();
    note.repo = Some(task.repo.clone());
    note.issue = task.issue;
    if intent.start == Start::Assign {
        note.base = Some(proof.merge.clone());
        note.class = intent.class;
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sequence::Binding;

    fn intent(start: Start) -> Intent {
        Intent {
            item: "B".into(),
            generation: 2,
            recipient: Seat::new("w1").unwrap(),
            sender: Seat::new("coord").unwrap(),
            start,
            class: None,
            message_id: message_id("ab", 2, "B", &Seat::new("w1").unwrap()),
            claimed_at: "20261207T180000Z".into(),
            hub_claim: true,
            by: "coord@test".into(),
            delivery: Delivery::Claimed,
        }
    }

    fn item(id: &str) -> Item {
        Item {
            id: id.into(),
            instructions: format!("Do {id}."),
            related_issues: vec![],
        }
    }

    fn proof() -> LandingProof {
        LandingProof {
            binding: Binding {
                pr: 41,
                head: "1".repeat(40),
            },
            target_branch: "trunk".into(),
            merge: "4".repeat(40),
            acknowledged_at: "20261207T175939Z".into(),
        }
    }

    #[test]
    fn the_instruction_is_identical_when_rebuilt_from_the_record() {
        let task = TaskKey {
            repo: "alpha".into(),
            issue: 7,
        };
        let build = |start| {
            instruction(
                &task,
                "trunk",
                &intent(start),
                &item("B"),
                &item("A"),
                &proof(),
                false,
            )
        };
        let note = build(Start::Assign);
        assert_eq!(note, build(Start::Assign));
        assert_eq!(note.msg_id(), build(Start::Assign).msg_id());
        assert_eq!(note.kind, Kind::Assign);
        assert_eq!(note.base.as_deref(), Some("4".repeat(40).as_str()));
        assert_eq!(note.task(), Some(task.clone()));
        assert!(note.body.contains("Keep the parent issue open"));
        assert!(note.body.starts_with("[sequence] Start sequence item B\n"));
        let note = build(Start::Note);
        assert_eq!(note.kind, Kind::Note);
        assert!(note.base.is_none());
        hgl_ai_bus::check_note(&note).unwrap();
    }

    #[test]
    fn the_message_id_names_generation_item_and_recipient() {
        let w1 = Seat::new("w1").unwrap();
        let w2 = Seat::new("w2").unwrap();
        let id = message_id("ab", 1, "B", &w1);
        assert_eq!(id, "sequence-start/ab/g1/B/w1");
        assert_ne!(id, message_id("ab", 2, "B", &w1));
        assert_ne!(id, message_id("ab", 1, "C", &w1));
        assert_ne!(id, message_id("ab", 1, "B", &w2));
    }

    #[test]
    fn only_hub_claims_have_a_retention_bound_at_scan_completion() {
        let mut start = intent(Start::Assign);
        let claimed = parse_stamp(&start.claimed_at).unwrap();
        let horizon = chrono::Duration::from_std(NOTES_MAX_AGE).unwrap();
        assert!(start.within_retention(claimed + horizon - chrono::Duration::seconds(1)));
        assert!(!start.within_retention(claimed + horizon));
        assert!(!start.within_retention(claimed - chrono::Duration::seconds(1)));
        start.hub_claim = false;
        assert!(!start.within_retention(claimed + chrono::Duration::hours(13 * 24 + 1)));
    }

    #[test]
    fn unconfirmed_starts_are_outstanding() {
        let mut start = intent(Start::Assign);
        assert!(start.outstanding());
        start.delivery = Delivery::Publishing {
            after: 1,
            stream_created: Some("123".into()),
        };
        assert!(start.outstanding());
        start.delivery = Delivery::Ambiguous {
            since: "20261207T180000Z".into(),
            seq: None,
            candidate: false,
        };
        assert!(start.outstanding());
        start.delivery = Delivery::Queued {
            seq: 9,
            at: "20261207T180000Z".into(),
        };
        assert!(!start.outstanding());
        assert_eq!(start.queued_seq(), Some(9));
        start.by.clear();
        assert!(start.check().is_err());
    }
}
