//! What a review request carries by code: the round, the earlier head and the findings to
//! check (hgl-ai#1798, owner ruling C of hgl-ai#1794). The sender of a request neither
//! writes nor changes it; `docs/roles.md` "Review rounds" is the rule it states.

use serde::{Deserialize, Serialize};

use crate::redact::single_line;
use crate::{ProtoError, Seat, check_head};

/// Most findings receipts a stamp lists; the rest are in the pull request's reviews.
pub const MAX_STAMP_FINDINGS: usize = 6;
/// Bytes of one receipt's text a stamp copies.
pub const MAX_FINDING_TEXT: usize = 1200;
/// Bytes of a review link.
pub const MAX_FINDING_LINK: usize = 512;

/// The round of a review request and what it asks to be checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewStamp {
    /// Filled locally by the bridge from the broker for each delivered member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    /// Earlier receipt main and optional delta predecessor for focused review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_scope: Option<(String, Option<String>)>,
    /// Authorized delta predecessor, independent of the checkout's merge base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_base: Option<String>,
    /// 1 when the reviewer has no receipt on the pull request, else one more than the heads
    /// it has reviewed there (a merge-only review is not a round).
    pub round: u32,
    /// The full head of the reviewer's latest receipt, from round 2 on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<String>,
    /// The findings receipts at `earlier`, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<StampedFinding>,
    /// The review set this request belongs to (hgl-ai#1769): the bridge runs every
    /// member's request in one turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<ReviewSet>,
}

/// Most members a review set lists.
pub const MAX_SET_MEMBERS: usize = 16;

/// Round 1 requests the coordinator sent one reviewer together, one `review` note each
/// (hgl-ai#1769). Every member's note carries the same set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSet {
    /// The stream sequence of the set's first Ready: with the repository, the set's name.
    pub id: u64,
    /// Each member's pull request and full head, in the order the requests are sent.
    pub members: Vec<SetMember>,
}

/// One pull request of a review set at the head it is asked at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMember {
    pub pr: u64,
    pub head: String,
}

/// The repository (bare name) and pull request a PROTO-19 receipt body names, read
/// leniently: the full validation is the router's.
pub fn receipt_names(body: &str) -> Option<(String, u64)> {
    let receipt: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let repo = receipt.get("repo")?.as_str()?;
    let repo = repo.rsplit_once('/').map_or(repo, |(_, name)| name);
    Some((repo.to_owned(), receipt.get("pr")?.as_u64()?))
}

impl ReviewSet {
    pub fn validate(&self) -> Result<(), ProtoError> {
        let bad = |why: &str| Err(ProtoError::Note(format!("review set: {why}")));
        if self.members.is_empty() || self.members.len() > MAX_SET_MEMBERS {
            return bad("1 to 16 members");
        }
        for (i, m) in self.members.iter().enumerate() {
            check_head(&m.head)?;
            if m.pr == 0 || self.members[..i].iter().any(|o| o.pr == m.pr) {
                return bad("each member is a distinct pull request");
            }
        }
        Ok(())
    }

    /// Whether `pr` at `head` is one of the members.
    pub fn has(&self, pr: u64, head: &str) -> bool {
        self.members.iter().any(|m| m.pr == pr && m.head == head)
    }
}

/// One findings receipt a request asks to be checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StampedFinding {
    /// The receipt note's stream sequence (the first copy of it).
    pub seq: u64,
    pub reviewer: Seat,
    /// Where the pull request's posted reviews are.
    pub link: String,
    /// The receipt's evidence, one bounded line.
    pub text: String,
}

impl StampedFinding {
    pub fn new(seq: u64, reviewer: Seat, link: &str, evidence: &str) -> Self {
        StampedFinding {
            seq,
            reviewer,
            link: single_line(link, MAX_FINDING_LINK),
            text: single_line(evidence.trim(), MAX_FINDING_TEXT),
        }
    }
}

impl ReviewStamp {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(base) = &self.review_base {
            check_head(base)?;
        }
        let bad = |why: &str| Err(ProtoError::Note(format!("review stamp: {why}")));
        if self.round == 0 {
            return bad("round starts at 1");
        }
        match (&self.earlier, self.round) {
            (None, 1) => {}
            (Some(head), r) if r > 1 => check_head(head)?,
            _ => return bad("an earlier head belongs to round 2 and later only"),
        }
        if self.earlier.is_none() && !self.findings.is_empty() {
            return bad("findings need an earlier head");
        }
        if self.findings.len() > MAX_STAMP_FINDINGS {
            return bad("too many findings");
        }
        if let Some(set) = &self.set {
            if self.round != 1 {
                return bad("only round 1 requests form a set");
            }
            set.validate()?;
        }
        for f in &self.findings {
            if f.text.len() > MAX_FINDING_TEXT + 3
                || f.link.len() > MAX_FINDING_LINK + 3
                || f.text.contains(['\n', '\r'])
                || f.link.contains(['\n', '\r'])
            {
                return bad("a finding's text or link is unbounded or has a line break");
            }
        }
        Ok(())
    }

    /// The request body's lines for this stamp: short, and the same for every sender.
    pub fn body_lines(&self) -> String {
        let mut s = format!("Round {}.", self.round);
        if let Some(earlier) = &self.earlier {
            s.push_str(&format!(" Earlier reviewed head: {earlier}."));
        }
        s.push('\n');
        if let Some(set) = &self.set {
            s.push_str(&format!(
                "One of a review set of {} sent together: one turn, a receipt and a posted review for each.\n",
                set.members.len()
            ));
        }
        for f in &self.findings {
            s.push_str(&format!(
                "Check: receipt {} by {} ({})\n",
                f.seq, f.reviewer, f.link
            ));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    #[test]
    fn a_stamp_is_round_one_without_an_earlier_head_and_later_with_one() {
        let first = ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 1,
            earlier: None,
            findings: vec![],
            set: None,
        };
        first.validate().unwrap();
        let later = ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 2,
            earlier: Some("a".repeat(40)),
            findings: vec![StampedFinding::new(
                7,
                seat("r1"),
                "https://x/pulls/3",
                "one\ntwo",
            )],
            set: None,
        };
        later.validate().unwrap();
        assert_eq!(later.findings[0].text, "one\\ntwo", "escaped to one line");
        let mut bad = later.clone();
        bad.round = 1;
        assert!(bad.validate().is_err());
        let mut bad = later.clone();
        bad.earlier = Some("abc".into());
        assert!(bad.validate().is_err(), "a full head only");
        let mut bad = first.clone();
        bad.findings = later.findings.clone();
        assert!(bad.validate().is_err());
        let mut bad = later.clone();
        bad.findings = vec![later.findings[0].clone(); MAX_STAMP_FINDINGS + 1];
        assert!(bad.validate().is_err());
        let mut bad = later;
        bad.findings[0].text = "x\ny".into();
        assert!(
            bad.validate().is_err(),
            "a hand-built stamp cannot break a line"
        );
    }

    #[test]
    fn a_review_set_is_round_one_lists_distinct_members_and_names_its_own_request() {
        let member = |pr, c: char| SetMember {
            pr,
            head: c.to_string().repeat(40),
        };
        let set = ReviewSet {
            id: 9,
            members: vec![member(7, 'a'), member(8, 'b')],
        };
        let stamp = ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 1,
            earlier: None,
            findings: vec![],
            set: Some(set.clone()),
        };
        stamp.validate().unwrap();
        assert!(stamp.body_lines().contains("One of a review set of 2"));
        let mut n = crate::Note::new(seat("coord"), seat("r1"), crate::Kind::Review, "Review");
        n.repo = Some("alpha".into());
        n.issue = 8;
        n.head = Some("b".repeat(40));
        n.review = Some(stamp.clone());
        n.validate().unwrap();
        n.head = Some("c".repeat(40));
        assert!(n.validate().is_err(), "its own head must be listed");
        n.head = Some("b".repeat(40));
        n.issue = 9;
        assert!(n.validate().is_err(), "its own pull request must be listed");
        for bad in [
            ReviewSet {
                id: 9,
                members: vec![],
            },
            ReviewSet {
                id: 9,
                members: vec![member(7, 'a'), member(7, 'b')],
            },
            ReviewSet {
                id: 9,
                members: vec![SetMember {
                    pr: 7,
                    head: "abc".into(),
                }],
            },
            ReviewSet {
                id: 9,
                members: (1..=17).map(|pr| member(pr, 'a')).collect(),
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let later = ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 2,
            earlier: Some("a".repeat(40)),
            findings: vec![],
            set: Some(set),
        };
        assert!(later.validate().is_err(), "only round 1 forms a set");
    }

    #[test]
    fn a_receipt_names_its_repository_and_pull_request() {
        assert_eq!(
            receipt_names(r#" {"repo":"owner/alpha","pr":7} "#),
            Some(("alpha".into(), 7))
        );
        assert_eq!(
            receipt_names(r#"{"repo":"alpha","pr":7}"#),
            Some(("alpha".into(), 7))
        );
        assert_eq!(receipt_names(r#"{"repo":"alpha"}"#), None);
        assert_eq!(receipt_names("Receipt: alpha#7"), None);
    }

    #[test]
    fn finding_text_is_bounded_and_redacted() {
        let f = StampedFinding::new(1, seat("r1"), "l", &"x".repeat(5000));
        assert!(f.text.len() <= MAX_FINDING_TEXT);
        let f = StampedFinding::new(
            1,
            seat("r1"),
            "l",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789 end",
        );
        assert!(!f.text.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
    }
}
