//! The round, earlier head and findings a review request carries, by code (hgl-ai#1798,
//! owner ruling C of hgl-ai#1794). One history, one function: the pool and the send-time
//! step of `hgl-ai note send --kind review` both build it from the notes, so a request for
//! one reviewer at one head carries the same stamp whoever sends it and across a restart
//! (PC-10, PC-11).

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{
    HostRecord, Kind, Note, ReviewStamp, Seat, StampedFinding, TaskKey, Verdict,
    review_stamp::MAX_STAMP_FINDINGS,
};

use super::{HISTORY_PAGE, original, review_sequence};
use crate::{Result, Settings, forge, state};

/// A merge-only review (ROLE-11) has its own request, and is not a round.
pub(crate) fn is_merge_only(body: &str) -> bool {
    body.lines().nth(2).is_some_and(|line| {
        line.starts_with("Review only the merge of ")
            || line.starts_with("Review only the merge and its resolution since ")
    })
}

struct Seen {
    /// The first copy of the receipt note: a forward keeps its original's sequence.
    seq: u64,
    reviewer: Seat,
    head: String,
    verdict: Verdict,
    evidence: String,
}

#[derive(Default)]
struct PullReviews {
    /// The receipts by their original's identity: a copy forwarded to the controller is
    /// the same receipt.
    receipts: BTreeMap<u64, Seen>,
    /// Heads asked for a merge-only review: a receipt there is not a round.
    merge_heads: BTreeSet<String>,
}

/// Every review receipt of the retained notes, by pull request, whatever head it is at.
#[derive(Default)]
pub(crate) struct StampHistory {
    pulls: BTreeMap<TaskKey, PullReviews>,
}

impl StampHistory {
    /// `id` is the note's `Nats-Msg-Id`.
    pub(crate) fn record(
        &mut self,
        item: &StreamNote,
        id: Option<&str>,
        settings: &Settings,
        hosts: &[HostRecord],
    ) {
        let n = &item.note;
        if n.recipient.is_reserved() || hgl_ai_proto::is_protected_build_subject(&item.subject) {
            return;
        }
        match n.kind {
            Kind::Review
                if (n.sender == settings.controller || n.sender == settings.coord_seat)
                    && is_merge_only(&n.body) =>
            {
                if let (Some(key), Some(head)) = (n.task(), &n.head) {
                    self.pulls
                        .entry(key)
                        .or_default()
                        .merge_heads
                        .insert(head.clone());
                }
            }
            Kind::Receipt => {
                let Some(receipt) =
                    state::bound_receipt(&settings.owner, n, n.recipient == settings.controller)
                        .filter(|r| r.kind == hgl_ai_proto::ReceiptKind::Review)
                        .filter(|r| state::reviewer_family_matches(hosts, r) == Some(true))
                else {
                    return;
                };
                let key = TaskKey {
                    repo: receipt.repo.clone(),
                    issue: receipt.pr,
                };
                let seq = review_sequence(item.seq, id);
                let seen = self
                    .pulls
                    .entry(key)
                    .or_default()
                    .receipts
                    .entry(original(n))
                    .or_insert(Seen {
                        seq,
                        reviewer: receipt.reviewer.clone(),
                        head: receipt.head.clone(),
                        verdict: receipt.verdict,
                        evidence: receipt.evidence.clone(),
                    });
                seen.seq = seen.seq.min(seq);
            }
            _ => {}
        }
    }

    /// The stamp of a request to `reviewer` for `pull` at `head`. Only receipts at other
    /// heads count, so a receipt at `head` itself (a renewed request) never moves it, and a
    /// reviewer new to the pull request is in round 1 whenever it is asked.
    pub(crate) fn stamp(
        &self,
        pull: &TaskKey,
        reviewer: &Seat,
        head: &str,
        link: &str,
    ) -> ReviewStamp {
        let none = PullReviews::default();
        let past = self.pulls.get(pull).unwrap_or(&none);
        let mine = past.receipts.values().filter(|seen| {
            &seen.reviewer == reviewer
                && seen.head != head
                && !past.merge_heads.contains(&seen.head)
        });
        let heads: BTreeSet<&str> = mine.clone().map(|seen| seen.head.as_str()).collect();
        let latest = mine.max_by_key(|seen| (seen.seq, &seen.head));
        let Some(latest) = latest else {
            return ReviewStamp {
                stream: None,
                earlier_scope: None,
                review_base: None,
                round: 1,
                earlier: None,
                findings: Vec::new(),
                set: None,
            };
        };
        let mut findings: Vec<&Seen> = past
            .receipts
            .values()
            .filter(|seen| seen.head == latest.head && seen.verdict == Verdict::Findings)
            .collect();
        findings.sort_by_key(|seen| (seen.seq, &seen.reviewer));
        ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: u32::try_from(heads.len() + 1).unwrap_or(u32::MAX),
            earlier: Some(latest.head.clone()),
            findings: findings
                .into_iter()
                .take(MAX_STAMP_FINDINGS)
                .map(|seen| {
                    StampedFinding::new(seen.seq, seen.reviewer.clone(), link, &seen.evidence)
                })
                .collect(),
            set: None,
        }
    }
}

/// Stamp a `review` request from the pull request's history on the hub, replacing whatever
/// the sender put in `review`. Not a request for a merge-only review, and not a note
/// without a task and a full head: those carry no round.
pub async fn stamp_review(bus: &Bus, settings: &Settings, note: &mut Note) -> Result<()> {
    note.review = None;
    if !carries_round(note) {
        return Ok(());
    }
    let hosts = bus.hosts().await?;
    let mut history = StampHistory::default();
    let mut from = 1;
    while let (notes, Some(last)) = bus
        .read_note_history_page_with_ids(from, HISTORY_PAGE)
        .await?
    {
        for (item, id) in &notes {
            history.record(item, id.as_deref(), settings, &hosts);
        }
        from = last + 1;
    }
    apply(&history, settings, note);
    if let (Some(key), Some(stamp)) = (note.task(), &mut note.review) {
        history
            .authenticate_scope(bus, settings, &key, &note.recipient, stamp)
            .await?;
    }
    Ok(())
}

impl StampHistory {
    /// Round numbers and finding links are advisory. Only verified coverage
    /// at the original sequence may narrow the next review to a fix diff.
    pub(super) async fn authenticate_scope(
        &self,
        bus: &Bus,
        s: &Settings,
        key: &TaskKey,
        seat: &Seat,
        stamp: &mut ReviewStamp,
    ) -> Result<()> {
        if let Some(head) = stamp.earlier.as_deref()
            && let Some(seq) = self
                .pulls
                .get(key)
                .into_iter()
                .flat_map(|p| p.receipts.values())
                .filter(|r| &r.reviewer == seat && r.head == head)
                .map(|r| r.seq)
                .max()
        {
            stamp.earlier_scope = Box::pin(crate::gate::policy::VerifiedReviews::prior_scope(
                bus, s, &key.repo, key.issue, head, seat, seq,
            ))
            .await?;
        }
        Ok(())
    }
}

fn carries_round(note: &Note) -> bool {
    note.kind == Kind::Review
        && !is_merge_only(&note.body)
        && note.task().is_some()
        && note.head.is_some()
}

/// The send-time step on a history: what the pool's request carries too.
fn apply(history: &StampHistory, settings: &Settings, note: &mut Note) {
    note.review = None;
    if !carries_round(note) {
        return;
    }
    let (Some(task), Some(head)) = (note.task(), note.head.as_deref()) else {
        return;
    };
    let link = forge::pr_url(settings, &task.repo, task.issue);
    note.review = Some(history.stamp(&task, &note.recipient, head, &link));
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Family, Role, Runtime, SeatRecord};

    const LINK: &str = "https://forge.example/o/alpha/pulls/7";

    fn h(c: char) -> String {
        c.to_string().repeat(40)
    }

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    /// The controller's and the reviewers' notes of one pull request, scripted.
    struct Script {
        settings: Settings,
        hosts: Vec<HostRecord>,
        history: StampHistory,
        seq: u64,
        clock: u64,
    }

    impl Script {
        fn new() -> Self {
            let mut cfg = hgl_ai_config::Config::new("test");
            cfg.github.owner = "owner".into();
            cfg.github.controller = "controller".into();
            cfg.github.coord_seat = "coord".into();
            let hosts = vec![HostRecord {
                policy: Default::default(),
                power: Default::default(),
                host: "test".into(),
                seats: ["r1", "r2", "r3"]
                    .into_iter()
                    .map(|name| SeatRecord {
                        profile: None,
                        seat: seat(name),
                        role: Role::Reviewer,
                        runtime: Runtime::Codex,
                        family: Family::Gpt,
                        model: "m".into(),
                        effort: None,
                        turn: None,
                        held: None,
                        activity: None,
                    })
                    .collect(),
                memcap_gb: 64,
                work_root_free_gb: 200,
                min_free_gb: None,
                free_measured: false,
                bridge: None,
                seat_builds: None,
                accounts_capable: false,
                updated_at: hgl_ai_proto::utc_now_stamp(),
            }];
            Script {
                settings: Settings::from_config(&cfg).unwrap(),
                hosts,
                history: StampHistory::default(),
                seq: 0,
                clock: 0,
            }
        }

        fn key() -> TaskKey {
            TaskKey {
                repo: "alpha".into(),
                issue: 7,
            }
        }

        /// A findings or clean receipt of `reviewer` at `head`, sent to the controller.
        fn receipt(&mut self, reviewer: &str, head: &str, verdict: Verdict, evidence: &str) -> u64 {
            let body = serde_json::json!({
                "repo": "alpha", "pr": 7, "head": head, "main": h('9'),
                "reviewer": reviewer, "family": "gpt", "model": "m",
                "verdict": verdict, "evidence": evidence, "limitations": "unit",
            })
            .to_string();
            let mut note = Note::new(seat(reviewer), seat("controller"), Kind::Receipt, body);
            note.repo = Some("alpha".into());
            note.issue = 7;
            note.head = Some(head.into());
            self.clock += 1;
            note.created_at = format!("20261211T{:06}Z", self.clock);
            self.deliver(note, None)
        }

        fn deliver(&mut self, note: Note, id: Option<&str>) -> u64 {
            self.seq += 1;
            let mut item = StreamNote::new(self.seq, note);
            item.msg_id = id.map(str::to_string);
            self.history.record(&item, id, &self.settings, &self.hosts);
            self.seq
        }

        fn merge_request(&mut self, to: &str, head: &str) {
            let body = format!(
                "[coord] Review: alpha#7 at {}\n\nReview only the merge of {} and its resolution since {}.\n",
                &head[..12],
                h('9'),
                h('1')
            );
            let mut note = Note::new(seat("coord"), seat(to), Kind::Review, body);
            note.repo = Some("alpha".into());
            note.issue = 7;
            note.head = Some(head.into());
            self.deliver(note, None);
        }

        fn stamp(&self, reviewer: &str, head: &str) -> ReviewStamp {
            self.history
                .stamp(&Self::key(), &seat(reviewer), head, LINK)
        }
    }

    #[test]
    fn the_first_request_is_round_one_and_names_nothing_earlier() {
        let s = Script::new();
        let stamp = s.stamp("r1", &h('a'));
        assert_eq!(
            stamp,
            ReviewStamp {
                stream: None,
                earlier_scope: None,
                review_base: None,
                round: 1,
                earlier: None,
                findings: vec![],
                set: None,
            }
        );
        stamp.validate().unwrap();
    }

    #[test]
    fn a_second_request_after_findings_is_round_two_with_the_earlier_head_and_its_findings() {
        let mut s = Script::new();
        let first = s.receipt("r1", &h('a'), Verdict::Findings, "src/x.rs:4 P2 leaks");
        let stamp = s.stamp("r1", &h('b'));
        assert_eq!(stamp.round, 2);
        assert_eq!(stamp.earlier, Some(h('a')));
        assert_eq!(stamp.findings.len(), 1);
        assert_eq!(stamp.findings[0].seq, first);
        assert_eq!(stamp.findings[0].reviewer, seat("r1"));
        assert_eq!(stamp.findings[0].link, LINK);
        assert_eq!(stamp.findings[0].text, "src/x.rs:4 P2 leaks");
        stamp.validate().unwrap();
        // A third head, after the second findings receipt, is round 3 and names that head.
        let second = s.receipt("r1", &h('b'), Verdict::Findings, "src/y.rs:9 P1");
        let stamp = s.stamp("r1", &h('c'));
        assert_eq!((stamp.round, stamp.earlier.as_ref()), (3, Some(&h('b'))));
        assert_eq!(stamp.findings.len(), 1);
        assert_eq!(stamp.findings[0].seq, second);
    }

    #[test]
    fn a_reviewer_joining_at_the_first_ones_round_two_is_in_round_one() {
        let mut s = Script::new();
        s.receipt("r1", &h('a'), Verdict::Findings, "one");
        s.receipt("r1", &h('b'), Verdict::Clean, "clean");
        let joiner = s.stamp("r2", &h('c'));
        assert_eq!((joiner.round, joiner.earlier), (1, None));
        assert!(joiner.findings.is_empty());
        assert_eq!(s.stamp("r1", &h('c')).round, 3);
    }

    #[test]
    fn a_renewed_request_at_the_same_head_carries_the_same_stamp() {
        let mut s = Script::new();
        s.receipt("r1", &h('a'), Verdict::Findings, "one");
        let before = s.stamp("r1", &h('b'));
        // The reviewer answers the request at b; asking again at b changes nothing.
        s.receipt("r1", &h('b'), Verdict::Findings, "two");
        assert_eq!(s.stamp("r1", &h('b')), before);
    }

    #[test]
    fn a_receipt_forwarded_to_the_controller_counts_once() {
        let mut s = Script::new();
        let seq = s.receipt("r1", &h('a'), Verdict::Findings, "one");
        // The coordinator's copy: same note, another recipient, its own sequence.
        let mut copy = Note::new(
            seat("r1"),
            seat("controller"),
            Kind::Receipt,
            serde_json::json!({
                "repo": "alpha", "pr": 7, "head": h('a'), "main": h('9'),
                "reviewer": "r1", "family": "gpt", "model": "m",
                "verdict": "findings", "evidence": "one", "limitations": "unit",
            })
            .to_string(),
        );
        copy.repo = Some("alpha".into());
        copy.issue = 7;
        copy.head = Some(h('a'));
        copy.created_at = "20261211T000001Z".into();
        s.deliver(copy, Some(&format!("coord-routing-{seq}")));
        let stamp = s.stamp("r1", &h('b'));
        assert_eq!((stamp.round, stamp.findings.len()), (2, 1));
        assert_eq!(stamp.findings[0].seq, seq, "the original's sequence");
    }

    #[test]
    fn a_merge_only_review_is_not_a_round() {
        let mut s = Script::new();
        s.receipt("r1", &h('a'), Verdict::Findings, "one");
        s.merge_request("r1", &h('b'));
        s.receipt("r1", &h('b'), Verdict::Clean, "merge is fine");
        let stamp = s.stamp("r1", &h('c'));
        assert_eq!((stamp.round, stamp.earlier), (2, Some(h('a'))));
    }

    #[test]
    fn a_receipt_whose_family_does_not_match_the_host_is_not_counted() {
        let mut s = Script::new();
        s.hosts.clear();
        s.receipt("r1", &h('a'), Verdict::Findings, "forged");
        assert_eq!(s.stamp("r1", &h('b')).round, 1);
    }

    #[test]
    fn text_from_a_receipt_is_bounded_and_on_one_line() {
        let mut s = Script::new();
        let evidence = format!("first\nsecond {}", "x".repeat(5000));
        s.receipt("r1", &h('a'), Verdict::Findings, &evidence);
        let stamp = s.stamp("r1", &h('b'));
        stamp.validate().unwrap();
        assert!(!stamp.findings[0].text.contains('\n'));
        assert!(stamp.findings[0].text.len() <= hgl_ai_proto::review_stamp::MAX_FINDING_TEXT);
    }

    #[test]
    fn a_hand_request_is_stamped_as_the_pools_is_and_the_sender_cannot_change_it() {
        let mut s = Script::new();
        s.receipt("r1", &h('a'), Verdict::Findings, "one");
        let link = forge::pr_url(&s.settings, "alpha", 7);
        let pool = s.history.stamp(&Script::key(), &seat("r1"), &h('b'), &link);
        let request = |sender: &str, body: &str| {
            let mut note = Note::new(seat(sender), seat("r1"), Kind::Review, body);
            note.repo = Some("alpha".into());
            note.issue = 7;
            note.head = Some(h('b'));
            note
        };
        let mut hand = request("controller", "Review alpha#7 please");
        // A claim in the sender's own hands is replaced.
        hand.review = Some(ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 9,
            earlier: Some(h('f')),
            findings: vec![],
            set: None,
        });
        apply(&s.history, &s.settings, &mut hand);
        assert_eq!(hand.review.as_ref(), Some(&pool));
        hand.validate().unwrap();
        // The pool's note and the hand note for the same reviewer and head are one stamp.
        let mut pooled = request("coord", "[coord] Review: alpha#7\n\nReady from w1.\n");
        apply(&s.history, &s.settings, &mut pooled);
        assert_eq!(pooled.review, hand.review);
        // A merge-only request keeps its own form and is not a round.
        let mut merge = request(
            "coord",
            "[coord] Review: alpha#7 at aaa\n\nReview only the merge of x and its resolution since y.\n",
        );
        merge.review = Some(pool);
        apply(&s.history, &s.settings, &mut merge);
        assert_eq!(merge.review, None);
        // Only a review request carries a round.
        let mut other = request("controller", "Review alpha#7 please");
        other.kind = Kind::Note;
        other.review = hand.review.clone();
        assert!(other.validate().is_err());
    }
}
