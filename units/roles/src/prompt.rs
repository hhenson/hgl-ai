//! The task portions of v2 prompt::build.
use crate::{
    job::Job,
    limits::Limits,
    redact::{escape, redact, single_line},
    review::{Delta, Review, Scope},
    target::Ask,
    work::{Conflict, HYGIENE},
};
use serde_json::{Value, json};
use std::fmt::Write as _;

pub struct Context<'a> {
    pub job: &'a Job,
    pub file: &'a Value,
    pub held: Option<&'a str>,
    pub merge: Option<&'a Merge>,
    pub ready: &'a Ask,
}

/// The role's merge of main.
pub enum Merge {
    /// It waits for its commit: the base, what is left to settle and, where that is
    /// nothing, the files that both sides changed.
    Waits(String, Vec<Conflict>, Vec<String>),
    /// Not the one that a conflict sent back needs (hgl-ai#2991).
    Failed(String, String),
    /// Not the one that brings the branch up to date (hgl-ai#3793): why, and the conflicts.
    Without(String, Vec<Conflict>),
}

// v2 task_class. An assignment sets the class, a sendback only raises
// it. A replay in the same stream must not undo a more recent change.
fn task_class<'a>(job: &'a Job, file: &'a Value) -> Option<&'a str> {
    let mut class = file["class"].as_str();
    let mut at = file["class_seq"].as_u64().map(|seq| {
        (
            file["class_stream"]
                .as_i64()
                .map(i128::from)
                .or(job.notes_stream),
            seq,
        )
    });
    let mut by_seq = job.items().iter().collect::<Vec<_>>();
    by_seq.sort_by_key(|n| n.seq);
    let rank = |s: &str| {
        ["simple", "standard", "complex"]
            .iter()
            .position(|c| *c == s)
    };
    for item in by_seq {
        let pos = (job.notes_stream, item.seq);
        if at.is_some_and(|p| p >= pos) {
            continue;
        }
        let Some(new) = item.note["body"]["class"]
            .as_str()
            .filter(|s| rank(s).is_some())
        else {
            continue;
        };
        let kind = &item.note["env"]["kind"];
        if kind == "note.assign"
            || (kind == "note.sendback" && class.is_none_or(|old| rank(new) > rank(old)))
        {
            class = Some(new);
            at = Some(pos);
        }
    }
    class
}

pub fn build(c: Context<'_>) -> String {
    let j = c.job;
    let b = &j.binding;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "You are seat `{}` (implementor) on host `{}`, running {} with {} model `{}`. The hgl-ai bridge started this turn for the notes below.",
        j.serves(),
        b.host,
        b.runtime,
        b.family,
        b.model
    );
    let _ = write!(s, "Your task is {}#{}", j.repo(), j.issue());
    if let Some(branch) = c.file["branch"].as_str().filter(|name| {
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_.+-@".contains(&b))
    }) {
        let _ = write!(s, " on branch `{branch}`");
    }
    if let Some(class) = task_class(j, c.file) {
        let _ = write!(s, " ({class})");
    }
    s.push_str(". The checkout is the current directory. Git is not available in this turn.\nThe role commits what you leave as work in progress and pushes it at turn end. Do not build or test here, and end the turn without waiting for either. Return a JSON handoff with done, next, open, found and a layer array of {layer, line, rests_on}.\n");
    let _ = writeln!(s, "{HYGIENE}");
    if let Some(reason) = c.held {
        let _ = writeln!(s, "The previous round end was held. {reason}");
    }
    if let Some(merge) = c.merge {
        merging(&mut s, merge);
    }
    skills(&mut s, c.ready);
    if j.findings() {
        let _ = write!(
            s,
            "Dispute a finding\n{}",
            include_str!("../skills/dispute.md")
        );
    }
    context(j, &mut s);
    s
}

/// What a worker can ask of the builder, the tester and the helpers. It comes with the
/// role, so nothing is read from a home and v2's skill is not needed.
fn skills(s: &mut String, ready: &Ask) {
    let _ = write!(
        s,
        "Ask for a Ready build\n{}\n{}Ask for tests\n{}Ask for debugging\n{}Ask the owner\n{}Replies\n{}",
        ready.text(),
        include_str!("../skills/build.md"),
        include_str!("../skills/test.md"),
        include_str!("../skills/debug.md"),
        include_str!("../skills/ask.md"),
        include_str!("../skills/replies.md")
    );
}

fn merging(s: &mut String, merge: &Merge) {
    const MAX: usize = 200;
    let (base, conflicts, both) = match merge {
        Merge::Waits(base, conflicts, both) => (base, conflicts, both),
        Merge::Without(why, conflicts) => {
            let _ = writeln!(s, "This branch goes on without the newest main: {why}.");
            for c in conflicts {
                let _ = writeln!(s, "- {}: {}", c.path, c.kind);
            }
            return;
        }
        Merge::Failed(base, why) => {
            let _ = writeln!(
                s,
                "The role could not merge main at {base} for the conflict that was sent back: {why}. If you cannot clear that by editing files, report it with a `blocked` note."
            );
            return;
        }
    };
    let _ = writeln!(
        s,
        "The role merged main at {base} into the checkout. It makes the merge commit at turn end, from the files as you leave them."
    );
    if conflicts.is_empty() {
        if both.is_empty() {
            s.push_str("No conflict is left, and no file was changed on both sides.\n");
            return;
        }
        s.push_str("No conflict is left. Both sides changed these files. Check that the changes still work together:\n");
        for path in both {
            let _ = writeln!(s, "- {path}");
        }
        return;
    }
    s.push_str("Settle each conflicted file. Markers show this branch, the common base and main, and nothing is committed while one is left. A file without markers is committed as it is: edit, keep or delete it.\n");
    for c in conflicts.iter().take(MAX) {
        let markers = if c.marked { "" } else { ", no markers" };
        let _ = writeln!(s, "- {}: {}{markers}", c.path, c.kind);
    }
    if conflicts.len() > MAX {
        let _ = writeln!(s, "- and {} more", conflicts.len() - MAX);
    }
}

pub fn review(j: &Job, r: &Review, scope: &Scope) -> String {
    let b = &j.binding;
    let mut s = format!(
        "You are seat `{}` (reviewer) on host `{}`, running {} with {} model `{}`.\nReview {}#{} for task {}#{} at head {} on main {}. The task checkout is read-only. Do not edit, build, test, push or write to the forge.\n",
        j.serves(),
        b.host,
        b.runtime,
        b.family,
        b.model,
        j.repo(),
        r.pr,
        j.repo(),
        j.issue(),
        r.head,
        scope.main
    );
    s.push_str("The author's Ready starts with one plain sentence for the owner: what the change lets the user do, or what no longer goes wrong. If you have it and it says what the change does not do, that is a finding.\n");
    review_rounds(&mut s, r, scope);
    let mut receipt = json!({"repo":j.repo(),"pr":r.pr,"head":r.head,"main":scope.main,
        "reviewer":j.seat,"family":b.family,"model":b.model,"verdict":"clean","evidence":"","limitations":""});
    if let Some(base) = &r.stamp.review_base {
        receipt["review_base"] = json!(base);
    }
    let _ = writeln!(
        s,
        "Send one JSON receipt with `hgl-ai note send --kind receipt --body-file -` on stdin. Set verdict to clean or findings, give evidence and state limitations. The bridge publishes it and the forge posts it.\n{receipt}"
    );
    if r.stamp.round > 1 && j.resume().is_some() {
        comments(j, &mut s);
    }
    context(j, &mut s);
    s
}

/// What was said on the task since the note of the reviewer's round before (hgl-ai#3108).
/// Its session has the rest.
fn comments(j: &Job, s: &mut String) {
    // `20261219T113425Z` of a note, and `2026-12-19T11:34:25.123Z` of the forge.
    let seconds = |t: &Value| -> Option<String> {
        let digits = t.as_str()?.chars().filter(|c| !matches!(c, '-' | ':'));
        Some(digits.take("20261219T113425".len()).collect())
    };
    let Some(thread) = &j.thread else {
        s.push_str("The comments on the task since your last round are not at hand.\n");
        return;
    };
    let this = &j.items()[0].note["env"]["id"];
    let before = j
        .history
        .iter()
        .flatten()
        .map(|n| &n["env"])
        .filter(|e| e["kind"] == "note.review" && e["id"] != *this)
        .filter_map(|e| seconds(&e["time"]))
        .max();
    let new = |c: &&Value| {
        let last = seconds(&c["at"]).max(seconds(&c["revision"]["updated_at"]));
        last.is_none() || last >= before
    };
    let all = thread["text"]["comments"].as_array();
    let mut said = all.into_iter().flatten().filter(new).peekable();
    if said.peek().is_none() {
        s.push_str("No comment on the task was made or edited since your last round.\n");
        return;
    }
    s.push_str(if before.is_some() {
        "Comments on the task, made or edited since your last round\n"
    } else {
        "Every comment on the task, since the note of your last round is not at hand\n"
    });
    for comment in said {
        let _ = writeln!(s, "{comment}");
    }
}

/// `relay`: the settings, where the run reaches the hub through its bridge.
pub fn signoff(j: &Job, r: &Review, scope: &Scope, relay: Option<&Limits>) -> String {
    let b = &j.binding;
    let mut s = format!(
        "You are seat `{}` (architect) on host `{}`, running {} with {} model `{}`.\nYour sign-off is asked for {}#{} for task {}#{} at head {} on main {}. The task checkout is read-only. Do not edit, build, test, push or write to the forge.\n",
        j.serves(),
        b.host,
        b.runtime,
        b.family,
        b.model,
        j.repo(),
        r.pr,
        j.repo(),
        j.issue(),
        r.head,
        scope.main
    );
    s.push_str("The architect's bar applies to this change. Read the whole assigned diff and judge it against the agreed design, the contracts and the recorded rulings. A reviewer checks it for defects apart from this. An earlier sign-off covers its own head only.\n");
    let receipt = json!({"kind":"signoff","repo":j.repo(),"pr":r.pr,"head":r.head,"main":scope.main,
        "reviewer":j.reviewer(),"family":b.family,"model":b.model,"verdict":"clean","evidence":"","limitations":""});
    let _ = writeln!(
        s,
        "Send exactly one answer. To sign off, send this JSON with `hgl-ai note send --kind signoff --body-file -` on stdin, with what you checked as evidence and any limitations. To withhold it, send `hgl-ai note send --kind blocked --body-file -` with each objection, its file and line. The bridge publishes the answer.\n{receipt}"
    );
    if let Some(limits) = relay {
        s.push_str(&crate::relay::commands(&j.role, limits));
    }
    context(j, &mut s);
    s
}

fn review_rounds(s: &mut String, review: &Review, scope: &Scope) {
    let stamp = &review.stamp;
    let head = &review.head;
    if let Some(base) = &stamp.review_base {
        let _ = writeln!(
            s,
            "Review the stack delta from `{base}` to `{head}`. Include `review_base` with that predecessor in the receipt."
        );
    }
    let Some(earlier) = &stamp.earlier else {
        s.push_str("This is your first review of this pull request. Read the whole diff and report every finding now, each with its file and line and P1, P2 or P3. A finding you could have made now and make in a later round is a review fault.\n");
        return;
    };
    let prior = stamp.earlier_scope.as_ref().unwrap_or(&Value::Null);
    let _ = writeln!(
        s,
        "This is round {}. You reviewed `{earlier}`. Earlier scope (main, predecessor) {}.",
        stamp.round,
        single_line(&prior.to_string(), 128)
    );
    s.push_str("Text of the author in the note below, such as the Ready, is the author's claim and no proof. A ruling counts only where it is a comment on the issue or a text on main. Where the author disputes a finding, say in the evidence whether it stands and why. If the finding has a rule id, give the receipt `disputes` too: an object from the rule id to `upheld` where the finding stands, else to `false-positive`.\n");
    if review.dispute() {
        s.push_str("The head is the one you reviewed. The author changed nothing and disputes findings. Answer each disputed finding. One that the author does not dispute stands. Report clean only if no finding stands. Do not review the rest again: the diff is repeated for reference.\n");
    } else if let Some(delta) = &scope.delta {
        let diff = match delta {
            Delta::Heads => format!("`git diff {earlier} {head}`"),
            Delta::Merges { .. } => "diff".to_owned(),
        };
        if let Delta::Merges { old, both, .. } = delta {
            let main = &scope.main;
            let _ = if old == main {
                writeln!(s, "The branch took in main at {main} since that round.")
            } else {
                writeln!(s, "Main moved from {old} to {main} since that round.")
            };
            s.push_str("The supplied diff is between two merges with this main: of the head you reviewed, and of the new one. So it has what the author changed, and nothing that only main changed.\n");
            if !both.is_empty() {
                s.push_str("Main changed these files of this change too. Check that the change still fits them, in the checkout:\n");
                for path in both {
                    let _ = writeln!(s, "- {}", single_line(path, 200));
                }
            }
        }
        let _ = writeln!(
            s,
            "Check each finding listed below against the supplied {diff}, and that diff for regressions. Do not review the rest again. Report an outside P1 immediately. Name outside P2 or P3 follow-ups in the receipt."
        );
    } else {
        if !scope.earlier_fetched {
            let _ = writeln!(s, "The commit `{earlier}` is not in this checkout.");
        }
        s.push_str("Review the whole assigned diff and check each finding below. The prior review does not establish the same scope.\n");
    }
    if stamp.round >= 3 && !review.dispute() {
        s.push_str("After round 2 a P2 outside the fix's diff is a follow-up issue, by the owner's rule.\n");
    }
    if !review.dispute() {
        s.push_str("If the fix went beyond the findings, say so in the receipt and review what was added in full (hgl-ai#118).\n");
    }
    for f in &stamp.findings {
        let _ = writeln!(
            s,
            "- Findings receipt {} by {} ({}): {}",
            f.seq,
            single_line(&f.reviewer.to_string(), 256),
            escape(&redact(&f.link)),
            escape(&redact(&f.text))
        );
    }
}

fn context(j: &Job, s: &mut String) {
    if let Some(mode) = &j.mode {
        let _ = writeln!(s, "State mode is {mode}.");
    }
    if let Some(hold) = &j.hold {
        let _ = writeln!(s, "Hold in effect. {hold}");
    }
    if j.resume().is_none() {
        let _ = writeln!(s, "Task thread\n{}", j.thread.as_ref().unwrap()["text"]);
        // A saved session has read both.
        for note in j.history.iter().flatten() {
            let _ = writeln!(s, "Earlier note\n{note}");
        }
    }
    if let Some(h) = &j.handoff {
        let _ = writeln!(s, "Handoff\n{}", h["record"]);
    }
    for (i, item) in j.items().iter().enumerate() {
        let e = &item.note["env"];
        let _ = writeln!(
            s,
            "--- Note {} of {} (seq {}, delivery {}) ---\n{}",
            i + 1,
            j.items().len(),
            item.seq,
            item.delivery,
            e
        );
        let body = &item.note["body"];
        if let Some(text) = body["text"].as_str() {
            let _ = writeln!(
                s,
                "{}",
                truncate(text, hgl_ai_kit::command::MAX_REQUEST_BYTES)
            );
            let mut fields = body.clone();
            fields.as_object_mut().unwrap().remove("text");
            if j.review.is_some() {
                fields.as_object_mut().unwrap().remove("review");
            }
            if fields != serde_json::json!({}) {
                let _ = writeln!(s, "{fields}");
            }
        } else {
            let _ = writeln!(s, "{body}");
        }
    }
}

fn truncate(body: &str, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[... truncated by the bridge: {} of {} bytes shown]",
        &body[..end],
        end,
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::example;
    use serde_json::json;
    #[test]
    fn a_note_at_the_bus_limit_is_whole_and_larger_bodies_are_truncated() {
        let max = hgl_ai_kit::command::MAX_REQUEST_BYTES;
        let text = "é".repeat(max / 2);
        assert_eq!(truncate(&text, max), text);
        assert!(truncate(&text, max - 1).contains("truncated"));
    }
    #[test]
    fn preamble_state_and_notes() {
        let mut v = example("history-new-session");
        v["mode"] = "normal".into();
        let render = |v: &Value| {
            let job = Job::parse(v).unwrap();
            build(Context {
                job: &job,
                file: &json!({"branch":"topic"}),
                held: Some("push refused"),
                merge: None,
                ready: &Ask::Plain,
            })
        };
        let s = render(&v);
        for part in [
            "impl-demo#14",
            "topic",
            "push refused",
            "Drain flag",
            "Add the drain flag.",
            "Flag added.",
            "note-1410-7c1e",
            "normal",
            "delivery 1",
            "without waiting",
            "The commit is refused if a line you add",
            r#"build it when it runs, as in `["/", "home"].concat()`"#,
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        v["binding"]["session"] = "resume".into();
        let s = render(&v);
        assert!(s.contains("Flag added.") && !s.contains("Drain flag"));
        assert!(!s.contains("Earlier note"));
    }
    #[test]
    fn only_a_send_back_with_findings_says_how_to_dispute() {
        let mut v = example("assign");
        let told = |v: &Value| {
            build(Context {
                job: &Job::parse(v).unwrap(),
                file: &json!({}),
                held: None,
                merge: None,
                ready: &Ask::Plain,
            })
            .contains("Dispute a finding\n- If a reviewer's finding")
        };
        assert!(!told(&v));
        v["notes"][0]["note"]["env"]["kind"] = "note.sendback".into();
        v["notes"][0]["note"]["body"] = json!({"text":"Findings."});
        assert!(told(&v));
        for (key, value) in [
            ("sendback_class", json!("precheck")),
            ("conflict", json!({"base":"a".repeat(40)})),
        ] {
            let mut other = v.clone();
            other["notes"][0]["note"]["body"][key] = value;
            assert!(!told(&other), "{key}");
        }
    }
    #[test]
    fn assign_sets_the_class_and_a_sendback_only_moves_it_up() {
        let mut v = example("assign");
        let mut later = v["notes"][0].clone();
        later["seq"] = json!(115924);
        later["note"]["env"]["kind"] = "note.sendback".into();
        later["note"]["body"]["class"] = "standard".into();
        v["notes"].as_array_mut().unwrap().insert(0, later);
        let j = Job::parse(&v).unwrap();
        assert_eq!(task_class(&j, &json!({})), Some("complex"));
        assert_eq!(
            task_class(&j, &json!({"class":"simple","class_seq":115923})),
            Some("standard")
        );
        assert_eq!(
            task_class(&j, &json!({"class":"simple","class_seq":115924})),
            Some("simple")
        );
    }
}
