//! ROLE-11, hgl-ai#2062. A reviewer's recommendation for manual review.

use hgl_ai_proto::{Family, ReceiptKind, ReviewReceipt, Verdict};

/// Read a reason only from an unambiguous final line of PROTO-19 evidence.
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
