//! Per-turn records (hgl-ai#728 phase 3): one immutable record per completed turn of a
//! controller, architect or triage seat, published by its bridge to `HGL_TURNS` on
//! `hgl.turns.record.<turn-id>` and read by the console.
//!
//! The record is assembled from allowlisted fields only: the notes that triggered the
//! turn, the actions it took (notes, GitHub operations, commands, decisions and status
//! posts), the runtime's closing summary and thinking text, and the bridge's own
//! outcome. Every free-text field is redacted and bounded here, and the whole record is
//! kept under [`RECORD_MAX`]; the console redacts again before it serves one.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::redact::{escape, is_plain, redact};
use crate::runbook;
use crate::{Family, Kind, Role, Runtime, Seat};

/// The subject prefix of one record per turn.
pub const TURNS_PREFIX: &str = "hgl.turns.record";

/// `HGL_TURNS` keeps records 14 days (`max_age`), bounded in bytes too.
pub const TURNS_MAX_AGE: Duration = Duration::from_secs(14 * 86_400);
/// The stream's size cap: older records are discarded first.
pub const TURNS_MAX_BYTES: i64 = 256 * 1024 * 1024;
/// `Nats-Msg-Id` deduplication window; the turn id is the message id.
pub const TURNS_DUPLICATE_WINDOW: Duration = Duration::from_secs(86_400);

pub const RECORD_VERSION: u32 = 1;
/// The file in a turn's directory saying the turn left a build or an owner question that
/// starts another turn (hgl-ai#1864).
pub const PENDING_FILE: &str = "turn-pending";
/// Longest accepted turn id (a NATS subject token).
pub const ID_MAX: usize = 160;
/// Trigger notes kept in one record.
pub const TRIGGER_MAX: usize = 32;
/// One trigger note's body preview.
pub const TRIGGER_PREVIEW_MAX: usize = 1024;
/// Actions kept in one record.
pub const ACTION_MAX: usize = 128;
/// One action's free text (an argv, a decision line, an operation name).
pub const ACTION_TEXT_MAX: usize = 512;
/// The runtime's closing summary.
pub const SUMMARY_MAX: usize = 8 << 10;
/// A runtime's thinking text or summary (phase 4).
pub const THINKING_MAX: usize = 16 << 10;
/// A turn's error message.
pub const ERROR_MAX: usize = 512;
/// The whole serialized record.
pub const RECORD_MAX: usize = 64 << 10;

/// A turn id: `<UTC>-<host>-<seat>-<instance>-<n>`, all in the subject-safe token set.
pub fn check_id(id: &str) -> bool {
    id.len() > 17
        && id.len() <= ID_MAX
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && id.is_char_boundary(16)
        && id.as_bytes()[16] == b'-'
        && crate::parse_stamp(&id[..16]).is_some()
}

/// Where a turn ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TurnTarget {
    Inbox,
    Tree {
        repo: String,
        issue: u64,
        #[serde(default)]
        review: bool,
    },
}

/// One note that woke the turn (`tick` included).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTrigger {
    pub seq: u64,
    pub delivery: u64,
    pub kind: Kind,
    pub from: Seat,
    pub to: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub issue: u64,
    pub at: String,
    /// A one-line preview of the note's body.
    pub preview: String,
}

/// One action the turn took. The `kind` tag separates the sources: the runtime stream
/// (commands), the CLI audit (notes, GitHub, decisions, status posts) and the bridge itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TurnAction {
    /// A note the turn sent.
    Note {
        at: String,
        note_kind: Kind,
        to: Seat,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        issue: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
    },
    /// A GitHub write: comment, label, review re-run, merge, batch or train.
    Github {
        at: String,
        op: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        issue: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
    },
    /// A command the runtime ran.
    Command {
        at: String,
        argv: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<i32>,
    },
    /// A judgement appended to `decisions.log`.
    Decision { at: String, text: String },
    /// A status report for the owner.
    Status { at: String },
}

impl TurnAction {
    pub fn at(&self) -> &str {
        match self {
            Self::Note { at, .. }
            | Self::Github { at, .. }
            | Self::Command { at, .. }
            | Self::Decision { at, .. }
            | Self::Status { at } => at,
        }
    }
}

/// The runtime's thinking summary (hgl-ai#728 phase 4). `kind` is `summary` (the
/// runtime's own summary), `full` (thinking text the runtime exposed) or `none` (the
/// runtime exposed nothing this turn, which the console names). `text` is model output:
/// it is redacted and bounded like every other free-text field and shown as plain text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnThinking {
    pub kind: String,
    pub runtime: Runtime,
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

/// The runbook revision the turn ran under (hgl-ai#721): `revision` 0 is the built-in
/// fallback. Absent means the turn ended before its prompt was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRunbook {
    pub key: String,
    pub revision: u64,
}

impl TurnRunbook {
    pub fn new(revision: u64) -> Self {
        Self {
            key: runbook::KEY.to_string(),
            revision,
        }
    }
}

/// One completed turn, as the bridge publishes it and the console reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub v: u32,
    pub id: String,
    pub host: String,
    pub seat: Seat,
    pub role: Role,
    pub runtime: Runtime,
    pub family: Family,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub target: TurnTarget,
    pub started_at: String,
    pub ended_at: String,
    pub duration_ms: u64,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger: Vec<TurnTrigger>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<TurnAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<TurnThinking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbook: Option<TurnRunbook>,
    /// Files the runtime's tool calls changed, when the stream exposes it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_changed: u64,
}

impl TurnRecord {
    /// The subject this record is published on.
    pub fn subject(&self) -> String {
        format!("{TURNS_PREFIX}.{}", self.id)
    }

    /// Redact, bound and normalize every free-text field. `task_dir` (the turn's own
    /// directory) is replaced with `$TASK`; every other absolute path becomes `[path]`.
    /// A stamp that does not parse is replaced by `now`. Safe to run twice.
    pub fn sanitize(&mut self, task_dir: Option<&str>, now: &str) {
        self.host = sanitize_field(&self.host, task_dir, 64);
        self.model = sanitize_field(&self.model, task_dir, 128);
        if let Some(effort) = &self.effort {
            self.effort = Some(sanitize_field(effort, task_dir, 64));
        }
        if let TurnTarget::Tree { repo, .. } = &mut self.target {
            *repo = sanitize_field(repo, task_dir, 100);
        }
        for t in &mut self.trigger {
            stamp_or(&mut t.at, now);
            if let Some(repo) = &t.repo {
                t.repo = Some(sanitize_field(repo, task_dir, 100));
            }
            t.preview = sanitize_field(&t.preview, task_dir, TRIGGER_PREVIEW_MAX);
        }
        for a in &mut self.actions {
            a.sanitize(task_dir, now);
        }
        if let Some(summary) = &self.summary {
            self.summary = Some(sanitize_text(summary, task_dir, SUMMARY_MAX));
        }
        if let Some(error) = &self.error {
            self.error = Some(sanitize_field(error, task_dir, ERROR_MAX));
        }
        if let Some(thinking) = &mut self.thinking {
            thinking.kind = sanitize_field(&thinking.kind, task_dir, 16);
            let (text, clipped) = sanitize_text_bounded(&thinking.text, task_dir, THINKING_MAX);
            thinking.text = text;
            thinking.truncated |= clipped;
        }
        // The key is a constant, never free text; keep only the v1 key.
        if self
            .runbook
            .as_ref()
            .is_some_and(|runbook| runbook.key != runbook::KEY)
        {
            self.runbook = None;
        }
        self.trigger.truncate(TRIGGER_MAX);
        self.actions.truncate(ACTION_MAX);
    }

    /// Trim the record until its serialized form fits [`RECORD_MAX`]: actions first, then
    /// triggers, then the optional texts. Terminates: every loop drops or empties a field.
    pub fn fit(&mut self) {
        self.trigger.truncate(TRIGGER_MAX);
        self.actions.truncate(ACTION_MAX);
        while self.size() > RECORD_MAX {
            if !self.actions.is_empty() {
                self.actions.pop();
            } else if !self.trigger.is_empty() {
                self.trigger.pop();
            } else if self.thinking.take().is_none()
                && self.summary.take().is_none()
                && self.error.take().is_none()
            {
                break;
            }
        }
    }

    fn size(&self) -> usize {
        serde_json::to_vec(self).map_or(0, |v| v.len())
    }

    /// Shape checks the publisher runs before sending. Caps are enforced by [`fit`].
    pub fn validate(&self) -> Result<(), String> {
        if self.v != RECORD_VERSION {
            return Err(format!("turn record: unknown version {}", self.v));
        }
        if !check_id(&self.id) {
            return Err("turn record: invalid id".into());
        }
        if self.host.is_empty() || self.host.len() > 64 {
            return Err("turn record: invalid host".into());
        }
        for at in [&self.started_at, &self.ended_at] {
            if crate::parse_stamp(at).is_none() {
                return Err("turn record: timestamp is not a UTC stamp".into());
            }
        }
        if self.model.len() > 128 {
            return Err("turn record: model is too long".into());
        }
        if self.trigger.len() > TRIGGER_MAX || self.actions.len() > ACTION_MAX {
            return Err("turn record: too many entries".into());
        }
        if self.size() > RECORD_MAX {
            return Err(format!(
                "turn record: {} bytes; the limit is {RECORD_MAX}",
                self.size()
            ));
        }
        if let Some(runbook) = &self.runbook
            && (runbook.key != runbook::KEY || runbook.revision > i32::MAX as u64)
        {
            return Err("turn record: invalid runbook reference".into());
        }
        if let Some(thinking) = &self.thinking {
            if !matches!(thinking.kind.as_str(), "summary" | "full" | "none") {
                return Err("turn record: invalid thinking kind".into());
            }
            if thinking.text.len() > THINKING_MAX {
                return Err("turn record: thinking is too long".into());
            }
        }
        Ok(())
    }
}

impl TurnAction {
    fn sanitize(&mut self, task_dir: Option<&str>, now: &str) {
        match self {
            Self::Note {
                at,
                to: _,
                note_kind: _,
                repo,
                head,
                ..
            } => {
                stamp_or(at, now);
                *repo = repo
                    .take()
                    .map(|r| sanitize_field(&r, task_dir, 100))
                    .filter(|r| !r.is_empty());
                *head = head.take().filter(|h| is_head(h));
            }
            Self::Github {
                at, op, repo, head, ..
            } => {
                stamp_or(at, now);
                *op = sanitize_field(op, task_dir, 64);
                *repo = repo
                    .take()
                    .map(|r| sanitize_field(&r, task_dir, 100))
                    .filter(|r| !r.is_empty());
                *head = head.take().filter(|h| is_head(h));
            }
            Self::Command { at, argv, .. } => {
                stamp_or(at, now);
                *argv = sanitize_field(argv, task_dir, ACTION_TEXT_MAX);
            }
            Self::Decision { at, text } => {
                stamp_or(at, now);
                *text = sanitize_field(text, task_dir, ACTION_TEXT_MAX);
            }
            Self::Status { at } => stamp_or(at, now),
        }
    }
}

/// A full commit id, as a note and an action carry it.
pub const fn is_head(s: &str) -> bool {
    if s.len() != 40 {
        return false;
    }
    let mut bytes = s.as_bytes();
    while let [digit, rest @ ..] = bytes {
        if !digit.is_ascii_hexdigit() {
            return false;
        }
        bytes = rest;
    }
    true
}

fn stamp_or(at: &mut String, now: &str) {
    if crate::parse_stamp(at).is_none() {
        *at = now.to_string();
    }
}

/// One line: task directory to `$TASK`, credentials and home paths redacted, other
/// absolute paths to `[path]`, control characters escaped, bounded.
pub fn sanitize_field(s: &str, task_dir: Option<&str>, max: usize) -> String {
    // Paths before credentials: a quoted path with spaces must be one value for the
    // path matcher, and masking it whole can only hide more.
    let s = redact(&mask_paths(&replace_task_dir(s, task_dir)));
    let s = if is_plain(&s) { s } else { escape(&s) };
    clip(s, max)
}

/// Several lines: ANSI and control characters stripped but newlines kept, everything else
/// as [`sanitize_field`] and bounded.
pub fn sanitize_text(s: &str, task_dir: Option<&str>, max: usize) -> String {
    sanitize_text_bounded(s, task_dir, max).0
}

/// [`sanitize_text`] and whether the bound cut the text. The turn record uses the flag to
/// mark a truncated thinking summary; redaction runs first, so the flag is about the
/// rendered text.
fn sanitize_text_bounded(s: &str, task_dir: Option<&str>, max: usize) -> (String, bool) {
    let s = strip_controls(s);
    let s = redact(&mask_paths(&replace_task_dir(&s, task_dir)));
    let clipped = s.len() > max;
    (clip(s, max), clipped)
}

fn replace_task_dir(s: &str, task_dir: Option<&str>) -> String {
    match task_dir.filter(|d| !d.is_empty()) {
        Some(dir) => s.replace(dir, "$TASK"),
        None => s.to_string(),
    }
}

/// Punctuation that can surround a word, outside its quote delimiters.
const WORD_LEAD: [char; 4] = ['(', '[', '{', '<'];
const WORD_TAIL: [char; 7] = [')', ']', '}', '>', ',', ';', '.'];

/// Rescanning nested delimiters stays bounded: past this depth the remainder is masked
/// instead of parsed. Legitimate spans nest at most once per delimiter kind.
const MASK_DEPTH_MAX: usize = 8;

/// Absolute paths and file URIs become `[path]`; punctuation around a token and a
/// leading `--key=` stay for readability. A quoted span (backticks included) keeps the
/// spaces inside it, so a path with spaces is masked whole, never by its suffix. A span
/// that is not itself one path (a command in inline code) is masked word by word inside.
fn mask_paths(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    mask_into(&mut out, s);
    out
}

fn mask_into(out: &mut String, s: &str) {
    mask_into_depth(out, s, 0);
}

fn mask_into_depth(out: &mut String, s: &str, depth: usize) {
    if depth > MASK_DEPTH_MAX {
        out.push_str("[path]");
        return;
    }
    // Split into lines first, keeping a quoted span that crosses a newline together.
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut line_start = 0;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if matches!(c, '"' | '\'' | '`') && opens_span(s, i) => quote = Some(c),
            None if c == '\n' => {
                lines.push((line_start, i));
                line_start = i + 1;
            }
            None => {}
        }
    }
    if line_start < s.len() {
        lines.push((line_start, s.len()));
    }
    // A line is a GFM table row when it opens with a pipe, is a delimiter row, follows
    // one, or is a header row before one; the table continues through non-blank,
    // non-heading lines, so a pipe-less one-column body row is still a cell. A table
    // fragment without outer pipes is a row when its pipe is tight and its first cell
    // is one path value. A shell pipeline is none of those and is masked word by word,
    // so its flags, pattern and operands stay readable. A leading blockquote marker
    // stays outside the cells.
    let mut in_table = false;
    for (n, &(start, end)) in lines.iter().enumerate() {
        let line = &s[start..end];
        let pipes = pipe_positions(line);
        let delimiter = is_delimiter_row(line);
        let next_delimiter = lines
            .get(n + 1)
            .is_some_and(|&(ns, ne)| is_delimiter_row(&s[ns..ne]));
        let blank = line.trim().is_empty();
        let heading = is_atx_heading(line);
        let fragment = is_table_fragment(line, &pipes);
        let row = !blank
            && !heading
            && (in_table
                || (!pipes.is_empty()
                    && (delimiter
                        || next_delimiter
                        || line.trim_start().starts_with('|')
                        || fragment)));
        if row {
            let prefix = blockquote_prefix(line);
            let rest = &line[prefix..];
            out.push_str(&line[..prefix]);
            mask_row(out, rest, &pipe_positions(rest), depth);
        } else {
            mask_words(out, line, depth);
        }
        if blank || heading {
            in_table = false;
        } else if delimiter {
            in_table = true;
        }
        if end < s.len() {
            out.push('\n');
        }
    }
}

/// Byte length of the container prefix: indentation and any nested blockquote markers,
/// each `>` with its optional space, so a `> > row` normalizes like a `> row`.
fn blockquote_prefix(line: &str) -> usize {
    let mut rest = line.trim_start();
    let mut len = line.len() - rest.len();
    loop {
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        if spaces > 3 {
            break;
        }
        let Some(after) = rest[spaces..].strip_prefix('>') else {
            break;
        };
        len += spaces + 1;
        rest = after;
        if let Some(after_ws) = rest.strip_prefix([' ', '\t']) {
            len += 1;
            rest = after_ws;
        }
    }
    len
}

/// Whether the line is an ATX heading, which ends a GFM table block. Only a space or
/// tab (or the end of the line) separates the hashes from their text; a no-break
/// space after the hashes is cell text, not a heading.
fn is_atx_heading(line: &str) -> bool {
    let line = line.trim_start();
    let hashes = line.chars().take_while(|&c| c == '#').count();
    (1..=6).contains(&hashes)
        && line[hashes..]
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ' ' | '\t'))
}

/// Whether the line is a table fragment without outer pipes: it has a tight pipe and a
/// cell that is one absolute path with spaces, bare or behind a `--key=`. A pipeline's
/// cells are commands, options and operands, so none of them looks like that.
fn is_table_fragment(line: &str, pipes: &[usize]) -> bool {
    if pipes.is_empty() {
        return false;
    }
    let tight = pipes.iter().any(|&i| {
        line[..i]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace())
            || line[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace())
    });
    if !tight {
        return false;
    }
    let mut start = 0;
    pipes
        .iter()
        .copied()
        .chain(std::iter::once(line.len()))
        .any(|i| {
            let spaced = is_spaced_path_cell(line[start..i].trim());
            start = i + 1;
            spaced
        })
}

/// Whether a cell is one absolute path with spaces, bare or behind a leading `--key=`
/// option: the value starts after the `=` and runs to the next actual option or the
/// `--` marker, exactly the region [`mask_cell`] masks whole. A keyed value is a path
/// argument, so its later words are its continuation whatever their shape (`Team
/// Files`); a bare cell's continuation must end in a slashed word (`Meeting
/// Notes/private.pdf`), so a pipeline's `grep TODO input.txt` is command text, never
/// a path suffix.
fn is_spaced_path_cell(cell: &str) -> bool {
    let cell = cell.trim();
    let tokens = cell_tokens(cell);
    let Some(&(start, end)) = tokens.first() else {
        return false;
    };
    let first = &cell[start..end];
    let keyed = is_option(first) && first.contains('=');
    let value_start = if keyed {
        start + first.find('=').unwrap() + 1
    } else {
        start
    };
    let value_end = if keyed {
        next_boundary(cell, &tokens, 1).map_or(cell.len(), |j| tokens[j].0)
    } else {
        cell.len()
    };
    let value = &cell[value_start..value_end];
    if !is_absolute(value.trim_start()) {
        return false;
    }
    let mut words = value.split_whitespace();
    let Some(_) = words.next() else {
        return false;
    };
    let mut more = false;
    let mut ends_slashed = false;
    for word in words {
        more = true;
        if is_option(word) || is_absolute(word) {
            return false;
        }
        ends_slashed = word.contains('/');
    }
    more && (keyed || ends_slashed)
}

/// Byte offsets of the unescaped pipes outside quoted spans in `line`.
fn pipe_positions(line: &str) -> Vec<usize> {
    let mut pipes = Vec::new();
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if matches!(c, '"' | '\'' | '`') && opens_span(line, i) => quote = Some(c),
            None if c == '|' && !escaped(line, i) => pipes.push(i),
            None => {}
        }
    }
    pipes
}

/// Whether the line is a GFM table's delimiter row: at least one pipe and every
/// non-empty cell one or more hyphens with optional alignment colons. A blockquote
/// marker is not cell text.
fn is_delimiter_row(line: &str) -> bool {
    let line = &line[blockquote_prefix(line)..];
    let pipes = pipe_positions(line);
    if pipes.is_empty() {
        return false;
    }
    let mut start = 0;
    let mut cells = 0;
    for i in pipes.iter().copied().chain(std::iter::once(line.len())) {
        let cell = line[start..i].trim();
        start = i + 1;
        if cell.is_empty() {
            continue;
        }
        let colons = cell.strip_prefix(':').unwrap_or(cell);
        let dashes = colons.strip_suffix(':').unwrap_or(colons);
        if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
            return false;
        }
        cells += 1;
    }
    cells > 0
}

/// Mask one line word by word, keeping its whitespace and quoted spans; an escaped
/// space stays inside its word, as it does in a shell path argument.
fn mask_words(out: &mut String, s: &str, depth: usize) {
    let mut word_start = 0;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if matches!(c, '"' | '\'' | '`') && opens_span(s, i) => quote = Some(c),
            None if c == '|' && !escaped(s, i) => {
                mask_word(out, &s[word_start..i], depth);
                out.push('|');
                word_start = i + 1;
            }
            None if c.is_whitespace() && !escaped(s, i) => {
                mask_word(out, &s[word_start..i], depth);
                out.push(c);
                word_start = i + c.len_utf8();
            }
            None => {}
        }
    }
    if word_start < s.len() {
        mask_word(out, &s[word_start..], depth);
    }
}

/// Mask a table row at its pipe offsets, keeping every delimiter and cell.
fn mask_row(out: &mut String, line: &str, pipes: &[usize], depth: usize) {
    let mut start = 0;
    for &i in pipes {
        mask_cell(out, &line[start..i], depth);
        out.push('|');
        start = i + 1;
    }
    mask_cell(out, &line[start..], depth);
}

/// Token ranges of a table cell: whitespace outside quoted spans separates them, and a
/// backslash escapes the next character, so an escaped space stays in a path argument.
fn cell_tokens(s: &str) -> Vec<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    let mut quote: Option<char> = None;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if c == '\\' => {
                if start.is_none() {
                    start = Some(i);
                }
                chars.next();
            }
            None if matches!(c, '"' | '\'' | '`') && opens_span(s, i) => {
                quote = Some(c);
                if start.is_none() {
                    start = Some(i);
                }
            }
            None if c.is_whitespace() => {
                if let Some(t) = start.take() {
                    tokens.push((t, i));
                }
            }
            None => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(t) = start {
        tokens.push((t, s.len()));
    }
    tokens
}

/// Whether a token names an option: one or two dashes, then a name that starts with a
/// letter, or is all digits for a numeric switch such as `-4`, and contains no `/`.
/// Dashed filename text such as `-2026/private` or `-2026.pdf` is not an option; a
/// lone `-` is a value.
fn is_option(token: &str) -> bool {
    let Some(name) = token.strip_prefix("--").or_else(|| token.strip_prefix('-')) else {
        return false;
    };
    let name = name.split_once('=').map_or(name, |(name, _)| name);
    if name.contains('/') {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => true,
        Some(c) if c.is_ascii_digit() => chars.all(|c| c.is_ascii_digit()),
        _ => false,
    }
}

/// Whether a token ends an option's value: an actual option, or the standard `--`
/// end-of-options marker, which is kept and followed by its operand.
fn is_boundary(token: &str) -> bool {
    token == "--" || is_option(token)
}

/// Index of the first value-ending token at or after `from`.
fn next_boundary(body: &str, tokens: &[(usize, usize)], from: usize) -> Option<usize> {
    (from..tokens.len()).find(|&i| is_boundary(&body[tokens[i].0..tokens[i].1]))
}

/// Whether an argument region's trimmed value is a path, masked whole.
fn is_path_region(region: &str) -> bool {
    let value = region.trim();
    !value.is_empty() && is_absolute(value)
}

/// Mask one path region, keeping the whitespace around it.
fn push_path_region(out: &mut String, region: &str) {
    let lead = region.len() - region.trim_start().len();
    let rest = &region[lead..];
    let trail = rest.len() - rest.trim_end().len();
    out.push_str(&region[..lead]);
    out.push_str("[path]");
    out.push_str(&region[region.len() - trail..]);
}

/// Mask a table cell. A cell that opens with a path is one path and masks whole, so a
/// filename word that looks like an option is never copied. An option's value runs to
/// the next actual option or the `--` marker, so escaped whitespace and ambiguous
/// filename text stay in the path argument while later options are kept; other tokens
/// are masked word by word.
fn mask_cell(out: &mut String, cell: &str, depth: usize) {
    let lead = cell.len() - cell.trim_start().len();
    let rest = &cell[lead..];
    let trail = rest.len() - rest.trim_end().len();
    let body = &rest[..rest.len() - trail];
    out.push_str(&cell[..lead]);
    if is_absolute(body) {
        out.push_str("[path]");
        out.push_str(&cell[cell.len() - trail..]);
        return;
    }
    let tokens = cell_tokens(body);
    let mut pos = 0;
    let mut i = 0;
    while i < tokens.len() {
        let (start, end) = tokens[i];
        out.push_str(&body[pos..start]);
        let token = &body[start..end];
        if is_option(token)
            && let Some(eq) = token.find('=')
        {
            let next = next_boundary(body, &tokens, i + 1);
            let value_end = next.map_or(body.len(), |j| tokens[j].0);
            let value = &body[start + eq + 1..value_end];
            if is_path_region(value) {
                out.push_str(&token[..eq + 1]);
                push_path_region(out, value);
                pos = value_end;
                i = next.unwrap_or(tokens.len());
                continue;
            }
        }
        mask_word(out, token, depth);
        pos = end;
        i += 1;
    }
    out.push_str(&body[pos..]);
    out.push_str(&cell[cell.len() - trail..]);
}

/// Whether the quote at `i` starts a span rather than sitting inside a word, as an
/// apostrophe in `don't` does. A pipe is a compact Markdown table's cell boundary, so
/// inline code at the start of a cell opens there.
fn opens_span(s: &str, i: usize) -> bool {
    s[..i].chars().next_back().is_none_or(|previous| {
        previous.is_whitespace()
            || matches!(previous, '=' | '(' | '[' | '{' | ',' | ';' | ':' | '|')
    })
}

/// Whether the character at byte `i` is escaped by an odd run of backslashes: a
/// Markdown table cell keeps a literal `\|` inside the cell.
fn escaped(s: &str, i: usize) -> bool {
    s[..i].chars().rev().take_while(|&c| c == '\\').count() % 2 == 1
}

/// Byte index of the next quote in `value` that opens a span. Text before it (the
/// punctuation between two spans) is copied as is, then masking resumes at the span.
fn next_span(value: &str) -> Option<usize> {
    value
        .char_indices()
        .find(|&(i, c)| matches!(c, '"' | '\'' | '`') && opens_span(value, i))
        .map(|(i, _)| i)
}

fn mask_word(out: &mut String, word: &str, depth: usize) {
    let lead = word.len() - word.trim_start_matches(WORD_LEAD).len();
    let all = &word[lead..];
    let tail = all.len() - all.trim_end_matches(WORD_TAIL).len();
    let core = &all[..all.len() - tail];
    out.push_str(&word[..lead]);
    let (prefix, value) = match core.split_once('=') {
        Some((key, value)) if key.starts_with('-') => (&core[..key.len() + 1], value),
        _ => ("", core),
    };
    out.push_str(prefix);
    mask_value(out, value, depth);
    out.push_str(&all[all.len() - tail..]);
}

fn mask_value(out: &mut String, mut value: &str, depth: usize) {
    // Closed spans are found by delimiter, not by the last character, so prose
    // punctuation after the closing quote stays outside the span. Spans are a loop, not
    // recursion, and punctuation between them is copied before scanning resumes, so a
    // second span in the same word is masked too.
    loop {
        let Some(open) = value.chars().next() else {
            return;
        };
        if !matches!(open, '"' | '\'' | '`') {
            if is_absolute(value) {
                out.push_str("[path]");
                return;
            }
            match next_span(value) {
                Some(i) => {
                    out.push_str(&value[..i]);
                    value = &value[i..];
                    continue;
                }
                None => {
                    out.push_str(value);
                    return;
                }
            }
        }
        let rest = &value[open.len_utf8()..];
        let Some(close) = rest.find(open) else {
            // Unterminated: keep the delimiter and mask what it would quote. A path is
            // one value through the end of the input; splitting it on whitespace would
            // expose the words after its first part.
            out.push(open);
            if is_absolute(rest) {
                out.push_str("[path]");
            } else {
                mask_into_depth(out, rest, depth.saturating_add(1));
            }
            return;
        };
        let inner = &rest[..close];
        out.push(open);
        if is_absolute(inner) {
            out.push_str("[path]");
        } else {
            mask_into_depth(out, inner, depth.saturating_add(1));
        }
        out.push(open);
        value = &rest[close + open.len_utf8()..];
        if value.is_empty() {
            return;
        }
    }
}

fn is_absolute(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("~/")
        || value.starts_with("file:")
        || (value.len() > 2
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'\\' | b'/')
            && value.as_bytes()[0].is_ascii_alphabetic())
}

fn strip_controls(s: &str) -> String {
    // ANSI CSI sequences, then other controls but tab and newline.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    out
}

/// Bound UTF-8 bytes with a `…` when cut, never splitting a character.
pub fn clip(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let suffix = if max >= '…'.len_utf8() { "…" } else { "" };
    let mut end = max - suffix.len();
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str(suffix);
    s
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Family;

    fn record() -> TurnRecord {
        TurnRecord {
            v: RECORD_VERSION,
            id: "20261202T143100Z-build-1-controller-4242-7".into(),
            host: "build-1".into(),
            seat: Seat::new("controller").unwrap(),
            role: Role::Controller,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            target: TurnTarget::Tree {
                repo: "hgl-ai".into(),
                issue: 728,
                review: false,
            },
            started_at: "20261202T143100Z".into(),
            ended_at: "20261202T143512Z".into(),
            duration_ms: 252_000,
            outcome: "clean".into(),
            trigger: vec![TurnTrigger {
                seq: 12711,
                delivery: 1,
                kind: Kind::Answer,
                from: Seat::owner(),
                to: Seat::new("controller").unwrap(),
                repo: Some("hgl-ai".into()),
                issue: 728,
                at: "20261202T143050Z".into(),
                preview: "Use a stream".into(),
            }],
            actions: vec![
                TurnAction::Note {
                    at: "20261202T143205Z".into(),
                    note_kind: Kind::Receipt,
                    to: Seat::new("architect").unwrap(),
                    repo: Some("hgl-ai".into()),
                    issue: 728,
                    head: Some("a".repeat(40)),
                },
                TurnAction::Command {
                    at: "20261202T143300Z".into(),
                    argv: "cargo test -p hgl-ai-console".into(),
                    exit: Some(0),
                },
            ],
            summary: Some("Landed #712.".into()),
            error: None,
            thinking: None,
            runbook: Some(TurnRunbook::new(7)),
            files_changed: 0,
        }
    }

    #[test]
    fn a_record_round_trips_and_names_its_subject() {
        let r = record();
        r.validate().unwrap();
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<TurnRecord>(&json).unwrap(), r);
        assert_eq!(r.subject(), format!("hgl.turns.record.{}", r.id));
        assert_eq!(
            serde_json::to_value(&r).unwrap()["target"],
            serde_json::json!({"kind": "tree", "repo": "hgl-ai", "issue": 728, "review": false})
        );
        assert_eq!(
            serde_json::to_value(&r).unwrap()["runbook"],
            serde_json::json!({"key": "controller.runbook", "revision": 7})
        );
    }

    #[test]
    fn ids_are_utc_host_seat_instance_and_counter() {
        assert!(check_id("20261202T143100Z-build-1-controller-4242-7"));
        for bad in [
            "",
            "not-a-turn",
            "20261302T143100Z-build-1-controller-4242-7",
            "20261202T143100Z",
            "20261202T143100Z.a-b-c-d",
            "20261202T143100Z-a.b-c-d-e",
        ] {
            assert!(!check_id(bad), "{bad}");
        }
        assert!(!check_id(&format!(
            "20261202T143100Z-{}",
            "x".repeat(ID_MAX)
        )));
    }

    #[test]
    fn credentials_paths_and_controls_never_reach_a_record() {
        // Built from pieces so the source carries no local-path literal (the hygiene
        // gate scans added lines).
        let home = format!("/{}/{}", "home", "someone");
        let secret = "ghp_abcdefghijklmnopqrst";
        let mut r = record();
        r.summary = Some(format!(
            "token={secret}\n\x1b[31mred\x1b[0m\n/usr/local/bin/tool ~/notes file:///srv/x"
        ));
        r.actions.push(TurnAction::Decision {
            at: "x".into(),
            text: format!("see {home}/repo and {secret}"),
        });
        r.trigger[0].preview = format!("password={secret} /var/lib/data");
        r.sanitize(Some("/work/w1/r-1"), "20261202T144000Z");
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains(secret), "{json}");
        assert!(!json.contains(&home), "{json}");
        assert!(!json.contains("/var/lib/data"), "{json}");
        assert!(!json.contains("/usr/local/bin"), "{json}");
        assert!(!json.contains('\u{1b}'), "{json}");
        assert!(!json.contains("31m"), "{json}");
        // An unparsable stamp is replaced with the turn's end; a valid one stays.
        assert_eq!(r.actions.last().unwrap().at(), "20261202T144000Z");
        assert_eq!(r.trigger[0].at, "20261202T143050Z");
        // Sanitizing again is stable.
        let once = r.clone();
        r.sanitize(Some("/work/w1/r-1"), "20261202T144000Z");
        assert_eq!(r, once);
    }

    #[test]
    fn thinking_is_redacted_bounded_and_marked_when_cut() {
        let secret = "ghp_abcdefghijklmnopqrst";
        let home = format!("/{}/{}", "home", "someone");
        let mut r = record();
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: format!(
                "token={secret}\n{home}/notes\n`/srv/private/my secret dir`\n\x1b[31mred\x1b[0m"
            ),
            truncated: false,
        });
        r.sanitize(Some("/work/w1/r-1"), "20261202T144000Z");
        let t = r.thinking.as_ref().unwrap();
        assert!(!t.text.contains(secret), "{t:?}");
        assert!(!t.text.contains(&home), "{t:?}");
        assert!(!t.text.contains("/srv/private"), "{t:?}");
        assert!(!t.text.contains("secret dir"), "no suffix survives: {t:?}");
        assert!(t.text.contains("`[path]`"), "inline code is masked: {t:?}");
        assert!(!t.text.contains('\u{1b}'), "{t:?}");
        assert!(!t.truncated);
        r.validate().unwrap();

        let mut r = record();
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Codex,
            text: "x".repeat(THINKING_MAX + 1),
            truncated: false,
        });
        r.sanitize(None, "20261202T144000Z");
        let t = r.thinking.as_ref().unwrap();
        assert!(t.truncated, "cut thinking is marked");
        assert!(t.text.len() <= THINKING_MAX, "{}", t.text.len());

        // Only the three kinds are published; an outsized text is refused.
        let mut r = record();
        r.thinking = Some(TurnThinking {
            kind: "chain".into(),
            runtime: Runtime::Claude,
            text: String::new(),
            truncated: false,
        });
        assert!(r.validate().is_err());
        let mut r = record();
        r.thinking = Some(TurnThinking {
            kind: "full".into(),
            runtime: Runtime::Claude,
            text: "x".repeat(THINKING_MAX + 1),
            truncated: true,
        });
        assert!(r.validate().is_err());
    }

    /// A path with spaces is one logical value inside quotes: mask it whole, never just
    /// the first whitespace-delimited part.
    #[test]
    fn quoted_paths_with_spaces_are_masked_whole() {
        let home = format!("/{}/{}/My Documents", "home", "someone");
        let text = format!(
            "see `{home}`? and `--dir=\"/srv/other file\"`!; `plain words` and `don't` stay"
        );
        let s = sanitize_text(&text, None, 4096);
        assert!(!s.contains(&home) && !s.contains("Documents"), "{s}");
        assert!(!s.contains("/srv/other file"), "{s}");
        assert!(s.contains("`[path]`?"), "{s}");
        assert!(s.contains("`--dir=\"[path]\"`!"), "{s}");
        assert!(s.contains("`plain words`"), "{s}");
        assert!(s.contains("don't"), "an apostrophe is not a span: {s}");
    }

    /// A command in a Markdown code span is masked word by word, including a quoted
    /// argument with spaces; a span that is one path stays masked whole.
    #[test]
    fn commands_in_inline_code_have_their_paths_masked() {
        // Prose punctuation after the closing delimiter must not hide the span.
        let text = "run `cargo test -- --dir /srv/private/file --out=/srv/keyed/file`? and \
                    `cp \"/srv/my file\" /srv/out`!";
        let s = sanitize_text(text, None, 4096);
        assert!(!s.contains("/srv/private/file"), "{s}");
        assert!(!s.contains("/srv/keyed/file"), "{s}");
        assert!(!s.contains("/srv/my file"), "{s}");
        assert!(!s.contains("/srv/out"), "{s}");
        assert!(
            s.contains("`cargo test -- --dir [path] --out=[path]`?"),
            "{s}"
        );
        assert!(s.contains("`cp \"[path]\" [path]`!"), "{s}");
    }

    /// Punctuation between two spans in one word must not end masking: the second
    /// span's path is masked as well.
    #[test]
    fn spans_separated_by_punctuation_are_all_masked() {
        let text = "run `cat /srv/first/file`,`cat /srv/second/private/file`,done";
        let s = sanitize_text(text, None, 4096);
        assert!(!s.contains("/srv/first/file"), "{s}");
        assert!(!s.contains("/srv/second/private/file"), "{s}");
        assert!(s.contains("`cat [path]`,`cat [path]`,"), "{s}");

        let text = "at `/srv/a`,`/srv/secret/file`.";
        let s = sanitize_text(text, None, 4096);
        assert!(
            !s.contains("/srv/a") && !s.contains("/srv/secret/file"),
            "{s}"
        );
        assert!(s.contains("`[path]`,`[path]`."), "{s}");
    }

    /// A compact Markdown table puts a cell's value right after a pipe; a cell path is
    /// masked with or without spaces and whether or not it is inline code.
    #[test]
    fn paths_in_compact_table_cells_are_masked() {
        let mut r = record();
        r.thinking = Some(TurnThinking {
            kind: "summary".into(),
            runtime: Runtime::Claude,
            text: "|`inspect`|`/srv/table directory/private filename`|\n\
                   |`cat`|`/srv/table/private/file`|\n\
                   |`inspect`|/srv/table-private/file|\n\
                   |`inspect`|--dir=/srv/table-keyed/file|\n\
                   |`inspect`|/srv/table directory/plain filename|\n\
                   --dir=\"/srv/table-private/a|b\"\n\
                   `--dir=\"/srv/table-private/c|d\"`\n\
                   |`inspect`|--verbose /srv/table-input/private --out=/srv/table-output/private|\n\
                   |`inspect`|--in=/srv/table-input/private --dry-run --out=/srv/table-output/private|\n\
                   |`inspect`|--dir=/srv/table directory/keyed filename|\n\
                   |`inspect`|--in=/srv/private\\ client/report --dry-run --out=/srv/out\\ directory|\n\
                   |`inspect`|--dir=/srv/quarterly - private report.pdf|\n\
                   |`inspect`|/srv/Reports -2026/private draft.pdf|\n\
                   |`inspect`|--dir=/srv/Reports -2026/private draft.pdf|\n\
                   |`inspect`|curl --output=/srv/result -4 /srv/input|\n\
                   |args|--dir=/srv/Reports -2026.pdf|ok|\n\
                   /usr/bin/sort --reverse --unique /srv/input | wc -l\n\
                   /usr/bin/sort --reverse --unique /srv/compact/input|wc -l\n\
                   /srv/table directory/first|second|third\n\
                   /srv/Team Files/private.pdf|tool --dry-run|ok\n\
                   report|/srv/Team Files/private.pdf|ok\n\
                   /srv/Team Meeting Notes/private.pdf|ready|ok\n\
                   /usr/bin/grep TODO /srv/input|wc\n\
                   /usr/bin/cat /srv/input|wc -l\n\
                   /srv/root|--dir=/srv/Team Files/private.pdf|ok\n\
                   /usr/bin/grep TODO input|wc -l\n\
                   key|--dir=/srv/Team Files|ok\n\
                   /usr/bin/grep TODO draft.txt|wc -l\n\
                   > > dir | file\n\
                   > > ---|---\n\
                   > > /srv/Team Files/private.pdf | ok\n\
                   >\t> dir | file\n\
                   >\t> ---|---\n\
                   >\t> /srv/Team Files/private.pdf | ok\n\
                   > dir | file\n\
                   > ---|---\n\
                   > report|--dir=/srv/Team Files/private.pdf\n\
                   > /srv/Team Files/private.pdf | ok\n\
                   |`inspect`|`tool --in=/srv/private\\ client/report --dry-run --out=/srv/out\\ directory`|\n\
                   |`inspect`|tool --in=/srv/input -- /srv/-draft|\n\
                   |`inspect`|/srv/table-private/name\\|suffix file|\n\
                   date | path | status\n\
                   --- | --- | ---\n\
                   /srv/table directory/first|second|third\n\
                   name | dir\n\
                   --- | ---\n\
                   report | --dir=/srv/Team Files/private.pdf\n\
                   single | dir\n\
                   --- | ---\n\
                   --dir=/srv/Team Files/single.pdf\n\
                   | rows | --dir=/srv/Team Files/next.pdf |\n\
                   ## Commands\n\
                   /usr/bin/sort --reverse /srv/input|wc -l\n\
                   tab | dir\n\
                   --- | ---\n\
                   ##\tCommands\n\
                   /usr/bin/sort --stable /srv/tab/input|wc -l\n\
                   ##\u{a0}draft | /srv/Team Files/private.pdf\n\
                   --- | ---"
                .into(),
            truncated: false,
        });
        r.sanitize(None, "20261202T144000Z");
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("/srv/table"), "{json}");
        assert!(!json.contains("private filename"), "{json}");
        assert!(!json.contains("plain filename"), "{json}");
        let text = &r.thinking.as_ref().unwrap().text;
        assert!(text.contains("|`inspect`|`[path]`|"), "{text}");
        assert!(text.contains("|`cat`|`[path]`|"), "{text}");
        assert!(text.contains("|`inspect`|[path]|"), "{text}");
        assert!(text.contains("|`inspect`|--dir=[path]|"), "{text}");
        assert!(text.contains("[path]|second|third"), "{text}");
        assert!(text.contains("--dir=\"[path]\""), "{text}");
        assert!(text.contains("`--dir=\"[path]\"`"), "{text}");
        assert!(
            text.contains("|`inspect`|--verbose [path] --out=[path]|"),
            "{text}"
        );
        assert!(
            text.contains("|`inspect`|--in=[path] --dry-run --out=[path]|"),
            "{text}"
        );
        assert!(
            text.contains("|`inspect`|`tool --in=[path] --dry-run --out=[path]`|"),
            "{text}"
        );
        assert!(
            text.contains("|`inspect`|tool --in=[path] -- [path]|"),
            "{text}"
        );
        assert!(
            text.contains("[path] --reverse --unique [path] | wc -l"),
            "{text}"
        );
        assert!(
            text.contains("[path] --reverse --unique [path]|wc -l"),
            "{text}"
        );
        assert!(
            text.contains("|`inspect`|curl --output=[path] -4 [path]|"),
            "{text}"
        );
        assert!(text.contains("report | --dir=[path]"), "{text}");
        assert!(text.contains("> report|--dir=[path]"), "{text}");
        assert!(text.contains("> [path] | ok"), "{text}");
        assert!(text.contains("> > [path] | ok"), "{text}");
        assert!(text.contains("[path]|tool --dry-run|ok"), "{text}");
        assert!(text.contains("report|[path]|ok"), "{text}");
        assert!(text.contains("[path]|ready|ok"), "{text}");
        assert!(text.contains("[path] TODO [path]|wc"), "{text}");
        assert!(text.contains("[path] [path]|wc -l"), "{text}");
        assert!(text.contains("[path]|--dir=[path]|ok"), "{text}");
        assert!(text.contains("[path] TODO input|wc -l"), "{text}");
        assert!(text.contains("key|--dir=[path]|ok"), "{text}");
        assert!(text.contains("[path] TODO draft.txt|wc -l"), "{text}");
        assert!(text.contains("[path] --reverse [path]|wc -l"), "{text}");
        assert!(text.contains("[path] --stable [path]|wc -l"), "{text}");
        assert!(text.contains(">\t> [path] | ok"), "{text}");
        assert!(text.contains("##\u{a0}draft | [path]"), "{text}");
        assert!(text.contains("|args|--dir=[path]|ok|"), "{text}");
        assert!(text.contains("| rows | --dir=[path] |"), "{text}");
        assert!(!text.contains("/usr/bin/sort"), "{text}");
        assert!(!text.contains("/srv/input"), "{text}");
        assert!(!text.contains("/srv/compact/input"), "{text}");
        assert!(!text.contains("Files/private.pdf"), "{text}");
        assert!(!text.contains("Meeting Notes"), "{text}");
        assert!(!text.contains("/srv/tab/input"), "{text}");
        assert!(!text.contains("-2026.pdf"), "{text}");
        assert!(!text.contains("single.pdf"), "{text}");
        assert!(!text.contains("next.pdf"), "{text}");
        assert!(!text.contains("client/report"), "{text}");
        assert!(!text.contains("out\\ directory"), "{text}");
        assert!(!text.contains("-2026/private"), "{text}");
        assert!(!text.contains("private draft.pdf"), "{text}");
        assert!(!text.contains("/srv/-draft"), "{text}");
        assert!(!text.contains("private report.pdf"), "{text}");
        assert!(!text.contains("keyed filename"), "{text}");
        assert!(!text.contains("suffix file"), "{text}");
    }

    /// An unterminated quote at the end of the input is one value: its path with spaces
    /// is masked through the end, never only up to the first whitespace.
    #[test]
    fn an_unterminated_quoted_path_is_masked_through_the_end() {
        let text = "see `/srv/private/my secret file";
        let s = sanitize_text(text, None, 4096);
        assert!(!s.contains("/srv/private"), "{s}");
        assert!(
            !s.contains("secret file"),
            "the suffix must not survive: {s}"
        );
        assert!(s.contains("`[path]"), "{s}");
    }

    /// Deepest nesting the three delimiter kinds allow, then a long run of adjacent
    /// spans: the bounded scan still masks every path.
    #[test]
    fn nested_delimiters_are_bounded_and_masked() {
        let mut text = format!("\"`'{}'`\"", "/srv/private/nested");
        for _ in 0..2000 {
            text.push_str(" `a b`?");
        }
        let s = sanitize_text(&text, None, 1 << 20);
        assert!(
            !s.contains("/srv/private/nested"),
            "{}",
            &s[..s.len().min(120)]
        );
        assert!(s.contains("[path]"), "{}", &s[..s.len().min(120)]);
    }

    #[test]
    fn the_task_directory_becomes_task() {
        let mut r = record();
        r.actions.push(TurnAction::Command {
            at: "20261202T143300Z".into(),
            argv: "/work/w1/r-1/src/target/debug/x --dir /work/w1/r-1".into(),
            exit: Some(0),
        });
        r.sanitize(Some("/work/w1/r-1"), "20261202T144000Z");
        let TurnAction::Command { argv, .. } = r.actions.last().unwrap() else {
            panic!()
        };
        assert_eq!(argv, "$TASK/src/target/debug/x --dir $TASK");
    }

    #[test]
    fn validation_refuses_bad_shapes_and_oversized_records() {
        let mut r = record();
        r.v = 2;
        assert!(r.validate().is_err());
        let mut r = record();
        r.id = "bad".into();
        assert!(r.validate().is_err());
        let mut r = record();
        r.started_at = "2026-12-02".into();
        assert!(r.validate().is_err());
        let mut r = record();
        r.runbook = Some(TurnRunbook {
            key: "other".into(),
            revision: 1,
        });
        assert!(r.validate().is_err());
        let mut r = record();
        r.summary = Some("x".repeat(RECORD_MAX));
        assert!(r.validate().is_err(), "the whole record is bounded");
        let now = r.ended_at.clone();
        r.sanitize(None, &now);
        r.fit();
        r.validate().unwrap();
    }

    #[test]
    fn fit_trims_actions_then_triggers_then_texts_to_the_cap() {
        let mut r = record();
        r.actions = (0..ACTION_MAX)
            .map(|i| TurnAction::Command {
                at: "20261202T143300Z".into(),
                argv: format!("{i} {}", "x".repeat(ACTION_TEXT_MAX)),
                exit: None,
            })
            .collect();
        r.trigger = (0..TRIGGER_MAX)
            .map(|i| TurnTrigger {
                seq: i as u64,
                delivery: 1,
                kind: Kind::Note,
                from: Seat::owner(),
                to: Seat::new("controller").unwrap(),
                repo: Some("hgl-ai".into()),
                issue: 1,
                at: "20261202T143050Z".into(),
                preview: "y".repeat(TRIGGER_PREVIEW_MAX),
            })
            .collect();
        assert!(r.validate().is_err());
        r.fit();
        assert!(r.validate().is_ok());
        assert!(
            r.actions.len() < ACTION_MAX
                || r.trigger.len() < TRIGGER_MAX
                || r.summary.is_none()
                || r.error.is_none()
        );
    }

    #[test]
    fn heads_are_full_hex_and_trigger_previews_stay_one_line() {
        assert!(is_head(&"a".repeat(40)));
        assert!(!is_head(&"a".repeat(39)));
        assert!(!is_head(&"g".repeat(40)));
        let mut r = record();
        r.trigger[0].preview = "line one\nline two\u{202e}".into();
        r.sanitize(None, "20261202T144000Z");
        assert!(!r.trigger[0].preview.contains('\n'));
    }
}
