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
    /// 1 when the reviewer has no receipt on the pull request, else one more than the heads
    /// it has reviewed there (a merge-only review is not a round).
    pub round: u32,
    /// The full head of the reviewer's latest receipt, from round 2 on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<String>,
    /// The findings receipts at `earlier`, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<StampedFinding>,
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
            round: 1,
            earlier: None,
            findings: vec![],
        };
        first.validate().unwrap();
        let later = ReviewStamp {
            round: 2,
            earlier: Some("a".repeat(40)),
            findings: vec![StampedFinding::new(
                7,
                seat("r1"),
                "https://x/pulls/3",
                "one\ntwo",
            )],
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
