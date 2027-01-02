//! Fit a rendered prompt within the selected runtime's limit (hgl-ai#8674).
//!
//! When a prompt fits under the runtime's limit, it is returned unchanged.
//! Otherwise the starting note(s), the last sendback and open review findings stay in whole,
//! older history notes are spilled first into a readable file in the worker's place, and if
//! still over the limit older comments, reviews and resolved findings are omitted.
//! A prompt that cannot fit even then fails before the turn starts.

use super::{OTHERS, mark};
use crate::{
    job::Job,
    launch::author::{private_child, verified_dir},
    review::{PromptLimit, PromptSize},
    texts::{Kind, partial as is_partial, told as told_text},
    work::{Given, MAX_NAMED},
};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    io::Write as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

const HISTORY_DIR: &str = "prompt-history";
const HISTORY_LABEL: &str = "prompt history";
const HISTORY_PREFIX: &str = "Earlier note\n";

/// A prompt fitted to the selected runtime's limit.
pub struct Fitted {
    pub prompt: String,
    /// The forge texts (comments, reviews, findings) actually shown in this prompt.
    pub given: Given,
}

pub(crate) struct HistoryNote {
    pub(crate) raw: String,
    pub(crate) is_sendback: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OmissionNotice {
    Full,
    Compact,
    None,
}

#[derive(Clone)]
pub(crate) struct TextSection {
    pub(crate) kind: Kind,
    pub(crate) which: String,
    pub(crate) all: usize,
    /// Newest first, matching [`super::fit_kind`].
    pub(crate) shown: Vec<Value>,
    /// Newest first, matching [`super::fit_kind`].
    pub(crate) left_out: Vec<(Value, usize)>,
    pub(crate) comment_limit: String,
    pub(crate) prompt_limit: Option<PromptLimit>,
    pub(crate) notice: OmissionNotice,
}

impl TextSection {
    pub(crate) fn render(&self) -> String {
        if !self.left_out.is_empty() && self.shown.is_empty() {
            match self.notice {
                OmissionNotice::None => return String::new(),
                OmissionNotice::Compact => {
                    let word = if self.left_out.len() == 1 {
                        self.kind.word().to_owned()
                    } else {
                        format!("{}s", self.kind.word())
                    };
                    return format!(
                        "{} {word} omitted (prompt limit); see `hgl-ai roles text`.\n",
                        self.left_out.len()
                    );
                }
                OmissionNotice::Full => {}
            }
        }
        let mut s = String::new();
        let _ = writeln!(s, "{}. {OTHERS}", self.which);
        if self.kind == Kind::Comment {
            s.push_str("Those on its pull request are among them and are not marked.\n");
        }
        for line in self.shown.iter().rev() {
            let _ = writeln!(s, "{line}");
        }
        if self.left_out.is_empty() || self.notice == OmissionNotice::None {
            return s;
        }
        if self.notice == OmissionNotice::Compact {
            let _ = writeln!(
                s,
                "{} of {} {}s omitted (prompt limit); see `hgl-ai roles text`.",
                self.left_out.len(),
                self.all,
                self.kind.word()
            );
            return s;
        }
        let named = self.left_out.iter().take(MAX_NAMED);
        let named = named.map(|(text, bytes)| told_text(self.kind, text, *bytes));
        let mut named = named.collect::<Vec<_>>().join(", ");
        if self.left_out.len() > MAX_NAMED {
            let _ = write!(named, ", and {} older", self.left_out.len() - MAX_NAMED);
        }
        let reason = match self.prompt_limit {
            Some(limit) => format!("prompt limit {limit}"),
            None => self.comment_limit.clone(),
        };
        let _ = writeln!(
            s,
            "{} of {} {}s are left out, as they do not fit ({reason}): {named}. `hgl-ai roles text NAME` prints one by its name, such as `{}-12`, and without NAME it lists all of them. It has what this turn knows: a text with `cut` or `wire_cut` is not whole there either, and its original is on the forge alone.",
            self.left_out.len(),
            self.all,
            self.kind.word(),
            self.kind.word()
        );
        s
    }

    /// Drop the oldest droppable text in this section. Open review findings
    /// (`resolved != true`) are never dropped.
    fn drop_oldest(&mut self, limit: PromptLimit) -> bool {
        let idx = match self.kind {
            Kind::Comment | Kind::Review => self.shown.len().checked_sub(1),
            Kind::Finding => self
                .shown
                .iter()
                .rposition(|text| text["resolved"].as_bool() == Some(true)),
        };
        let Some(idx) = idx else {
            return false;
        };
        let removed = self.shown.remove(idx);
        let bytes = removed.to_string().len();
        self.left_out.push((removed, bytes));
        // Keep newest first to match the order expected by the omission notice.
        self.left_out
            .sort_by(|a, b| b.0["id"].as_u64().cmp(&a.0["id"].as_u64()));
        self.prompt_limit = Some(limit);
        true
    }
}

pub(crate) struct Draft {
    pub(crate) before_texts: String,
    pub(crate) texts: Vec<TextSection>,
    pub(crate) between: String,
    pub(crate) history: Vec<HistoryNote>,
    pub(crate) tail: String,
    pub(crate) has_current_sendback: bool,
    pub(crate) review: bool,
}

impl Draft {
    pub(crate) fn with_base(mut self, base: &str) -> Self {
        if !base.is_empty() {
            let mut combined = String::with_capacity(base.len() + self.before_texts.len());
            combined.push_str(base);
            combined.push_str(&self.before_texts);
            self.before_texts = combined;
        }
        self
    }

    pub(crate) fn with_tail(mut self, extra: &str) -> Self {
        self.tail.push_str(extra);
        self
    }

    pub(crate) fn render_unbounded(&self) -> String {
        self.render(None, &BTreeSet::new())
    }

    fn render(&self, notice: Option<&str>, spilled: &BTreeSet<usize>) -> String {
        let mut s = String::new();
        s.push_str(&self.before_texts);
        for section in &self.texts {
            s.push_str(&section.render());
        }
        s.push_str(&self.between);
        if let Some(notice) = notice {
            s.push_str(notice);
        }
        for (i, note) in self.history.iter().enumerate() {
            if spilled.contains(&i) {
                continue;
            }
            s.push_str(HISTORY_PREFIX);
            s.push_str(&note.raw);
            s.push('\n');
        }
        s.push_str(&self.tail);
        s
    }

    fn collect_given(&self, before: Option<&Given>) -> Given {
        let mut given = before.cloned().unwrap_or_default();
        for section in &self.texts {
            given.extend(
                section
                    .shown
                    .iter()
                    .filter_map(|text| mark(section.kind, text)),
            );
        }
        given
    }

    fn cut_open_finding(&self) -> Option<String> {
        for section in &self.texts {
            if section.kind != Kind::Finding {
                continue;
            }
            for text in section
                .shown
                .iter()
                .chain(section.left_out.iter().map(|(text, _)| text))
            {
                if text["resolved"].as_bool() != Some(true) && is_partial(text) {
                    return Some(
                        Kind::Finding
                            .name(text)
                            .unwrap_or_else(|| "finding".to_owned()),
                    );
                }
            }
        }
        None
    }

    pub(crate) fn fit(
        mut self,
        dir: &Path,
        j: &Job,
        before_given: Option<&Given>,
        limit: PromptLimit,
    ) -> Result<Fitted> {
        if let Some(name) = self.cut_open_finding() {
            bail!(
                "Cannot include open review finding {name} in whole: state only holds a cut or wire_cut copy, not the complete text."
            );
        }
        let unbounded = self.render_unbounded();
        let full_size = PromptSize::of(&unbounded);
        if limit.accepts(full_size) {
            let given = self.collect_given(before_given);
            return Ok(Fitted {
                prompt: unbounded,
                given,
            });
        }

        // Keep the last sendback in whole: if the starting note(s) have none, pin the
        // newest sendback in history.
        let pinned_idx = (!self.has_current_sendback)
            .then(|| self.history.iter().rposition(|note| note.is_sendback))
            .flatten();
        let spillable: Vec<usize> = (0..self.history.len())
            .filter(|&i| Some(i) != pinned_idx)
            .collect();
        let file_path = history_file_path(dir, &j.seat, &j.turn_id);

        // Step 1: spill oldest non-pinned history notes first.
        let mut running = full_size;
        let mut spilled_sum = PromptSize::default();
        for (count, &idx) in spillable.iter().enumerate() {
            let k = count + 1;
            let entry = history_entry_size(&self.history[idx].raw);
            running = running.sub(entry);
            spilled_sum = spilled_sum.add(entry);
            let notice = spill_notice(k, &file_path, limit);
            if limit.accepts(running.add(PromptSize::of(&notice))) {
                let spilled_indices = &spillable[..k];
                let written =
                    write_spilled_notes(dir, &j.seat, &j.turn_id, spilled_indices, &self.history)?;
                let notice = spill_notice(k, &written, limit);
                let spilled_set: BTreeSet<usize> = spilled_indices.iter().copied().collect();
                let prompt = self.render(Some(&notice), &spilled_set);
                let size = PromptSize::of(&prompt);
                ensure!(
                    limit.accepts(size),
                    "{}",
                    too_large(self.review, &j.binding.runtime, size, limit, true)
                );
                let given = self.collect_given(before_given);
                return Ok(Fitted { prompt, given });
            }
        }

        // Step 2: still over limit; first keep all spillable notes spilled if doing so saves
        // space in a dimension the runtime bounds, and drop oldest comments, reviews, and
        // resolved findings (never open findings). If that still fails and spilling worsened
        // a bounded dimension, retry from the untrimmed texts with the notes inline.
        let all_notice =
            (!spillable.is_empty()).then(|| spill_notice(spillable.len(), &file_path, limit));
        let (spill_first, retry_inline) = all_notice.as_ref().map_or((false, true), |notice| {
            let size = PromptSize::of(notice);
            let saves = spilled_sum.bytes > size.bytes
                || limit.chars.is_some_and(|_| spilled_sum.chars > size.chars);
            let worsens = spilled_sum.bytes < size.bytes
                || limit.chars.is_some_and(|_| spilled_sum.chars < size.chars);
            (saves, worsens)
        });
        let mut attempts = Vec::new();
        if spill_first {
            attempts.push((spillable.clone(), all_notice));
        }
        if !spill_first || retry_inline {
            attempts.push((Vec::new(), None));
        }
        let original_texts = self.texts.clone();
        let mut current = full_size;
        let mut trimmed_any = false;

        for (spilled, notice) in attempts {
            self.texts = original_texts.clone();
            let spilled_set: BTreeSet<usize> = spilled.iter().copied().collect();
            let mut section_sizes: Vec<PromptSize> = self
                .texts
                .iter()
                .map(|section| PromptSize::of(&section.render()))
                .collect();
            current = PromptSize::of(&self.render(notice.as_deref(), &spilled_set));

            for kind in [Kind::Comment, Kind::Review, Kind::Finding] {
                for (idx, section) in self.texts.iter_mut().enumerate() {
                    if section.kind != kind {
                        continue;
                    }
                    while !limit.accepts(current) && section.drop_oldest(limit) {
                        trimmed_any = true;
                        let mut next = PromptSize::of(&section.render());
                        if section.notice == OmissionNotice::Full
                            && next.bytes >= section_sizes[idx].bytes
                            && next.chars >= section_sizes[idx].chars
                        {
                            section.notice = OmissionNotice::Compact;
                            next = PromptSize::of(&section.render());
                        }
                        current = current.sub(section_sizes[idx]).add(next);
                        section_sizes[idx] = next;
                    }
                }
            }

            // Shrink inline notices for omitted optional texts when space is tight:
            // first to a compact notice, then yielding them altogether so mandatory content
            // and any required spill notice still fit.
            for mode in [OmissionNotice::Compact, OmissionNotice::None] {
                if limit.accepts(current) {
                    break;
                }
                for (idx, section) in self.texts.iter_mut().enumerate() {
                    if section.notice == mode || section.left_out.is_empty() {
                        continue;
                    }
                    section.notice = mode;
                    let next = PromptSize::of(&section.render());
                    current = current.sub(section_sizes[idx]).add(next);
                    section_sizes[idx] = next;
                    if limit.accepts(current) {
                        break;
                    }
                }
            }

            if limit.accepts(current) {
                let final_notice = if !spilled.is_empty() {
                    let written =
                        write_spilled_notes(dir, &j.seat, &j.turn_id, &spilled, &self.history)?;
                    Some(spill_notice(spilled.len(), &written, limit))
                } else {
                    None
                };
                let prompt = self.render(final_notice.as_deref(), &spilled_set);
                let size = PromptSize::of(&prompt);
                ensure!(
                    limit.accepts(size),
                    "{}",
                    too_large(self.review, &j.binding.runtime, size, limit, true)
                );
                let given = self.collect_given(before_given);
                return Ok(Fitted { prompt, given });
            }
        }

        // Step 3: neither form fits even after shedding all optional history and texts.
        // Do not write any spilled-notes file.
        bail!(
            "{}",
            too_large(
                self.review,
                &j.binding.runtime,
                current,
                limit,
                !spillable.is_empty() || trimmed_any,
            )
        )
    }
}

fn too_large(
    review: bool,
    runtime: &str,
    size: PromptSize,
    limit: PromptLimit,
    shed: bool,
) -> String {
    if review {
        format!(
            "The review prompt with diff is too large at {size}. The reviewing seat accepts up to {limit}. Split the change."
        )
    } else if shed {
        format!(
            "The prompt is too large for {runtime} at {size}, over the limit of {limit} even after leaving out older notes."
        )
    } else {
        format!("The prompt is too large for {runtime} at {size}, over the limit of {limit}.")
    }
}

fn history_entry_size(raw: &str) -> PromptSize {
    let prefix = PromptSize::of(HISTORY_PREFIX);
    let body = PromptSize::of(raw);
    PromptSize {
        bytes: prefix.bytes + body.bytes + 1,
        chars: prefix.chars + body.chars + 1,
    }
}

fn spill_notice(count: usize, file: &Path, limit: PromptLimit) -> String {
    let (word, verb, pronoun, all) = if count == 1 {
        ("note", "is", "Its", "it")
    } else {
        ("notes", "are", "Their", "them all")
    };
    format!(
        "{count} older {word} of this task {verb} left out, as the prompt limit ({limit}) does not fit {all}. {pronoun} full text is in `{}` (one JSON note per line, oldest first).\n",
        file.display()
    )
}

fn seat_slug(seat: &Value) -> String {
    let kind = seat["kind"].as_str().unwrap_or("seat");
    let label = seat["role"]
        .as_str()
        .or_else(|| seat["name"].as_str())
        .unwrap_or("unknown");
    let safe = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("{}-{}", safe(kind), safe(label))
}

fn history_seat_dir(dir: &Path, seat: &Value) -> PathBuf {
    dir.join("tmp").join(HISTORY_DIR).join(seat_slug(seat))
}

fn history_file_path(dir: &Path, seat: &Value, turn_id: &str) -> PathBuf {
    history_seat_dir(dir, seat).join(format!("earlier-notes-{turn_id}.jsonl"))
}

fn write_spilled_notes(
    dir: &Path,
    seat: &Value,
    turn_id: &str,
    indices: &[usize],
    history: &[HistoryNote],
) -> Result<PathBuf> {
    let place = dir
        .symlink_metadata()
        .context("cannot inspect task directory for prompt history")?;
    ensure!(
        place.is_dir(),
        "prompt history requires a real task directory"
    );
    let device = place.dev();
    let tmp = private_child(dir, "tmp", device, HISTORY_LABEL)?;
    let root = private_child(&tmp, HISTORY_DIR, device, HISTORY_LABEL)?;
    let seat_dir = private_child(&root, &seat_slug(seat), device, HISTORY_LABEL)?;
    let dest = seat_dir.join(format!("earlier-notes-{turn_id}.jsonl"));
    let mut file = tempfile::Builder::new()
        .prefix(".earlier-notes-")
        .tempfile_in(&seat_dir)
        .context("creating prompt history file")?;
    for &idx in indices {
        file.write_all(history[idx].raw.as_bytes())
            .context("writing prompt history file")?;
        file.write_all(b"\n")
            .context("writing prompt history file")?;
    }
    file.flush().context("flushing prompt history file")?;
    file.persist(&dest)
        .map_err(|e| anyhow::anyhow!("saving prompt history file: {}", e.error))?;
    Ok(dest)
}

/// The existing, verified prompt-history directory for `seat` under `dir`, if any turn of
/// this seat has spilled older notes there. Passed as `--readable` to `cap`.
pub(crate) fn existing_history_dir(dir: &Path, seat: &Value) -> Option<PathBuf> {
    let place = dir.symlink_metadata().ok().filter(|m| m.is_dir())?;
    let device = place.dev();
    let tmp = dir.join("tmp");
    verified_dir(&tmp, device, HISTORY_LABEL).ok()?;
    let root = tmp.join(HISTORY_DIR);
    verified_dir(&root, device, HISTORY_LABEL).ok()?;
    let seat_dir = root.join(seat_slug(seat));
    verified_dir(&seat_dir, device, HISTORY_LABEL).ok()?;
    Some(seat_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::example,
        limits::Limits,
        prompt::{Context, build, build_fitted},
        target::Ask,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    fn with_author_context<R>(
        job: &Job,
        limits: &Limits,
        given: Option<&Given>,
        f: impl FnOnce(Context<'_>) -> R,
    ) -> R {
        let file = json!({"branch": "topic"});
        let elsewhere = BTreeMap::new();
        f(Context {
            job,
            file: &file,
            held: None,
            refresh: None,
            formatted: None,
            format_errors: None,
            unsent: None,
            passed: None,
            pass: None,
            elsewhere: &elsewhere,
            build: None,
            merge: None,
            ready: &Ask::Plain,
            given,
            limits,
            relay: false,
        })
    }

    fn render_full(job: &Job, limits: &Limits) -> String {
        with_author_context(job, limits, None, build)
    }

    fn fit_author(job: &Job, limits: &Limits, dir: &Path, limit: PromptLimit) -> Result<Fitted> {
        with_author_context(job, limits, None, |c| build_fitted(c, "", dir, limit))
    }

    fn note(id: &str, kind: &str, text: &str) -> Value {
        json!({
            "env": {"v": 1, "id": id, "kind": kind, "sender": "coordinator"},
            "body": {"text": text}
        })
    }

    fn draft_with_comment_and_history() -> Draft {
        Draft {
            before_texts: "required\n".into(),
            texts: vec![TextSection {
                kind: Kind::Comment,
                which: "Comments on the task".into(),
                all: 1,
                shown: vec![json!({"id":1,"author":"a","body":"x".repeat(1000)})],
                left_out: vec![],
                comment_limit: "unbounded".into(),
                prompt_limit: None,
                notice: OmissionNotice::Full,
            }],
            between: String::new(),
            history: vec![HistoryNote {
                raw: format!("note-old-{}", "é".repeat(200)),
                is_sendback: false,
            }],
            tail: String::new(),
            has_current_sendback: true,
            review: false,
        }
    }

    fn without_comment(mut draft: Draft, notice: OmissionNotice) -> Draft {
        let removed = draft.texts[0].shown.pop().unwrap();
        draft.texts[0].left_out.push((removed, 0));
        draft.texts[0].notice = notice;
        draft
    }

    #[test]
    fn thread_under_the_limit_is_unchanged_and_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        v["mode"] = json!("normal");
        let comment =
            json!({"id": 7, "author": "alex", "at": "2026-12-19T10:00:00Z", "body": "a note"});
        v["thread"]["text"]["comments"] = json!([comment]);
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let expected = render_full(&job, &limits);
        let limit = PromptLimit {
            bytes: expected.len() as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert_eq!(fitted.prompt, expected);
        // Independently assemble the exact pre-change context block to verify ordering and bytes.
        let mut issue_text = v["thread"]["text"].clone();
        issue_text.as_object_mut().unwrap().remove("comments");
        issue_text.as_object_mut().unwrap().remove("reviews");
        let hist = &v["history"][0];
        let handoff = &v["handoff"]["record"];
        let item = &job.items()[0];
        let env = &item.note["env"];
        let mut body = item.note["body"].clone();
        let text = body["text"].as_str().unwrap().to_owned();
        body.as_object_mut().unwrap().remove("text");
        let mut expected_tail = format!(
            "State mode is normal.\n\
             Task thread. {OTHERS}\n{issue_text}\n\
             Comments on the task. {OTHERS}\n\
             Those on its pull request are among them and are not marked.\n\
             {comment}\n\
             Earlier note\n{hist}\n\
             Handoff\n{handoff}\n\
             --- Note 1 of 1 (seq {}, delivery {}) ---\n{env}\n{text}\n",
            item.seq, item.delivery
        );
        if body != json!({}) {
            expected_tail.push_str(&format!("{body}\n"));
        }
        assert!(
            fitted.prompt.ends_with(&expected_tail),
            "expected pre-change context tail:\n{expected_tail}\nactual:\n{}",
            fitted.prompt
        );
        assert!(existing_history_dir(dir.path(), &job.seat).is_none());
        assert!(!dir.path().join("tmp").exists());
    }

    #[test]
    fn thread_over_the_limit_spills_oldest_notes_keeps_starting_note_and_names_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let n1 = note("note-old-1", "note.build", &"a".repeat(2000));
        let n2 = note("note-old-2", "note.test", &"b".repeat(2000));
        let n3 = note("note-new-3", "note.build", &"c".repeat(2000));
        v["history"] = json!([n1, n2, n3]);
        v["notes"][0]["note"]["body"]["text"] = json!("START-MARKER-DO-NOT-CUT");
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        // Allow enough room for the preamble, starting note, n3, and spill notice,
        // but not n1 and n2.
        let limit = PromptLimit {
            bytes: (full.len() - 2500) as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.len() as u64 <= limit.bytes);
        assert!(fitted.prompt.contains("START-MARKER-DO-NOT-CUT"));
        assert!(fitted.prompt.contains("note-new-3"));
        assert!(!fitted.prompt.contains("note-old-1"));
        assert!(!fitted.prompt.contains("note-old-2"));
        assert!(
            fitted
                .prompt
                .contains("2 older notes of this task are left out"),
            "{}",
            fitted.prompt
        );

        let seat_dir = existing_history_dir(dir.path(), &job.seat).unwrap();
        let file = seat_dir.join(format!("earlier-notes-{}.jsonl", job.turn_id));
        assert!(fitted.prompt.contains(&file.display().to_string()));
        let saved = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = saved.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(serde_json::from_str::<Value>(lines[0]).unwrap(), n1);
        assert_eq!(serde_json::from_str::<Value>(lines[1]).unwrap(), n2);
    }

    #[test]
    fn last_sendback_stays_in_whole_while_older_and_newer_other_notes_spill() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let n1 = note("note-hist-1", "note.assign", &"a".repeat(2000));
        let sb_old = note("note-sb-old", "note.sendback", &"s".repeat(2000));
        let sb_last = note("note-sb-last", "note.sendback", "LAST-SENDBACK-KEEP-WHOLE");
        let n4 = note("note-hist-4", "note.build", &"d".repeat(2000));
        v["history"] = json!([n1, sb_old, sb_last, n4]);
        v["notes"][0]["note"]["env"]["kind"] = json!("note.assign");
        v["notes"][0]["note"]["body"]["text"] = json!("STARTING-NOTE-WHOLE");
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        // Tight enough to force spilling n1, sb_old, and n4, while keeping sb_last and start.
        let limit = PromptLimit {
            bytes: (full.len() - 5000) as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.len() as u64 <= limit.bytes);
        assert!(fitted.prompt.contains("STARTING-NOTE-WHOLE"));
        assert!(fitted.prompt.contains("LAST-SENDBACK-KEEP-WHOLE"));
        assert!(!fitted.prompt.contains("note-hist-1"));
        assert!(!fitted.prompt.contains("note-sb-old"));
        assert!(!fitted.prompt.contains("note-hist-4"));
        assert!(
            fitted
                .prompt
                .contains("3 older notes of this task are left out")
        );

        let file = existing_history_dir(dir.path(), &job.seat)
            .unwrap()
            .join(format!("earlier-notes-{}.jsonl", job.turn_id));
        let saved = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = saved.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(serde_json::from_str::<Value>(lines[0]).unwrap(), n1);
        assert_eq!(serde_json::from_str::<Value>(lines[1]).unwrap(), sb_old);
        assert_eq!(serde_json::from_str::<Value>(lines[2]).unwrap(), n4);
    }

    #[test]
    fn open_review_findings_stay_in_whole_while_comments_and_resolved_findings_trim() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        v["history"] = json!([note("note-old", "note.build", &"h".repeat(1500))]);
        v["thread"]["text"]["comments"] = json!([
            {"id": 1, "author": "a", "at": "2026-12-19T10:00:00Z", "body": "c".repeat(2000)}
        ]);
        v["thread"]["text"]["reviews"] = json!([{
            "id": 3,
            "pr": 40,
            "head": "a".repeat(40),
            "author": "rev",
            "verdict": "changes-requested",
            "body": "r".repeat(2000),
            "findings": [
                {"id": 10, "author": "rev", "resolved": true, "body": "x".repeat(2000)},
                {"id": 11, "author": "rev", "resolved": false, "body": "OPEN-FINDING-MUST-STAY"}
            ]
        }]);
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        // Force spilling history AND trimming comment, review, and resolved finding,
        // while leaving room for the open finding and omission notices.
        let limit = PromptLimit {
            bytes: (full.len() - 6000) as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.len() as u64 <= limit.bytes);
        assert!(fitted.prompt.contains("OPEN-FINDING-MUST-STAY"));
        assert!(!fitted.prompt.contains(&"c".repeat(2000)));
        assert!(!fitted.prompt.contains(&"r".repeat(2000)));
        assert!(!fitted.prompt.contains(&"x".repeat(2000)));
        // Only the open finding was shown, so `given` does not claim the omitted texts.
        assert!(!fitted.given.contains_key("1"));
        assert!(!fitted.given.contains_key("review-3"));
        assert!(!fitted.given.contains_key("finding-10"));
        assert!(fitted.given.contains_key("finding-11"));
    }

    #[test]
    fn un_fittable_request_fails_before_launch_without_writing_history_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        v["history"] = json!([note("note-old", "note.build", &"h".repeat(1000))]);
        v["notes"][0]["note"]["body"]["text"] = json!("x".repeat(3000));
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let limit = PromptLimit {
            bytes: 1500,
            chars: None,
        };
        let err = fit_author(&job, &limits, dir.path(), limit)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("too large for agy"), "{err}");
        assert!(err.contains("1500 bytes"), "{err}");
        assert!(existing_history_dir(dir.path(), &job.seat).is_none());
        assert!(!dir.path().join("tmp").exists());
    }

    #[test]
    fn current_sendback_allows_older_history_sendback_to_spill() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let sb_old = note("note-sb-old", "note.sendback", &"s".repeat(2500));
        v["history"] = json!([sb_old]);
        v["notes"][0]["note"]["env"]["kind"] = json!("note.sendback");
        v["notes"][0]["note"]["body"] = json!({"text": "CURRENT-SENDBACK-WHOLE"});
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        let limit = PromptLimit {
            bytes: (full.len() - 1500) as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.len() as u64 <= limit.bytes);
        assert!(fitted.prompt.contains("CURRENT-SENDBACK-WHOLE"));
        assert!(!fitted.prompt.contains("note-sb-old"));
        assert!(
            fitted
                .prompt
                .contains("1 older note of this task is left out")
        );
    }

    #[test]
    fn open_findings_without_resolved_field_beat_newer_resolved_findings() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let host = crate::limits::HostFile::new();
        let limits = host.roles("comment_bytes = 1024");
        v["thread"]["text"]["reviews"] = json!([{
            "id": 3,
            "pr": 40,
            "head": "a".repeat(40),
            "author": "rev",
            "verdict": "changes-requested",
            "body": "review summary",
            "findings": [
                {"id": 1, "author": "rev", "body": "OLD-OPEN-FINDING"},
                {"id": 2, "author": "rev", "resolved": true, "body": "z".repeat(1200)}
            ]
        }]);
        let job = Job::parse(&v).unwrap();
        let limit = PromptLimit::default_for("agy");
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.contains("OLD-OPEN-FINDING"));
        assert!(!fitted.prompt.contains(&"z".repeat(1200)));
        assert!(fitted.given.contains_key("finding-1"));
        assert!(!fitted.given.contains_key("finding-2"));
    }

    #[test]
    fn codex_char_limit_spills_oldest_notes_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("codex");
        let n1 = note("note-old-utf8", "note.build", &"é".repeat(1000));
        let n2 = note("note-new-utf8", "note.build", &"é".repeat(1000));
        v["history"] = json!([n1, n2]);
        v["notes"][0]["note"]["body"]["text"] = json!("KEEP-START");
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        let full_chars = full.chars().count() as u64;
        // Plenty of bytes, tight character limit: must spill n1 and keep n2 + start.
        let limit = PromptLimit {
            bytes: full.len() as u64 + 10_000,
            chars: Some(full_chars - 500),
        };
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.chars().count() as u64 <= limit.chars.unwrap());
        assert!(fitted.prompt.contains("KEEP-START"));
        assert!(fitted.prompt.contains("note-new-utf8"));
        assert!(!fitted.prompt.contains("note-old-utf8"));
    }

    #[test]
    fn open_finding_over_comment_bytes_stays_whole_and_cut_open_finding_fails() {
        let dir = tempfile::tempdir().unwrap();
        let host = crate::limits::HostFile::new();
        let limits = host.roles("comment_bytes = 1024");
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let big_open = format!("BIG-OPEN-{}", "x".repeat(2000));
        v["thread"]["text"]["reviews"] = json!([{
            "id": 3,
            "pr": 40,
            "head": "a".repeat(40),
            "author": "rev",
            "verdict": "changes-requested",
            "body": "review summary",
            "findings": [
                {"id": 1, "author": "rev", "resolved": false, "body": big_open}
            ]
        }]);
        let job = Job::parse(&v).unwrap();
        let limit = PromptLimit::default_for("agy");
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.contains(&big_open));
        assert!(fitted.given.contains_key("finding-1"));

        // A cut or wire_cut open finding cannot satisfy the whole-finding guarantee.
        for mark in [
            ("cut", json!(300_000)),
            ("wire_cut", json!({"original_bytes": 200_000})),
        ] {
            let mut cut_v = v.clone();
            cut_v["thread"]["text"]["reviews"][0]["findings"][0][mark.0] = mark.1;
            let job = Job::parse(&cut_v).unwrap();
            let err = fit_author(&job, &limits, dir.path(), limit)
                .err()
                .unwrap()
                .to_string();
            assert!(
                err.contains("finding-1") && err.contains("cut"),
                "{}: {err}",
                mark.0
            );
        }
        // A resolved finding with `cut` does not block launch.
        v["thread"]["text"]["reviews"][0]["findings"][0]["resolved"] = json!(true);
        v["thread"]["text"]["reviews"][0]["findings"][0]["cut"] = json!(300_000);
        let job = Job::parse(&v).unwrap();
        assert!(fit_author(&job, &limits, dir.path(), limit).is_ok());
    }

    #[test]
    fn fresh_session_does_not_inherit_previous_sessions_given() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        v["thread"]["text"]["comments"] = json!([
            {"id": 1, "author": "a", "at": "2026-12-19T10:00:00Z", "body": "c".repeat(2000)}
        ]);
        let job = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let full = render_full(&job, &limits);
        // Tight enough to omit comment 1.
        let limit = PromptLimit {
            bytes: (full.len() - 1000) as u64,
            chars: None,
        };
        let mut stale = Given::new();
        stale.insert("1".into(), "stale-hash".into());
        stale.insert("99".into(), "old-session-hash".into());
        let fitted = with_author_context(&job, &limits, Some(&stale), |c| {
            build_fitted(c, "", dir.path(), limit)
        })
        .unwrap();
        assert!(!fitted.given.contains_key("1"));
        assert!(!fitted.given.contains_key("99"));
    }

    #[test]
    fn compact_notice_allows_tight_prompt_after_dropping_short_comment() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        v["history"] = json!([]);
        let job_without_comment = Job::parse(&v).unwrap();
        let limits = Limits::default();
        let mandatory_len = render_full(&job_without_comment, &limits).len();

        v["thread"]["text"]["comments"] = json!([
            {"id": 1, "author": "a", "at": "2026-12-19T10:00:00Z", "body": "short"}
        ]);
        let job = Job::parse(&v).unwrap();
        let full_len = render_full(&job, &limits).len();
        // Limit is smaller than full_len, and only 80 bytes above mandatory_len —
        // too tight for the ~360-byte detailed omission notice, but enough for the compact one.
        let limit = PromptLimit {
            bytes: (mandatory_len + 80) as u64,
            chars: None,
        };
        assert!(limit.bytes < full_len as u64);
        let fitted = fit_author(&job, &limits, dir.path(), limit).unwrap();
        assert!(fitted.prompt.len() as u64 <= limit.bytes);
        assert!(
            fitted.prompt.contains("1 comment omitted (prompt limit)"),
            "{}",
            fitted.prompt
        );
        assert!(!fitted.given.contains_key("1"));

        // When mandatory content is already at the exact limit (0 spare bytes),
        // the inline notice for the omitted optional comment yields completely.
        let exact = PromptLimit {
            bytes: mandatory_len as u64,
            chars: None,
        };
        let fitted = fit_author(&job, &limits, dir.path(), exact).unwrap();
        assert_eq!(fitted.prompt.len(), mandatory_len);
        assert_eq!(fitted.prompt, render_full(&job_without_comment, &limits));
        assert!(!fitted.given.contains_key("1"));
    }

    #[test]
    fn fitting_retries_with_history_inline_when_spilling_only_saves_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("codex");
        let job = Job::parse(&v).unwrap();
        let draft = draft_with_comment_and_history;
        let inline =
            without_comment(draft(), OmissionNotice::Compact).render(None, &BTreeSet::new());
        let inline_size = PromptSize::of(&inline);
        let full_size = PromptSize::of(&draft().render_unbounded());
        let limit = PromptLimit {
            bytes: full_size.bytes,
            chars: Some(inline_size.chars),
        };
        let file = history_file_path(dir.path(), &job.seat, &job.turn_id);
        let notice = spill_notice(1, &file, limit);
        let entry = history_entry_size(&draft().history[0].raw);
        assert!(entry.bytes > PromptSize::of(&notice).bytes);
        let spilled = without_comment(draft(), OmissionNotice::None)
            .render(Some(&notice), &BTreeSet::from([0]));
        assert!(limit.accepts(inline_size));
        assert!(!limit.accepts(PromptSize::of(&spilled)));

        let fitted = draft().fit(dir.path(), &job, None, limit).unwrap();
        assert!(fitted.prompt.contains("note-old-"));
        assert!(fitted.prompt.contains("1 comment omitted (prompt limit)"));
        assert!(limit.accepts(PromptSize::of(&fitted.prompt)));
        assert!(existing_history_dir(dir.path(), &job.seat).is_none());
    }

    #[test]
    fn fitting_keeps_a_byte_saving_spill_with_a_character_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("codex");
        let job = Job::parse(&v).unwrap();
        let draft = draft_with_comment_and_history;
        let inline = without_comment(draft(), OmissionNotice::None).render(None, &BTreeSet::new());
        let inline_size = PromptSize::of(&inline);
        let full_size = PromptSize::of(&draft().render_unbounded());
        let limit = PromptLimit {
            bytes: inline_size.bytes - 1,
            chars: Some(full_size.chars),
        };
        let file = history_file_path(dir.path(), &job.seat, &job.turn_id);
        let notice = spill_notice(1, &file, limit);
        let notice_size = PromptSize::of(&notice);
        let entry = history_entry_size(&draft().history[0].raw);
        assert!(entry.bytes > notice_size.bytes && entry.chars < notice_size.chars);
        let spilled = without_comment(draft(), OmissionNotice::None)
            .render(Some(&notice), &BTreeSet::from([0]));
        assert!(!limit.accepts(inline_size));
        assert!(limit.accepts(PromptSize::of(&spilled)));

        let fitted = draft().fit(dir.path(), &job, None, limit).unwrap();
        assert!(!fitted.prompt.contains("note-old-"));
        assert!(limit.accepts(PromptSize::of(&fitted.prompt)));
        let saved = existing_history_dir(dir.path(), &job.seat)
            .unwrap()
            .join(format!("earlier-notes-{}.jsonl", job.turn_id));
        assert!(
            std::fs::read_to_string(saved)
                .unwrap()
                .contains("note-old-")
        );
    }

    #[test]
    fn a_dominant_spill_keeps_its_size_when_neither_form_fits() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = example("history-new-session");
        v["binding"]["runtime"] = json!("agy");
        let job = Job::parse(&v).unwrap();
        let draft = draft_with_comment_and_history;
        let limit = PromptLimit {
            bytes: 1,
            chars: None,
        };
        let file = history_file_path(dir.path(), &job.seat, &job.turn_id);
        let notice = spill_notice(1, &file, limit);
        let entry = history_entry_size(&draft().history[0].raw);
        assert!(entry.bytes > PromptSize::of(&notice).bytes);
        let spilled = without_comment(draft(), OmissionNotice::None)
            .render(Some(&notice), &BTreeSet::from([0]));
        let spilled_size = PromptSize::of(&spilled);
        let inline = without_comment(draft(), OmissionNotice::None).render(None, &BTreeSet::new());
        let inline_size = PromptSize::of(&inline);
        assert!(spilled_size.bytes < inline_size.bytes);

        let why = draft().fit(dir.path(), &job, None, limit).err().unwrap();
        assert!(
            why.to_string().contains(&format!("at {spilled_size}")),
            "{why}"
        );
        assert!(
            !why.to_string().contains(&format!("at {inline_size}")),
            "{why}"
        );
        assert!(existing_history_dir(dir.path(), &job.seat).is_none());
    }

    #[test]
    fn existing_history_dir_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let v = example("history-new-session");
        let job = Job::parse(&v).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("tmp")).unwrap();
        assert!(existing_history_dir(dir.path(), &job.seat).is_none());
    }
}
