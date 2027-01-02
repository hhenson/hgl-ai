//! A role returns one turn record for the bridge to publish. Audit data is
//! display text, never the source of a header, handoff or decision.
use crate::{
    job::Job,
    launch::Run,
    redact::{cut, escape, redact, single_line},
    utc_now_stamp,
};
use serde_json::{Value, json};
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
        let mut record = json!({"id":j.turn_id,"started_at":utc_now_stamp(),"notes":notes,
            "host":b.host,"seat":j.seat,"role":j.role,
            "target":j.target,"can_write":false,"family":null});
        bound(j, &mut record);
        Self {
            started: Instant::now(),
            record,
        }
    }
    pub fn round_end(&mut self, end: &Value, committed: bool) {
        let r = &mut self.record;
        r["forge_has"] = end["pushed"].clone();
        if committed {
            r["end_head"] = end["head"].clone();
        }
        if end["pushed"] == false {
            r["owed_host"] = r["host"].clone();
        }
    }
    /// Identify a wrong-branch Ready mend turn (`evt.bridge.turn.v3` `mend`).
    pub fn mend(&mut self, refusal_id: &str) {
        self.record["mend"] = json!(refusal_id);
    }
    /// Round end of a mend: always states `end_head`, states `forge_has: true` only when
    /// pushed, and never states `forge_has: false` or `owed_host` (`evt.bridge.turn.v3`).
    pub fn mend_end(&mut self, end: &Value) {
        let r = &mut self.record;
        r["end_head"] = end["head"].clone();
        if end["pushed"] == true {
            r["forge_has"] = json!(true);
        }
    }
    /// The turn wrote the branch from `start` on, with no model (hgl-ai#3100).
    pub fn wrote(&mut self, start: &str) {
        self.record["start_head"] = json!(start);
        self.record["can_write"] = json!(true);
    }
    pub fn finish(
        mut self,
        j: &Job,
        result: &mut Value,
        start: &str,
        dir: &Path,
        run: Option<&Run>,
    ) {
        let r = &mut self.record;
        let b = &j.binding;
        r["ended_at"] = json!(utc_now_stamp());
        r["duration_ms"] = json!(self.started.elapsed().as_millis() as u64);
        r["phase"] = json!("ended");
        r["outcome"] = result["outcome"].clone();
        if let Some(run) = run {
            if !j.apart() {
                r["start_head"] = json!(start);
            }
            // A probe branch is not the task's.
            r["can_write"] = json!(j.writes() && !j.test_writer());
            r["family"] = json!(b.family);
            r["account"] = json!(b.account);
            r["runtime"] = json!(b.runtime);
            r["model"] = json!(b.model);
            let mut audit = if j.writes() { read_audit(dir) } else { vec![] };
            if let Some(capture) = &run.capture {
                r["files_changed"] = json!(capture.files_changed);
                if let Some(summary) = &capture.summary {
                    closing_message(result, r, summary, j.seat["kind"] == "worker");
                }
                let mut actions = capture
                    .actions
                    .iter()
                    .filter(|a| a["kind"] == "command")
                    .filter(|a| a["argv"].as_str().is_some_and(|s| !audited(s, &audit)))
                    .filter_map(|a| audit_action(a.clone()))
                    .take(ACTION_MAX.saturating_sub(audit.len()))
                    .collect::<Vec<_>>();
                actions.append(&mut audit);
                audit = actions;
            }
            r["actions"] = json!(audit);
        }
        if let Some(turn) = result["owed_end"].get("turn") {
            r["from_turn"] = turn.clone();
        }
        if result["outcome"] == "quota" {
            r["phase"] = json!("failed");
            r["ending"] = json!({"kind":"allowance-spent"});
            r["error"] = result["why"].clone();
        } else if let Some(f) = result.get("failure") {
            r["phase"] = json!("failed");
            r["ending"] = f["ending"].clone();
            r["error"] = f["why"].clone();
        } else if let Some(why) = result.get("why") {
            r["error"] = why.clone();
        }
        result["record"] = self.record;
    }
}

fn closing_message(result: &mut Value, record: &mut Value, text: &str, worker: bool) {
    const SUMMARY_MAX: usize = 8192;
    let text = redact(text);
    let preview = escape(&text);
    if worker {
        record["summary_truncated"] = json!(preview.len() > SUMMARY_MAX);
        if !text.is_empty() {
            result["last_message"] = json!(text);
        }
    }
    record["summary"] = json!(cut(preview, SUMMARY_MAX));
}

/// The optional capture of seat-claude (#2501). Keep the closing text
/// separate from audit commands. Ignore the rest of the vendor file.
#[derive(serde::Deserialize)]
pub struct Capture {
    pub summary: Option<String>,
    #[serde(default)]
    actions: Vec<Value>,
    #[serde(default)]
    files_changed: u64,
}

impl Capture {
    pub fn model(&self, turn: &str) -> Option<Value> {
        model(turn, &json!({"summary":self.summary.as_ref()?}))
    }
}

pub fn capture(session: &Path, result: &Value) -> Option<Capture> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(result.get("capture")?.as_str()?);
    if path.parent()? != session.join("captures") || path.extension()? != "json" {
        return None;
    }
    // The run can write the binding directory. Resolve each component
    // relative to an open directory and never follow a replacement link.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let dir = open(session, flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let captures = openat(dir, "captures", flags | OFlags::DIRECTORY, Mode::empty()).ok()?;
    let file = std::fs::File::from(openat(captures, path.file_name()?, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    const MAX: u64 = 1 << 20;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX as usize {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// The task and the binding's number. A turn without a topic states neither, though that of
/// [`Job::take_seat`] has a number for the seat adaptor.
fn bound(j: &Job, record: &mut Value) {
    if !j.taskless() {
        record["task"] = j.task();
        record["binding"] = json!(j.binding.number);
    }
}

/// The run's `evt.roles.run`, without its `account`: the bridge writes the fingerprint of the
/// vendor account, which roles does not know (hgl-ai#2566).
pub fn usage(j: &Job, run: &Run) -> Value {
    let b = &j.binding;
    let provider = match b.runtime.as_str() {
        "codex" => "gpt",
        "agy" => "gemini",
        other => other,
    };
    let mut body = json!({
        "kind":"provider_turn","runtime":b.runtime,"host":b.host,
        "seat":j.seat,"provider":provider,"family":b.family,
        "model":b.model,"at":utc_now_stamp(),"input_tokens":run.usage["input_tokens"],"output_tokens":run.usage["output_tokens"]});
    bound(j, &mut body);
    j.told(json!({"kind":"evt.roles.run","body":body}))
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
            let text = crate::redact::redact(v.as_str()?);
            if text.chars().count() > 4000 {
                return None;
            }
            part[key] = json!(text);
        }
    }
    if let Some(lines) = fields.get("layer") {
        let mut layer = vec![];
        for l in lines.as_array()? {
            let line = crate::redact::redact(l["line"].as_str()?);
            let rests = l["rests_on"].as_str()?;
            if !matches!(l["layer"].as_str()?, "core" | "project" | "role")
                || !(1..=400).contains(&line.chars().count())
                || rests.trim().is_empty()
            {
                return None;
            }
            layer.push(
                json!({"layer":l["layer"],"line":line,"rests_on":crate::redact::redact(rests)}),
            );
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

/// Whether a streamed command is one the CLI audit already reported: the `hgl-ai` binary
/// followed by the audited subcommand, whatever path and quoting the shell gave it.
fn audited(argv: &str, audit: &[Value]) -> bool {
    let words: Vec<&str> = argv
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
        .collect();
    let is_cli = |i: usize| {
        words
            .get(i)
            .is_some_and(|w| w.rsplit('/').next() == Some("hgl-ai"))
    };
    let cli = |sub: &str, verb: &str| {
        (0..words.len())
            .any(|i| is_cli(i) && words.get(i + 1) == Some(&sub) && words.get(i + 2) == Some(&verb))
    };
    let gh = (0..words.len()).any(|i| is_cli(i) && words.get(i + 1) == Some(&"gh"));
    audit.iter().any(|a| match a["kind"].as_str() {
        Some("note") => cli("note", "send"),
        Some("github") => gh,
        Some("decision") => cli("decision", "add"),
        Some("status") => cli("status", "post"),
        _ => false,
    })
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
    if kind == "command" && v["exit"].is_i64() {
        action["exit"] = v["exit"].clone();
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
    fn worker_closing_message_keeps_paragraphs_and_the_tail_after_redaction() {
        let tail = "é".repeat(4096);
        let text = format!("First paragraph.\n\n{tail}\ntoken=x\nFinal line.\n");
        let mut result = json!({});
        let mut record = json!({});
        closing_message(&mut result, &mut record, &text, true);

        assert_eq!(
            result["last_message"],
            format!("First paragraph.\n\n{tail}\n[redacted]\nFinal line.\n")
        );
        let preview = record["summary"].as_str().unwrap();
        assert_eq!(preview, single_line(&text, 8192));
        assert!(preview.len() <= 8192);
        assert!(!preview.contains('\n'));
        assert_eq!(record["summary_truncated"], true);
        assert!(record.get("last_message_parts").is_none());
    }

    #[test]
    fn closing_message_distinguishes_formatting_from_truncation() {
        let mut result = json!({});
        let mut record = json!({});
        closing_message(&mut result, &mut record, "First.\n\nSecond.", true);
        assert_eq!(result["last_message"], "First.\n\nSecond.");
        assert_eq!(record["summary"], r"First.\n\nSecond.");
        assert_eq!(record["summary_truncated"], false);
    }

    #[test]
    fn empty_worker_capture_has_a_known_untruncated_preview() {
        let mut result = json!({});
        let mut record = json!({});
        closing_message(&mut result, &mut record, "", true);
        assert_eq!(record["summary"], "");
        assert_eq!(record["summary_truncated"], false);
        assert!(result.get("last_message").is_none());
    }

    #[test]
    fn control_capture_has_only_the_legacy_preview() {
        let mut result = json!({});
        let mut record = json!({});
        closing_message(&mut result, &mut record, "Control seat.", false);
        assert_eq!(record["summary"], "Control seat.");
        assert!(record.get("summary_truncated").is_none());
        assert!(result.get("last_message").is_none());
    }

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
    fn usage_leaves_the_vendor_account_to_the_bridge() {
        let j = Job::parse(&crate::job::example("assign")).unwrap();
        let usage = usage(&j, &Run::default());
        assert_eq!(usage["kind"], "evt.roles.run");
        assert!(usage["body"].get("account").is_none(), "{usage}");
        assert!(!usage.to_string().contains(&j.binding.account), "{usage}");
    }
    #[test]
    fn redaction_must_still_fit_the_handoff() {
        let expanded = |n: usize| format!("{} token=x", "a".repeat(n - 8));
        assert!(model("a", &json!({"summary":expanded(4000)})).is_none());
        let layer = json!({"layer":"core","rests_on":"demo#1","line":expanded(400)});
        assert!(model("a", &json!({"handoff":{"layer":[layer]}})).is_none());
        assert!(model("a", &json!({"summary":expanded(3997)})).is_some());
    }

    #[test]
    fn capture_stays_in_the_binding_and_ignores_links() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let foreign = dir.join("elsewhere.json");
        std::fs::write(&foreign, r#"{"summary":"wrong binding"}"#).unwrap();
        let result = |path: &Path| json!({"capture":path});
        assert!(capture(dir, &result(&foreign)).is_none());
        let captures = dir.join("captures");
        std::fs::create_dir(&captures).unwrap();
        let path = captures.join("turn.json");
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        assert!(capture(dir, &result(&path)).is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&foreign, &path).unwrap();
        assert!(capture(dir, &result(&path)).is_none());
        std::fs::remove_dir_all(&captures).unwrap();
        std::os::unix::fs::symlink(dir, &captures).unwrap();
        assert!(capture(dir, &result(&captures.join("elsewhere.json"))).is_none());
    }
    #[test]
    fn audited_commands_are_dropped_and_audit_actions_kept() {
        let audit = vec![json!({"kind":"note","note_kind":"receipt"})];
        assert!(audited(
            "hgl-ai note send --to architect --kind receipt",
            &audit
        ));
        assert!(!audited("cargo test -p hgl-ai-bridge", &audit));
        assert!(!audited("git commit -m 'note send'", &audit));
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
