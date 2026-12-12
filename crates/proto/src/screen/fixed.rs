//! The fixed list (hgl-ai#1751): notes that always go to the main controller at once.
//!
//! The table is the one source. Code checks it before the model is asked and again
//! on the model's answer; `hgl-ai screen rule list --markdown` prints its text.
//! No rule, setting or model answer changes it.

use crate::{Kind, Note, Seat};

/// What code knows about a note when it decides. The caller fills the matter
/// flags from its records; a flag it cannot read stays false.
pub struct Facts<'a> {
    pub note: &'a Note,
    /// The broker subject the note arrived on.
    pub subject: &'a str,
    pub coord_seat: &'a str,
    pub operators: &'a [Seat],
    /// The first stage already handled an earlier note on this matter (item 7).
    pub handled_before: bool,
    /// The pull request was written by the owner (item 5).
    pub owner_pr: bool,
    /// A third round of findings, two verdicts that disagree at one head, or an
    /// author who disputes a finding (item 6).
    pub contested: bool,
}

pub struct Item {
    pub text: &'static str,
    applies: fn(&Facts) -> bool,
    /// Part of the text code does not check yet, and the issue that will.
    pub pending: Option<&'static str>,
}

/// The eight items of hgl-ai#1751, in order. Items 5 and 6 need the pull request's author
/// and review rounds, which the first-stage turn reads (hgl-ai#1764): until then code
/// does not check them, and the listing says so (`pending`). Item 8 holds by construction: the first
/// stage forwards a note no rule matches, a model answer that fails a check, and a
/// note with no decision in time.
pub const ITEMS: [Item; 8] = [
    Item {
        text: "A note from the owner, the console or the operator.",
        applies: from_owner_side,
        pending: None,
    },
    Item {
        text: "A `question`, a `blocked` or an `answer` from any seat.",
        applies: asks,
        pending: None,
    },
    Item {
        text: "A failed run, a soft-limit warning, an escalation from the coordinator, a builder's refusal or recovery notice.",
        applies: alarm,
        pending: None,
    },
    Item {
        text: "Anything that asks for a ruling, a permission, a credential, a deploy, a release or a force-merge, and anything marked security.",
        applies: needs_ruling,
        pending: None,
    },
    Item {
        text: "Any note about a pull request the owner wrote.",
        applies: |f| f.owner_pr,
        pending: Some("hgl-ai#1764"),
    },
    Item {
        text: "A third round of findings on one pull request, two verdicts that disagree at one head, and an author who disputes a finding.",
        applies: |f| f.contested,
        pending: Some("hgl-ai#1764"),
    },
    Item {
        text: "A second note on a matter the first stage already handled. A seat that disagrees reaches the main controller by replying.",
        applies: |f| f.handled_before,
        pending: None,
    },
    Item {
        text: "A note no rule matches with a clear answer, a model answer that fails a check, and a note with no decision after 2 minutes.",
        applies: |_| false,
        pending: Some("the 2-minute clause: hgl-ai#1766"),
    },
];

/// What the first stage never does (hgl-ai#1751), printed with the list.
pub const NEVER: &str = "It does not rule, assign work, approve, merge, land, ask the owner, write the decision log, change a label, a hold or a setting, choose the members of a batch, or judge whether a finding is right.";

/// The 1-based number of the first item that holds, if any.
pub fn first(facts: &Facts) -> Option<usize> {
    ITEMS
        .iter()
        .position(|item| (item.applies)(facts))
        .map(|i| i + 1)
}

fn from_owner_side(f: &Facts) -> bool {
    let sender = &f.note.sender;
    sender.is_reserved() || f.note.by.is_some() || f.operators.contains(sender)
}

fn asks(f: &Facts) -> bool {
    matches!(f.note.kind, Kind::Question | Kind::Blocked | Kind::Answer)
}

/// Coordinator notes that ask for nothing. Every other coordinator note is an alert,
/// an escalation or a priority, and goes on.
const COORD_QUIET: &[&str] = &[
    "[coord] landed",
    "[coord] review routing",
    "[coord] intake",
    "[coord] idle intake",
];

fn alarm(f: &Facts) -> bool {
    let body = f.note.body.trim_start().to_ascii_lowercase();
    let coord = f.note.sender.as_str() == f.coord_seat;
    crate::is_protected_build_subject(f.subject)
        || body.starts_with("[bridge]")
        || ["soft-limit", "soft limit", "run failed", "failed run"]
            .iter()
            .any(|cue| body.contains(cue))
        || coord && (f.note.kind != Kind::Note || !COORD_QUIET.iter().any(|q| body.starts_with(q)))
}

const RULING_TERMS: &[&str] = &[
    "ruling",
    "permission",
    "privilege",
    "authorize",
    "authorise",
    "grant access",
    "access to",
    "credential",
    "password",
    "api key",
    "private key",
    "access key",
    "nkey",
    "secret",
    "deploy",
    "release",
    "force-merge",
    "force merge",
    "security",
    "owner decision",
    "need a decision",
    "can we ",
    "may i ",
    "should we ",
    "should i ",
];

fn needs_ruling(f: &Facts) -> bool {
    let body = f.note.body.to_ascii_lowercase();
    RULING_TERMS.iter().any(|term| body.contains(term))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str) -> Seat {
        Seat::new(name).unwrap()
    }

    fn held(
        note: &Note,
        subject: &str,
        handled: bool,
        owner_pr: bool,
        contested: bool,
    ) -> Option<usize> {
        let operators = [seat("operator")];
        first(&Facts {
            note,
            subject,
            coord_seat: "coord",
            operators: &operators,
            handled_before: handled,
            owner_pr,
            contested,
        })
    }

    fn plain(note: &Note) -> Option<usize> {
        held(note, "hgl.notes.tier-two", false, false, false)
    }

    fn from(sender: &str, kind: Kind, body: &str) -> Note {
        Note::new(seat(sender), seat("tier-two"), kind, body)
    }

    #[test]
    fn each_item_forces_a_note() {
        // 1: the owner, the console, the operator, a note that carries an owner's handle.
        for sender in ["owner", "console", "operator"] {
            assert_eq!(
                plain(&from(sender, Kind::Note, "routine")),
                Some(1),
                "{sender}"
            );
        }
        let mut handle = from("w5", Kind::Note, "routine");
        handle.by = Some("HPH".into());
        assert_eq!(plain(&handle), Some(1));
        // 2: a question, a blocked or an answer, from any seat.
        for kind in [Kind::Question, Kind::Blocked, Kind::Answer] {
            assert_eq!(plain(&from("w5", kind, "routine")), Some(2), "{kind:?}");
        }
        // 3: alarms.
        for (sender, body) in [
            ("bridge-a", "[bridge] Dead letter: out-of-order seq 2"),
            ("w5", "[bridge] run failed"),
            ("w5", "approaching the soft-limit"),
            ("coord", "[coord] Escalated to controller: alpha#7"),
            ("coord", "[coord] Alert: lost phase 3 reply"),
            ("coord", "[coord] Priority: fleet-health fault"),
        ] {
            assert_eq!(plain(&from(sender, Kind::Note, body)), Some(3), "{body}");
        }
        let alert = from("builder-lab1", Kind::Note, "refused job");
        assert_eq!(
            held(&alert, "hgl.notes.builder.tier-two", false, false, false),
            Some(3)
        );
        assert_eq!(plain(&from("coord", Kind::Done, "digest")), Some(3));
        // 4: rulings and the like, and security.
        for body in [
            "Please make a ruling",
            "Permission to proceed",
            "Please share the credential",
            "Deploy it today",
            "Prepare the release",
            "May I force-merge?",
            "A security finding",
            "Need an owner decision",
        ] {
            assert_eq!(plain(&from("w5", Kind::Note, body)), Some(4), "{body}");
        }
        // 5, 6, 7: matter flags the caller reads from its records.
        let routine = from("w5", Kind::Note, "routine");
        assert_eq!(held(&routine, "s", false, true, false), Some(5));
        assert_eq!(held(&routine, "s", false, false, true), Some(6));
        assert_eq!(held(&routine, "s", true, false, false), Some(7));
        assert_eq!(
            held(&routine, "s", true, true, true),
            Some(5),
            "lowest item named"
        );
        assert_eq!(plain(&routine), None);
    }

    #[test]
    fn the_flow_the_first_stage_owns_is_not_on_the_list() {
        let mut ready = from(
            "w5",
            Kind::Ready,
            "Ready: hgl-ai#9 head abcdef passes the unit tests",
        );
        ready.repo = Some("hgl_core".into());
        ready.head = Some("a".repeat(40));
        assert_eq!(plain(&ready), None);
        let receipt = from("r9", Kind::Receipt, "{\"verdict\":\"clean\"}");
        assert_eq!(plain(&receipt), None);
        let signoff = from("architect", Kind::Note, "Signoff: hgl_spec#4 at abc");
        assert_eq!(plain(&signoff), None);
        let verdict = from("r-1a2b", Kind::Note, "build pass");
        assert_eq!(
            held(&verdict, "hgl.notes.r-1a2b", false, false, false),
            None
        );
        for body in [
            "[coord] Landed: an ordinary PR",
            "[coord] Review routing\n- digest",
            "[coord] Idle intake for r9",
        ] {
            assert_eq!(plain(&from("coord", Kind::Note, body)), None, "{body}");
        }
    }

    #[test]
    fn the_table_has_the_eight_items() {
        assert_eq!(ITEMS.len(), 8);
        assert!(ITEMS.iter().all(|item| !item.text.contains('\n')));
    }
}
