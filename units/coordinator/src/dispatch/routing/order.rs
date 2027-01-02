use super::*;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Intent {
    pub(super) head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) branch: Option<String>,
    pub(super) pr: u64,
    pub(super) action: String,
    pub(super) recipient: Option<Seat>,
    pub(super) reason: String,
    // Digest of an escalation's reason before its bound, which can change.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) whole: String,
    // The designer's turn whose end caused a contract-read escalation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cause: Option<String>,
    #[serde(default)]
    pub(super) missing: Option<Missing>,
    // What a park waits for, if that ends with no person's help.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) waits: Option<For>,
    // Whether a rule about places, holds or the pause can move a park that has no wait.
    // None in one that an earlier version saved: it is not known there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rule_frees: Option<bool>,
    // The worker this step binds or reuses: a reviewer, or the implementor
    // that takes over a pin update.
    pub(super) reviewer: Option<(Worker, Binding)>,
    // Whether the stage takes a reviewer by its effort. None in a review that
    // an earlier version saved: it is not known there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) needs_effort: Option<bool>,
    // The rule behind a send-back, and the note's whole text. Later evidence
    // for the same head must not change a note that may already be out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) text: Option<String>,
    // The `main` that the head conflicts with, for a send-back's note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) conflict: Option<String>,
    // What that rests on, where the forge alone states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) clash: Option<Box<sendback::Clash>>,
    // The EVT place of the architect's objection that a send-back is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) objection: Option<u64>,
    // The same objection, told from any other at that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) objected: Option<Named>,
    // The findings that a send-back's note is for. An earlier
    // version did not save them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) told_findings: Option<Vec<Named>>,
    // The send-back is for those findings and for nothing else, and its note has the
    // whole of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) mends: bool,
    // The EVT place of the designer's edits that a send-back has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) edits: Option<u64>,
    // The note has less than the whole of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) excerpt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) architect_whole: bool,
    // The note has none of its text, so no Ready can dispute it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) untold: bool,
    pub(super) stamp: Option<Value>,
    pub(super) answered: Option<u64>,
    // The author's words that go with a review request. A second Ready
    // at the head does not make another request of it, so no plan has them and
    // no comparison counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) words: Option<String>,
    // The `main` before the landing, for the review of a landed change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Missing {
    pub(super) rule: String,
    pub(super) path: String,
    pub(super) stage: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in super::super) struct Order {
    pub(super) id: String,
    pub(super) trigger: u64,
    // The EVT of what it was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) trigger_origin: Option<Origin>,
    #[serde(default)]
    pub(super) visit: u64,
    // The EVT that `visit` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) visit_origin: Option<Origin>,
    pub(super) intent: Intent,
    pub(super) revision: Revision,
    pub(super) supersedes: Option<String>,
    pub(super) bind: bool,
    pub(super) sent: bool,
    // It repeats the request that it supersedes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) again: Option<ask_again::Again>,
    // The operator's step that asked for it past an open question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<Box<crate::events::AskedBy>>,
}

pub(crate) fn control(rules: &Rules, role: &str) -> Option<Seat> {
    let mut seats = rules
        .seat
        .iter()
        .filter(|s| s.role.as_deref() == Some(role));
    let name = seats.next()?.name.clone();
    seats.next().is_none().then_some(Seat::Control { name })
}

/// Why a review is escalated: as the bounds in force cut it, and whole.
pub(super) struct Why {
    pub(super) text: String,
    pub(super) whole: String,
}

/// Bound the text of a routing `note.escalate.v1` to the contract limit,
/// naming the decision that holds the full reason when cut.
pub(super) fn bound_escalation(text: String, decision_id: &str) -> String {
    if text.len() <= unserved::ESCALATION {
        return text;
    }
    let tail = format!("… (cut here; decision {decision_id} has the rest)");
    let room = unserved::ESCALATION.saturating_sub(tail.len());
    let mut end = text.len().min(room);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{tail}", &text[..end])
}

pub(in super::super) async fn published(
    hub: &dyn Hub,
    draft: &Draft,
    to: Option<&Seat>,
) -> Result<Option<u64>> {
    let Some(m) = hub
        .fetch(draft.id.as_deref().context("missing routing id")?)
        .await?
    else {
        return Ok(None);
    };
    ensure!(
        matches_draft(hub, &m, draft, to),
        "review routing id already used"
    );
    Ok(Some(m.place.seq))
}

pub(in super::super) fn matches_draft(
    hub: &dyn Hub,
    m: &Message,
    draft: &Draft,
    to: Option<&Seat>,
) -> bool {
    draft.id.as_deref() == Some(m.env.id.as_str())
        && m.env.sender == hub.identity()
        && m.env.kind == draft.kind
        && m.env.v == draft.v
        && m.env.about == draft.about
        && to.is_none_or(|seat| m.env.recipient().as_ref() == Some(seat))
        && m.body == draft.body
}
