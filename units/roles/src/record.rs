//! A role returns one turn record for the bridge to publish. Audit data is
//! bounded display text, never the source of a header, handoff or decision.
use crate::{job::Job, launch::Run, redact::single_line, utc_now_stamp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io::Read as _, os::unix::fs::OpenOptionsExt, path::Path};
use tokio::time::Instant;

pub struct Draft {
    started: Instant,
    record: Value,
}

impl Draft {
    pub fn new(j: &Job) -> Self {
        let b = &j.binding;
        let notes = j
            .items()
            .iter()
            .map(|n| json!({"id":n.note["env"]["id"],"kind":n.note["env"]["kind"]}))
            .collect::<Vec<_>>();
        Self {
            started: Instant::now(),
            record: json!({"id":j.turn_id,"started_at":utc_now_stamp(),"notes":notes,
            "host":b.host,"seat":j.seat,"role":"implementor","binding":b.number,
            "task":j.task(),"target":j.target,"can_write":false,"family":null}),
        }
    }
    pub fn finish(mut self, j: &Job, result: &Value, start: &str, dir: &Path, ran: bool) -> Value {
        let r = &mut self.record;
        let b = &j.binding;
        r["ended_at"] = json!(utc_now_stamp());
        r["duration_ms"] = json!(self.started.elapsed().as_millis() as u64);
        r["phase"] = json!("ended");
        r["outcome"] = result["outcome"].clone();
        if ran {
            r["start_head"] = json!(start);
            r["can_write"] = json!(true);
            r["family"] = json!(b.family);
            r["account"] = json!(b.account);
            r["runtime"] = json!(b.runtime);
            r["model"] = json!(b.model);
            r["actions"] = json!(read_audit(dir));
            if let Some(turn) = result["owed_end"].get("turn") {
                r["from_turn"] = turn.clone();
            }
        }
        if let Some(end) = result.get("round_end") {
            r["forge_has"] = end["pushed"].clone();
            r["end_head"] = end["head"].clone();
            if end["pushed"] == false {
                r["owed_host"] = json!(b.host);
            }
        }
        if let Some(f) = result.get("failure") {
            r["phase"] = json!("failed");
            r["ending"] = f["ending"].clone();
            r["error"] = f["why"].clone();
        }
        self.record
    }
}

pub fn usage(j: &Job, run: &Run) -> Value {
    let b = &j.binding;
    let fingerprint = format!("{:x}", Sha256::digest(b.account.as_bytes()));
    let provider = match b.runtime.as_str() {
        "codex" => "gpt",
        "agy" => "gemini",
        other => other,
    };
    json!({"kind":"evt.roles.run","about":j.task(),"body":{
        "kind":"provider_turn","runtime":b.runtime,"account":&fingerprint[..12],"host":b.host,
        "seat":j.seat,"task":j.task(),"binding":b.number,"provider":provider,"family":b.family,
        "model":b.model,"at":utc_now_stamp(),"input_tokens":run.usage["input_tokens"],"output_tokens":run.usage["output_tokens"]}})
}

// The bridge merges the returned parts. Omitting model preserves the previous
// text, including its author and lines for distillation.
pub fn model(turn: &str, result: &Value) -> Option<Value> {
    let captured = result.get("handoff").or_else(|| result.get("summary"))?;
    let parsed;
    let fields = if let Some(text) = captured.as_str() {
        parsed = serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({"done":text}));
        &parsed
    } else {
        captured
    };
    let mut part = json!({});
    for key in ["done", "next", "open", "found"] {
        if let Some(v) = fields.get(key) {
            let text = v.as_str()?;
            if text.chars().count() > 4000 {
                return None;
            }
            part[key] = json!(crate::redact::redact(text));
        }
    }
    if let Some(lines) = fields.get("layer") {
        let mut layer = vec![];
        for l in lines.as_array()? {
            let line = l["line"].as_str()?;
            let rests = l["rests_on"].as_str()?;
            if !matches!(l["layer"].as_str()?, "core" | "project" | "role")
                || !(1..=400).contains(&line.chars().count())
                || rests.trim().is_empty()
            {
                return None;
            }
            layer.push(json!({"layer":l["layer"],"line":crate::redact::redact(line),"rests_on":crate::redact::redact(rests)}));
        }
        part["layer"] = json!(layer);
    }
    let has_text = ["done", "next", "open", "found"]
        .iter()
        .any(|k| part[*k].as_str().is_some_and(|s| !s.trim().is_empty()))
        || part["layer"].as_array().is_some_and(|a| !a.is_empty());
    if !has_text {
        return None;
    }
    part["turn"] = json!(turn);
    Some(part)
}

const ACTION_MAX: usize = 128;
/// The CLI audit file in the turn's directory, at most this many bytes read.
const AUDIT_MAX_BYTES: u64 = 256 << 10;
/// One audit line longer than this is ignored.
const AUDIT_LINE_MAX: usize = 4096;

pub fn reset_audit(dir: &Path) {
    let _ = std::fs::remove_file(dir.join("turn-audit.jsonl"));
}

fn audit_action(v: Value) -> Option<Value> {
    let at = v["at"].as_str()?;
    hgl_ai_kit::clock::parse_stamp(at)?;
    let kind = v["kind"].as_str()?;
    let key = match kind {
        "command" => "argv",
        "note" => "note_kind",
        "github" => "op",
        "decision" | "status" => "text",
        _ => return None,
    };
    let mut action = json!({"kind":kind,"at":at});
    if let Some(text) = v[key].as_str() {
        action[key] = json!(single_line(text, if key == "op" { 64 } else { 512 }));
    }
    Some(action)
}
/// Read the CLI actions this turn appended, bounded in bytes, line length and count.
pub fn read_audit(dir: &Path) -> Vec<Value> {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(dir.join("turn-audit.jsonl"))
    else {
        return Vec::new();
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(AUDIT_MAX_BYTES).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut actions = Vec::new();
    for line in text.lines() {
        if line.len() > AUDIT_LINE_MAX {
            continue;
        }
        if let Some(action) = serde_json::from_str(line.trim())
            .ok()
            .and_then(audit_action)
        {
            actions.push(action);
        }
        if actions.len() == ACTION_MAX {
            break;
        }
    }

    actions
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_model_text_can_replace_its_part() {
        assert!(model("a", &json!({})).is_none());
        assert!(model("a", &json!({"handoff":{"turn":"b","done":"","layer":[]}})).is_none());
        assert_eq!(
            model("a", &json!({"handoff":{"turn":"b","done":"work"}})).unwrap(),
            json!({"turn":"a","done":"work"})
        );
    }
    #[test]
    fn the_audit_file_is_bounded_and_parsed() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("turn-audit.jsonl");
        let long = format!(
            "{{\"kind\":\"decision\",\"at\":\"20261202T143205Z\",\"text\":\"{}\"}}",
            "x".repeat(AUDIT_LINE_MAX)
        );
        std::fs::write(
            &path,
            format!(
                "{{\"kind\":\"status\",\"at\":\"20261202T143205Z\"}}\nnot json\n{}\n",
                long
            ),
        )
        .unwrap();
        let actions = read_audit(d.path());
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "status");
        assert!(single_line("x", 8).len() <= 8);
        reset_audit(d.path());
        assert!(!path.exists());
    }
}
