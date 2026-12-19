//! The implementor portion of v2 prompt::build.
use crate::job::Job;
use serde_json::Value;
use std::fmt::Write as _;

pub struct Context<'a> {
    pub job: &'a Job,
    pub file: &'a Value,
    pub held: Option<&'a str>,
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
    s.push_str(". The checkout is the current directory.\nThe role commits what you leave as work in progress and pushes it at turn end. Send `hgl-ai note send --kind ready --body-file FILE` to request a Ready build when done. End the turn without waiting for builds or tests. Return a JSON handoff with done, next, open, found and a layer array of {layer, line, rests_on}.\n");
    if let Some(reason) = c.held {
        let _ = writeln!(s, "The previous round end was held. {reason}");
    }
    if let Some(mode) = &j.mode {
        let _ = writeln!(s, "State mode is {mode}.");
    }
    if let Some(hold) = &j.hold {
        let _ = writeln!(s, "Hold in effect. {hold}");
    }
    if j.new_session() {
        let _ = writeln!(s, "Task thread\n{}", j.thread.as_ref().unwrap()["text"]);
    }
    if let Some(history) = &j.history {
        for note in history {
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
            if fields != serde_json::json!({}) {
                let _ = writeln!(s, "{fields}");
            }
        } else {
            let _ = writeln!(s, "{body}");
        }
    }
    s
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
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        v["binding"]["session"] = "resume".into();
        v.as_object_mut().unwrap().remove("history");
        let s = render(&v);
        assert!(s.contains("Flag added.") && !s.contains("Drain flag"));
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
