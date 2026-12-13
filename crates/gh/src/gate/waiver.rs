//! ROLE-11, hgl-ai#2062. A waiver belongs to one clean GPT review at the actual head.
use std::collections::BTreeSet;

use hgl_ai_proto::{Family, ReceiptKind, ReviewReceipt, Verdict};

/// Only the final line of PROTO-19 evidence can grant a waiver. Conflicting,
/// quoted, empty and malformed verdicts leave the independent-family rule intact.
pub(crate) fn reason(receipt: &ReviewReceipt) -> Option<&str> {
    if receipt.kind != ReceiptKind::Review
        || receipt.verdict != Verdict::Clean
        || receipt.family != Family::Gpt
    {
        return None;
    }
    let mut lines = receipt.evidence.trim_end().lines();
    let reason = lines
        .next_back()?
        .strip_prefix("second family: not needed (")?
        .strip_suffix(')')?
        .trim();
    if reason.is_empty()
        || reason.chars().any(char::is_control)
        || lines.any(|line| line.trim_start().starts_with("second family:"))
    {
        return None;
    }
    Some(reason)
}

/// Populated only for exclusively GPT-authored work. Never infer independence
/// from a missing author seat or waive the signing architect's exclusion.
#[derive(Clone, Copy, Default)]
pub(crate) struct Policy<'a>(Option<&'a BTreeSet<String>>);

impl<'a> Policy<'a> {
    pub(crate) fn new(enabled: bool, gpt_authors: &'a BTreeSet<String>, gpt_signed: bool) -> Self {
        Self((enabled && !gpt_signed && !gpt_authors.is_empty()).then_some(gpt_authors))
    }

    pub(crate) fn permits(self, reviewer: &str) -> bool {
        self.0.is_some_and(|authors| !authors.contains(reviewer))
    }
}
