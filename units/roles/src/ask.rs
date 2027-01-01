//! `hgl-ai ask`, `ask reply` and `ask withdraw`: the words of an implementor (hgl-ai#3860)
//! or of a control seat (hgl-ai#3867) to the owner. They go the way of `note send`, to the turn's endpoint, and the bridge
//! publishes them after the turn. One that it refuses there fails the whole turn, so all
//! that can be known is checked here, where the asker still sees the reason.
use crate::{
    job::Job,
    limits::{ASK_WORDS, Limits},
    note_send::{Outbox, TurnHandler, TurnSend},
    redact::redact,
    work::WorkRecord,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::command::{self, Done, MAX_REQUEST_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::BufRead};

pub const KIND: &str = "evt.roles.question";
/// Characters of a title at most (`evt.roles.question.v1`).
const TITLE_MAX: usize = 200;
/// Options of a question, at least and at most (hgl-ai#5351).
const OPTIONS_MIN: usize = 2;
const OPTIONS_MAX: usize = 4;
/// Bare `#N` tokens named in one refusal before `", ..."`.
const BARE_REF_SHOW: usize = 5;
/// Bytes for what the bridge puts around the message: its ids, time, sender and seat. The
/// longest of each come to less than half of it.
const ENVELOPE: usize = 4 << 10;

/// The body of one `evt.roles.question`, and its thread where the words name one.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Words {
    thread: Option<String>,
    body: Value,
}

impl Words {
    pub fn thread(&self) -> Option<&str> {
        self.thread.as_deref()
    }
}

pub async fn send_in_turn(
    env: &crate::Env,
    args: &[String],
    input: &mut dyn BufRead,
) -> Result<Done> {
    let turn = TurnSend::detect(env, "ask")?;
    let sent = turn.submit("ask", &parse(args, input)?).await?;
    let id = sent["id"].as_str().context("no thread in the answer")?;
    let mut text = format!("{id}\nIt goes out when this turn ends.");
    if sent["ready_dropped"] == true {
        text += "\nThe Ready that you asked for in this turn does not go out while the question \
                 is open. Send it again after the answer.";
    }
    Ok(Done::new(json!({"id":id}), text))
}

/// The flags of a reply that take no value.
const SWITCHES: [&str; 4] = ["--outcome", "--unknown", "--asks-back", "--thread-only"];
/// Those of `hgl-ai act` ([`crate::act`]).
const ACT_SWITCHES: [&str; 2] = ["--off", "--remove"];

/// The value of each flag, and the text of the one that may come from a file.
pub struct Flags<'a, 'i> {
    pairs: Vec<(&'a str, String)>,
    input: &'i mut dyn BufRead,
}

impl<'a, 'i> Flags<'a, 'i> {
    pub fn read(
        args: &'a [String],
        known: &[&str],
        many: &[&str],
        input: &'i mut dyn BufRead,
    ) -> Result<Self> {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let (name, value) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
                _ => (arg.as_str(), None),
            };
            ensure!(known.contains(&name), "unexpected argument {name:?}");
            ensure!(
                many.contains(&name) || pairs.iter().all(|(n, _)| *n != name),
                "{name} is given twice"
            );
            let switch = SWITCHES.contains(&name) || ACT_SWITCHES.contains(&name);
            let value = match (switch, value) {
                (true, None) => String::new(),
                (true, Some(_)) => bail!("{name} takes no value"),
                (_, Some(value)) => value,
                _ => {
                    let next = it.next();
                    let next = next.with_context(|| format!("{name} needs a value"))?;
                    // A forgotten value would take the flag after it for the text.
                    let flag = next.split_once('=').map_or(next.as_str(), |(flag, _)| flag);
                    ensure!(
                        !known.contains(&flag),
                        "{name} needs a value, and {flag} is the next flag. A text that begins \
                         so is given as {name}=TEXT"
                    );
                    next.clone()
                }
            };
            pairs.push((name, value));
        }
        Ok(Self { pairs, input })
    }

    pub fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.pairs
            .iter()
            .filter(move |(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.all(name).next().map(str::to_owned)
    }

    /// `name`, or the file that `file` names; `-` is the standard input.
    pub fn text(&mut self, name: &str, file: &str) -> Result<Option<String>> {
        match (self.get(name), self.get(file)) {
            (Some(_), Some(_)) => bail!("give one of {name} and {file}"),
            (None, Some(path)) if path == "-" => {
                command::read_bounded(&mut *self.input, "standard input", MAX_REQUEST_BYTES)
                    .map(Some)
            }
            (None, Some(path)) => {
                let read = std::fs::File::open(&path).with_context(|| format!("opening {path}"))?;
                command::read_bounded(read, &path, MAX_REQUEST_BYTES).map(Some)
            }
            (text, None) => Ok(text),
        }
    }
}

fn thread(args: &[String]) -> Result<(String, &[String])> {
    let (id, rest) = args.split_first().context("name the thread: q-XXXXXXXX")?;
    Ok((id.clone(), rest))
}

/// A record that a message rests on, as `TO` or `TO=TEXT`.
fn link(given: &str) -> Result<Value> {
    let (to, text) = given.split_once('=').unwrap_or((given, ""));
    let (to, text) = (to.trim(), text.trim());
    ensure!(!to.is_empty(), "--link {given:?}: expected TO or TO=TEXT");
    let mut link = json!({"to":to});
    if !text.is_empty() {
        link["text"] = json!(text);
    }
    Ok(link)
}

fn parse(args: &[String], input: &mut dyn BufRead) -> Result<Words> {
    match args.first().map(String::as_str) {
        Some("reply") => {
            let (id, rest) = thread(&args[1..])?;
            let known = [&["--body", "--body-file", "--link"][..], &SWITCHES].concat();
            let mut flags = Flags::read(rest, &known, &["--link"], input)?;
            let text = flags.text("--body", "--body-file")?;
            let text = text.context("give one of --body and --body-file")?;
            let mut body = json!({"type":"message","text":text});
            for switch in SWITCHES {
                if flags.get(switch).is_some() {
                    body[switch[2..].replace('-', "_")] = json!(true);
                }
            }
            let links: Vec<_> = flags.all("--link").map(link).collect::<Result<_>>()?;
            if !links.is_empty() {
                body["links"] = json!(links);
            }
            Ok(Words {
                thread: Some(id),
                body,
            })
        }
        Some("withdraw") => {
            let (id, rest) = thread(&args[1..])?;
            let flags = Flags::read(rest, &["--reason"], &[], input)?;
            let reason = flags.get("--reason").unwrap_or_default();
            Ok(Words {
                thread: Some(id),
                body: json!({"type":"withdraw","reason":reason}),
            })
        }
        _ => ask(args, input),
    }
}

fn ask(args: &[String], input: &mut dyn BufRead) -> Result<Words> {
    let known = [
        "--title",
        "--priority",
        "--question",
        "--issue",
        "--context",
        "--context-file",
        "--option",
        "--consequence",
        "--suggest",
        "--reason",
        "--example",
        "--example-file",
    ];
    let many = ["--option", "--consequence"];
    let mut flags = Flags::read(args, &known, &many, input)?;
    ensure!(
        flags.get("--context-file").as_deref() != Some("-")
            || flags.get("--example-file").as_deref() != Some("-"),
        "only one text can come from the standard input"
    );
    let mut body = json!({"type":"ask"});
    for (field, flag) in [
        ("title", "--title"),
        ("priority", "--priority"),
        ("question", "--question"),
    ] {
        body[field] = json!(flags.get(flag).with_context(|| format!("missing {flag}"))?);
    }
    let context = flags.text("--context", "--context-file")?;
    let example = flags.text("--example", "--example-file")?;
    for (field, value) in [
        ("issue", flags.get("--issue")),
        ("context", context),
        ("suggested", flags.get("--suggest")),
        ("reason", flags.get("--reason")),
        ("example", example),
    ] {
        if let Some(value) = value {
            body[field] = json!(value);
        }
    }
    let labelled = |flag: &str| -> Result<Vec<(String, String)>> {
        let split = |text: &str| {
            let (label, line) = text
                .split_once(':')
                .with_context(|| format!("{flag} {text:?}: expected LABEL:TEXT"))?;
            Ok((label.trim().to_owned(), line.trim().to_owned()))
        };
        flags.all(flag).map(split).collect()
    };
    let mut options: Vec<Value> = labelled("--option")?
        .into_iter()
        .map(|(label, line)| json!({"label":label,"line":line}))
        .collect();
    for (label, text) in labelled("--consequence")? {
        let of = options.iter_mut().find(|o| o["label"] == label);
        let of = of.with_context(|| format!("--consequence {label}: no such option"))?;
        ensure!(
            of.get("consequence").is_none(),
            "--consequence {label} is given twice"
        );
        of["consequence"] = json!(text);
    }
    if !options.is_empty() {
        body["options"] = json!(options);
    }
    Ok(Words { thread: None, body })
}

fn label(s: &str) -> bool {
    (1..=16).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_thread(id: &str, first: &str) -> bool {
    id.strip_prefix(first).is_some_and(|hex| {
        hex.len() == 8
            && hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

/// The prose fields of an `ask` that count toward its word limit.
fn ask_prose(body: &Value) -> Vec<&str> {
    let mut texts = Vec::new();
    for field in ["title", "context", "question", "reason", "example"] {
        if let Some(s) = body[field].as_str() {
            texts.push(s);
        }
    }
    if let Some(options) = body["options"].as_array() {
        for o in options {
            for field in ["line", "consequence"] {
                if let Some(s) = o[field].as_str() {
                    texts.push(s);
                }
            }
        }
    }
    texts
}

fn word_count(texts: &[&str]) -> usize {
    texts.iter().map(|s| s.split_whitespace().count()).sum()
}

/// Strip up to 3 leading ASCII spaces (CommonMark indentation for fences, headings and
/// list markers).
fn strip_indent(line: &str) -> Option<&str> {
    let spaces = line.as_bytes().iter().take_while(|&&b| b == b' ').count();
    (spaces <= 3).then(|| &line[spaces..])
}

/// Strip one CommonMark blockquote marker (`>` with up to 3 leading spaces and one optional
/// space after `>`), returning `(next_pos, next_col)`.
fn strip_quote_marker(line: &str, pos: usize, col: usize) -> Option<(usize, usize)> {
    let rest = &line[pos..];
    let spaces = rest.as_bytes().iter().take_while(|&&b| b == b' ').count();
    if spaces > 3 || rest.as_bytes().get(spaces) != Some(&b'>') {
        return None;
    }
    let after = pos + spaces + 1;
    let opt = usize::from(line.as_bytes().get(after) == Some(&b' '));
    Some((after + opt, col + spaces + 1 + opt))
}

/// Strip `indent` leading columns (spaces, or tabs advancing to 4-column stops), returning
/// `(next_pos, next_col)`.
fn strip_spaces(line: &str, pos: usize, col: usize, indent: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut i = pos;
    let mut c = col;
    let target = col + indent;
    while i < bytes.len() && c < target {
        match bytes[i] {
            b' ' => c += 1,
            b'\t' => c += 4 - (c % 4),
            _ => break,
        }
        i += 1;
    }
    (c >= target).then_some((i, c))
}

/// A Markdown code fence marker at the start of a line: its character (`` ` `` or `~`)
/// and run length (at least 3).
fn fence_start(line: &str) -> Option<(u8, usize)> {
    let trimmed = strip_indent(line)?;
    let bytes = trimmed.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < 3 {
        return None;
    }
    // Backtick code fences cannot hold backticks in their info string, so a single-line
    // inline span such as ```` ```#42``` ```` is scanned normally.
    if ch == b'`' && bytes[len..].contains(&b'`') {
        return None;
    }
    Some((ch, len))
}

fn fence_end(line: &str, ch: u8, open_len: usize) -> bool {
    let Some(trimmed) = strip_indent(line) else {
        return false;
    };
    let bytes = trimmed.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    len >= open_len && trimmed[len..].trim_matches([' ', '\t']).is_empty()
}

/// CommonMark ATX heading: up to 3 leading spaces, 1 to 6 `#`, then space, tab or EOL.
fn is_heading(line: &str) -> bool {
    let Some(rest) = strip_indent(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    (1..=6).contains(&hashes) && matches!(bytes.get(hashes), None | Some(b' ' | b'\t'))
}

/// CommonMark Setext heading underline: up to 3 leading spaces, one or more `=` or `-`,
/// then optional trailing spaces or tabs.
fn is_setext_underline(line: &str) -> bool {
    let Some(trimmed) = strip_indent(line) else {
        return false;
    };
    let bytes = trimmed.as_bytes();
    let Some(&ch) = bytes.first() else {
        return false;
    };
    if ch != b'=' && ch != b'-' {
        return false;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    trimmed[len..].trim_matches([' ', '\t']).is_empty()
}

/// For `line`, return `(ch, earliest, third)` where `line[earliest..]` consists solely of
/// `ch` (`*`, `-`, or `_`), spaces, and tabs, and `third` is the byte index of the third
/// `ch` from the end. Computed once per line in O(line.len()) so thematic-break checks at
/// any offset in `line` take O(1).
fn thematic_break_suffix(line: &str) -> Option<(u8, usize, usize)> {
    let bytes = line.as_bytes();
    let mut i = bytes.len();
    while i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
        i -= 1;
    }
    if i == 0 {
        return None;
    }
    let ch = bytes[i - 1];
    if !matches!(ch, b'*' | b'-' | b'_') {
        return None;
    }
    let mut count = 0usize;
    let mut third = None;
    while i > 0 {
        let b = bytes[i - 1];
        if b == ch {
            count += 1;
            if count == 3 {
                third = Some(i - 1);
            }
        } else if !matches!(b, b' ' | b'\t') {
            break;
        }
        i -= 1;
    }
    Some((ch, i, third?))
}

/// Whether `line[pos..]` is a CommonMark thematic break, in O(1) using `suffix`.
fn is_thematic_break_at(line: &str, pos: usize, suffix: Option<(u8, usize, usize)>) -> bool {
    let Some((ch, earliest, third)) = suffix else {
        return false;
    };
    let rest = &line[pos..];
    let spaces = rest.as_bytes().iter().take_while(|&&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let start = pos + spaces;
    start >= earliest && start <= third && line.as_bytes().get(start) == Some(&ch)
}

struct ListMarker {
    indent: usize,
    pos: usize,
    col: usize,
    code: bool,
}

/// If `line[pos..]` (at 0-based display column `col`) starts a CommonMark list item and
/// not a thematic break, return its indentation and content start.
fn strip_list_marker(
    line: &str,
    pos: usize,
    col: usize,
    suffix: Option<(u8, usize, usize)>,
) -> Option<ListMarker> {
    if is_thematic_break_at(line, pos, suffix) {
        return None;
    }
    let rest = &line[pos..];
    let bytes = rest.as_bytes();
    let spaces = bytes.iter().take_while(|&&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let after_marker = match bytes.get(spaces) {
        Some(b'-' | b'*' | b'+') => spaces + 1,
        Some(b) if b.is_ascii_digit() => {
            let digits = bytes[spaces..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits > 9 || !matches!(bytes.get(spaces + digits), Some(b'.' | b')')) {
                return None;
            }
            spaces + digits + 1
        }
        _ => return None,
    };
    let marker_col = col + after_marker;
    let tail = &bytes[after_marker..];
    let mut pad_bytes = 0usize;
    let mut pad_cols = 0usize;
    while pad_bytes < tail.len() {
        match tail[pad_bytes] {
            b' ' => pad_cols += 1,
            b'\t' => pad_cols += 4 - ((marker_col + pad_cols) % 4),
            _ => break,
        }
        pad_bytes += 1;
    }
    if pad_bytes == tail.len() {
        return Some(ListMarker {
            indent: after_marker + 1,
            pos: line.len(),
            col: marker_col + pad_cols,
            code: false,
        });
    }
    if pad_cols == 0 {
        return None;
    }
    let code = pad_cols > 4;
    let indent = if code {
        after_marker + 1
    } else {
        after_marker + pad_cols
    };
    Some(ListMarker {
        indent,
        pos: pos + after_marker + pad_bytes,
        col: marker_col + pad_cols,
        code,
    })
}

fn is_block_starter(
    line: &str,
    pos: usize,
    col: usize,
    suffix: Option<(u8, usize, usize)>,
) -> bool {
    let rest = &line[pos..];
    is_setext_underline(rest)
        || is_thematic_break_at(line, pos, suffix)
        || is_heading(rest)
        || fence_start(rest).is_some()
        || strip_list_marker(line, pos, col, suffix).is_some()
        || strip_quote_marker(line, pos, col).is_some()
}

fn is_repo_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// Whether `bytes[..hash]` ends with a repository token (`lines::REPO`), including trailing
/// hyphens or underscores, while leaving punctuation (`_#42_`, `-#42`) and ranges
/// (`#10-#12`) as bare references.
fn qualified_repo(bytes: &[u8], hash: usize) -> bool {
    let mut start = hash;
    while start > 0 && is_repo_byte(bytes[start - 1]) {
        start -= 1;
    }
    let token = &bytes[start..hash];
    if token.is_empty() || token.len() > 100 || token[0] == b'.' {
        return false;
    }
    if !token.iter().any(u8::is_ascii_alphanumeric) {
        return false;
    }
    start == 0 || bytes[start - 1] != b'#'
}

/// Whether `bytes[pos]` (an apostrophe inside a single-quoted URL) closes the surrounding
/// quote rather than sitting inside a path such as `o'neil/#42`.
fn closes_single_quote(bytes: &[u8], pos: usize) -> bool {
    let Some(&b) = bytes.get(pos + 1) else {
        return true;
    };
    b.is_ascii_whitespace() || b"#()[]<>,.;:!?\"`".contains(&b)
}

/// If `line[start..]` begins with `http://` or `https://` (not glued to an ASCII
/// alphanumeric before it), return the byte offset where the URL ends.
fn url_end(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    let rest = &bytes[start..];
    let scheme = if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        return None;
    };
    let single_quoted = start > 0 && bytes[start - 1] == b'\'';
    let mut end = start + scheme;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_whitespace()
            || matches!(b, b'<' | b'>' | b'"' | b'`')
            || (single_quoted && b == b'\'' && closes_single_quote(bytes, end))
        {
            break;
        }
        if !b.is_ascii() && line[end..].chars().next().is_some_and(char::is_whitespace) {
            break;
        }
        if b == b'(' {
            parens += 1;
        } else if b == b')' {
            if parens == 0 {
                break;
            }
            parens -= 1;
        } else if b == b'[' {
            brackets += 1;
        } else if b == b']' {
            if brackets == 0 {
                break;
            }
            brackets -= 1;
        }
        if b.is_ascii() {
            end += 1;
        } else {
            end += line[end..].chars().next().map_or(1, char::len_utf8);
        }
    }
    Some(end)
}

fn scan_line_bare_refs(line: &str, found: &mut Vec<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && found.len() <= BARE_REF_SHOW {
        if let Some(end) = url_end(line, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'#' {
            let next = i + 1;
            let starts = bytes.get(next).is_some_and(|b| matches!(b, b'1'..=b'9'));
            if starts && !qualified_repo(bytes, i) {
                let mut end = next;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
                    let token = &line[i..end];
                    if !found.iter().any(|seen| seen == token) {
                        found.push(token.to_owned());
                    }
                    i = end;
                    continue;
                }
            }
        }
        if bytes[i].is_ascii() {
            i += 1;
        } else {
            i += line[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
}

fn flush_para(para: &mut Vec<&str>, found: &mut Vec<String>) {
    for line in para.drain(..) {
        if found.len() > BARE_REF_SHOW {
            break;
        }
        scan_line_bare_refs(line, found);
    }
}

#[derive(Clone, Copy)]
enum Container {
    Quote,
    List(usize),
}

fn truncate_containers(containers: &mut Vec<Container>, quotes: &mut Vec<usize>, len: usize) {
    containers.truncate(len);
    while quotes.last().is_some_and(|&q| q >= len) {
        quotes.pop();
    }
}

fn collect_bare_refs(text: &str, found: &mut Vec<String>) {
    let mut containers: Vec<Container> = Vec::new();
    let mut quotes: Vec<usize> = Vec::new();
    let mut fence: Option<(usize, u8, usize)> = None;
    let mut para: Vec<&str> = Vec::new();
    for line in text.lines() {
        if found.len() > BARE_REF_SHOW {
            return;
        }
        let content_end = line.trim_end().len();
        let suffix = thematic_break_suffix(line);
        let mut pos = 0usize;
        let mut col = 0usize;
        let mut matched = 0usize;
        let mut quote_cursor = 0usize;
        while matched < containers.len() {
            if pos >= content_end {
                matched = quotes
                    .get(quote_cursor)
                    .copied()
                    .unwrap_or(containers.len());
                break;
            }
            match containers[matched] {
                Container::Quote => {
                    let Some((np, nc)) = strip_quote_marker(line, pos, col) else {
                        break;
                    };
                    pos = np;
                    col = nc;
                    quote_cursor += 1;
                }
                Container::List(indent) => {
                    let Some((np, nc)) = strip_spaces(line, pos, col, indent) else {
                        break;
                    };
                    pos = np;
                    col = nc;
                }
            }
            matched += 1;
        }
        if let Some((fdepth, ch, len)) = fence {
            if matched >= fdepth {
                if matched == fdepth && fence_end(&line[pos..], ch, len) {
                    fence = None;
                    truncate_containers(&mut containers, &mut quotes, matched);
                }
                continue;
            }
            fence = None;
        }
        if pos >= content_end {
            flush_para(&mut para, found);
            truncate_containers(&mut containers, &mut quotes, matched);
            continue;
        }
        if matched < containers.len() {
            if !para.is_empty() && !is_block_starter(line, pos, col, suffix) {
                para.push(&line[pos..]);
                continue;
            }
            flush_para(&mut para, found);
            truncate_containers(&mut containers, &mut quotes, matched);
        }
        if !para.is_empty() && is_setext_underline(&line[pos..]) {
            para.clear();
            continue;
        }
        let mut indented_code = false;
        loop {
            if let Some((np, nc)) = strip_quote_marker(line, pos, col) {
                flush_para(&mut para, found);
                quotes.push(containers.len());
                containers.push(Container::Quote);
                pos = np;
                col = nc;
                continue;
            }
            if let Some(m) = strip_list_marker(line, pos, col, suffix) {
                flush_para(&mut para, found);
                containers.push(Container::List(m.indent));
                pos = m.pos;
                col = m.col;
                if m.code {
                    indented_code = true;
                    break;
                }
                continue;
            }
            break;
        }
        if pos >= content_end {
            continue;
        }
        let rest = &line[pos..];
        if indented_code {
            scan_line_bare_refs(rest, found);
            continue;
        }
        if let Some((ch, len)) = fence_start(rest) {
            flush_para(&mut para, found);
            fence = Some((containers.len(), ch, len));
            continue;
        }
        if is_heading(rest) || is_thematic_break_at(line, pos, suffix) {
            flush_para(&mut para, found);
            continue;
        }
        if para.is_empty() && strip_indent(rest).is_none() {
            scan_line_bare_refs(rest, found);
            continue;
        }
        para.push(rest);
    }
    flush_para(&mut para, found);
}

/// Refuse bare `#N` references in owner-facing text (hgl-ai#5351).
fn check_bare_refs(texts: &[&str]) -> Result<()> {
    let mut found = Vec::new();
    for text in texts {
        collect_bare_refs(text, &mut found);
        if found.len() > BARE_REF_SHOW {
            break;
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    if found.len() == 1 {
        let one = &found[0];
        bail!("bare issue reference {one}: qualify it as repo{one}");
    }
    let shown = found[..found.len().min(BARE_REF_SHOW)].join(", ");
    let more = if found.len() > BARE_REF_SHOW {
        ", ..."
    } else {
        ""
    };
    bail!("bare issue references {shown}{more}: qualify each as repo#N");
}

/// What the contract, the bridge and the owner unit ask of a question.
fn check_ask(body: &Value, max_words: usize) -> Result<()> {
    let text = |field: &str| body[field].as_str().unwrap_or_default();
    let title = text("title");
    ensure!(
        !title.trim().is_empty() && title.chars().count() <= TITLE_MAX && !title.contains('\n'),
        "a title is one line of at most {TITLE_MAX} characters"
    );
    ensure!(
        matches!(text("priority"), "p1" | "p2" | "p3"),
        "--priority is p1, p2 or p3"
    );
    ensure!(!text("question").trim().is_empty(), "an empty question");
    let options = body["options"].as_array().map_or(&[][..], Vec::as_slice);
    ensure!(
        (OPTIONS_MIN..=OPTIONS_MAX).contains(&options.len()),
        "a question takes {OPTIONS_MIN} to {OPTIONS_MAX} options (--option LABEL:TEXT); got {}",
        options.len()
    );
    let non_empty = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let mut seen = BTreeSet::new();
    for o in options {
        let name = o["label"].as_str().unwrap_or_default();
        ensure!(
            label(name),
            "option label {name:?}: use [A-Za-z0-9_-], at most 16"
        );
        ensure!(seen.insert(name), "option {name} is given twice");
        ensure!(non_empty(&o["line"]), "option {name}: empty line");
        ensure!(
            o["consequence"].is_null() || non_empty(&o["consequence"]),
            "--consequence {name} is empty"
        );
    }
    let suggested = body["suggested"]
        .as_str()
        .context("give --suggest LABEL to recommend one of the options")?;
    ensure!(
        seen.contains(suggested),
        "--suggest {suggested}: no such option"
    );
    ensure!(
        body["example"].is_null() || non_empty(&body["example"]),
        "an empty example"
    );
    let prose = ask_prose(body);
    let words = word_count(&prose);
    ensure!(
        words <= max_words,
        "question is {words} words, over the limit of {max_words}: shorten it and put long \
         detail on the issue"
    );
    let mut refs = prose;
    if let Some(issue) = body["issue"].as_str() {
        refs.push(issue);
    }
    check_bare_refs(&refs)?;
    Ok(())
}

/// What the bridge and the owner unit ask of a reply.
fn check_reply(body: &Value) -> Result<()> {
    let text = body["text"].as_str().unwrap_or_default();
    ensure!(!text.trim().is_empty(), "an empty message");
    let mut texts = vec![text];
    if let Some(links) = body["links"].as_array() {
        for link in links {
            for field in ["to", "text"] {
                if let Some(s) = link[field].as_str() {
                    texts.push(s);
                }
            }
        }
    }
    check_bare_refs(&texts)
}

/// Every text of `body`, masked, and every name in it.
pub fn masked(body: &mut Value) {
    match body {
        Value::String(s) => *s = redact(s),
        Value::Array(a) => a.iter_mut().for_each(masked),
        Value::Object(m) => {
            let all = std::mem::take(m).into_iter();
            *m = all
                .map(|(name, mut value)| {
                    masked(&mut value);
                    (redact(&name), value)
                })
                .collect();
        }
        _ => {}
    }
}

/// The bridge refuses an event that is over the limit with its envelope.
pub fn check_size(message: &Value) -> Result<()> {
    const MOST: usize = MAX_REQUEST_BYTES - ENVELOPE;
    let bytes = message.to_string().len();
    ensure!(
        bytes <= MOST,
        "{bytes} bytes with its masks, over the limit of {MOST}: shorten it"
    );
    Ok(())
}

/// Whether `message` has words to the owner.
pub fn is_words(message: &Value) -> bool {
    message["kind"] == KIND
}

/// The thread's words of this turn, by their type.
fn said(out: &Outbox, thread: &str, kind: &str) -> bool {
    out.messages
        .iter()
        .any(|m| m["kind"] == KIND && m["about"]["ask"] == *thread && m["body"]["type"] == kind)
}

/// Whether `messages` reply to the owner in `thread`, and with an `outcome` where that is
/// asked for.
pub fn replied(messages: &[Value], thread: &str, outcome: bool) -> bool {
    messages.iter().any(|m| {
        is_words(m)
            && m["about"]["ask"] == *thread
            && m["body"]["type"] == "message"
            && (!outcome || m["body"]["outcome"] == true)
    })
}

/// Whether `id` is a question's.
pub fn names_question(id: &str) -> bool {
    is_thread(id, "q-")
}

/// Whether `id` is a thread's: a question's, or a conversation's that the owner began.
pub fn names_thread(id: &str) -> bool {
    is_thread(id, "q-") || is_thread(id, "c-")
}

/// Whether `thread` is a question of this seat that still waits for the owner. Without a
/// round end a control seat has no handoff, which lists them, so its word counts for an
/// earlier one. The owner unit takes a withdrawal from the seat that asked alone.
fn is_open(job: &Job, out: &Outbox, thread: &str) -> bool {
    let answered = job.items().iter().any(|i| {
        let env = &i.note["env"];
        env["kind"] == "note.answer" && env["sender"] == "owner" && env["about"]["ask"] == *thread
    });
    let unlisted = job.control() && job.handoff.is_none();
    let waits = (unlisted || job.asked().iter().any(|id| id == thread)) && !answered;
    (waits || said(out, thread, "ask")) && !said(out, thread, "withdraw")
}

/// Whether `issue`, as `--issue` has it, is this worker's task or its pull request, matched
/// as the lander does. Text that names no issue counts as the task's.
fn own(job: &Job, pr: Option<u64>, issue: &str) -> bool {
    let named = issue.rsplit_once('#').and_then(|(repo, n)| {
        let repo = repo.rsplit('/').next().filter(|r| !r.is_empty())?;
        Some((repo, n.parse::<u64>().ok()?))
    });
    named.is_none_or(|(repo, n)| {
        repo.eq_ignore_ascii_case(job.repo()) && (n == job.issue() || Some(n) == pr)
    })
}

/// The questions on this worker's own task that wait for the owner. No Ready is made and no
/// Ready build is asked for while there is one (hgl-ai#4504).
pub fn waiting(job: &Job, out: &Outbox, kept: &WorkRecord) -> Vec<String> {
    let pr = job.pr().or(kept.pr);
    let earlier = job.asked().into_iter().filter_map(|id| {
        let id = id.as_str().filter(|id| is_thread(id, "q-"))?.to_owned();
        let issue = kept.elsewhere.get(&id);
        issue.is_none_or(|i| own(job, pr, i)).then_some(id)
    });
    let now = asks(out).filter(|(_, issue)| own(job, pr, issue));
    let now = now.map(|(id, _)| id.to_owned());
    let ids: BTreeSet<_> = earlier.chain(now).collect();
    ids.into_iter().filter(|id| is_open(job, out, id)).collect()
}

/// The questions asked in this turn, each with its issue.
fn asks(out: &Outbox) -> impl Iterator<Item = (&str, &str)> {
    let asked = |m: &&Value| m["kind"] == KIND && m["body"]["type"] == "ask";
    out.messages.iter().filter(asked).filter_map(|m| {
        let issue = m["body"]["issue"].as_str()?;
        Some((m["about"]["ask"].as_str()?, issue))
    })
}

/// Keep the issue of each question of this turn that is not of the task: a later turn has
/// its id alone.
pub fn keep(job: &Job, out: &Outbox, kept: &mut WorkRecord) {
    let pr = job.pr().or(kept.pr);
    let other = asks(out).filter(|(_, issue)| !own(job, pr, issue));
    let other = other.map(|(id, issue)| (id.to_owned(), issue.to_owned()));
    kept.elsewhere.extend(other);
}

/// Why no Ready goes out while `ids` are open.
pub fn refusal(ids: &[String]) -> String {
    let named = ids.join(", ");
    format!(
        "Ready refused: this task waits for the owner's answer to {named}. End the turn: the \
         answer starts a later one, which can send the Ready. A question that was closed without \
         an answer starts none. If it was closed, or no longer needs an answer, withdraw it with \
         `hgl-ai ask withdraw ID --reason TEXT` and send the Ready again"
    )
}

impl TurnHandler<'_> {
    /// `gone` ends when the command that asked does: what it no longer waits for is not sent.
    pub async fn ask(
        &self,
        mut words: Words,
        gone: impl Future<Output = ()>,
    ) -> Result<Value, String> {
        let j = self.job;
        crate::links::name_event(j, &mut words.body);
        // Before the checks: a mask can be longer than what it hides, and they are of what
        // goes out (hgl-ai#3574).
        masked(&mut words.body);
        if j.deputy() {
            let may = || {
                let out = self.out.borrow();
                let why = crate::deputy::refusal(j, &out, words.thread(), &words.body);
                why.map_or(Ok(()), Err)
            };
            may()?;
            tokio::select! {
                // A check with nothing to fetch is over at once, and must not win from it.
                biased;
                () = gone => return Err("the command that asked is gone".into()),
                checked = crate::links::check(
                    j,
                    &self.trees.git.stop,
                    words.thread(),
                    &words.body,
                ) => checked?,
            }
            // Another message can have been taken while the links were looked up.
            may()?;
        }
        self.to_owner(words).map_err(|e| e.to_string())
    }

    fn to_owner(&self, words: Words) -> Result<Value> {
        let j = self.job;
        if let Some(why) = j.silent() {
            anyhow::bail!(why);
        }
        ensure!(j.triage.is_none(), crate::triage::COUNT_ALONE);
        ensure!(!j.test_writer(), crate::test_writer::NO_QUESTION);
        ensure!(
            j.review.is_none() || j.control(),
            "a review cannot ask the owner: its turn never gets the answer. Say it in your \
             verdict"
        );
        ensure!(!j.debugs(), crate::debug::REPORT_ALONE);
        let Words { thread, mut body } = words;
        if j.deputy() {
            crate::deputy::stamp(j, &mut body);
        }
        let mut out = self.out.borrow_mut();
        let kind = body["type"].as_str().unwrap_or_default().to_owned();
        let id = match (kind.as_str(), thread) {
            ("ask", None) => {
                let max_words = Limits::read(self.env).count(&ASK_WORDS);
                let max_words = usize::try_from(max_words).unwrap_or(usize::MAX);
                check_ask(&body, max_words)?;
                if body["issue"].is_null() && !j.taskless() {
                    body["issue"] = json!(format!("{}#{}", j.repo(), j.issue()));
                }
                format!("q-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
            }
            ("message" | "withdraw", Some(id)) => {
                ensure!(
                    is_thread(&id, "q-") || (kind == "message" && is_thread(&id, "c-")),
                    "thread {id}: a question has an id like q-0123abcd. A conversation has one \
                     like c-0123abcd, and takes a reply alone"
                );
                if kind == "withdraw" {
                    ensure!(
                        is_open(j, &out, &id),
                        "{id} is no open question of this seat"
                    );
                } else {
                    check_reply(&body)?;
                }
                id
            }
            _ => bail!("no words for the owner"),
        };
        let mut about = j.task();
        about["ask"] = json!(id);
        let message = json!({"kind":KIND,"body":body,"about":about});
        check_size(&message)?;
        out.messages.push(message);
        let mut sent = json!({"id":id});
        if out.ready.is_some() && !waiting(j, &out, self.kept).is_empty() {
            out.ready = None;
            sent["ready_dropped"] = json!(true);
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Result<Words> {
        let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
        parse(&args, &mut "from the input".as_bytes())
    }

    const ASK: [&str; 6] = [
        "--title",
        "Drain wording",
        "--priority",
        "p2",
        "--question",
        "Keep it?",
    ];

    const VALID: [&str; 6] = [
        "--option",
        "a:Keep it",
        "--option",
        "b:Change it",
        "--suggest",
        "a",
    ];

    fn default_words() -> usize {
        usize::try_from(Limits::default().count(&ASK_WORDS)).unwrap()
    }

    fn asked(more: &[&str]) -> Result<Value> {
        let body = words(&[&ASK, more].concat())?.body;
        check_ask(&body, default_words())?;
        Ok(body)
    }

    #[test]
    fn a_question_has_what_its_flags_say() {
        let body = asked(&[
            "--option",
            "a: Keep it",
            "--option=b:Change it: all",
            "--consequence",
            "b:One wording.",
            "--suggest",
            "b",
            "--reason",
            "It is shorter.",
            "--example-file",
            "-",
        ]);
        assert_eq!(
            body.unwrap(),
            json!({"type":"ask","title":"Drain wording","priority":"p2","question":"Keep it?",
                "options":[{"label":"a","line":"Keep it"},
                    {"label":"b","line":"Change it: all","consequence":"One wording."}],
                "suggested":"b","reason":"It is shorter.","example":"from the input"})
        );
        assert!(asked(&VALID).is_ok());
        let reply = words(&["reply", "q-0123abcd", "--outcome", "--body-file", "-"]).unwrap();
        assert_eq!(reply.thread.as_deref(), Some("q-0123abcd"));
        assert_eq!(
            reply.body,
            json!({"type":"message","text":"from the input","outcome":true})
        );
    }

    #[test]
    fn a_reply_carries_its_links_and_what_stands_in_their_place() {
        let reply = |more: &[&str]| {
            let args = [&["reply", "c-39470001", "--body", "Nothing broke."], more].concat();
            words(&args).map(|w| w.body)
        };
        let body = reply(&[
            "--link",
            "demo#12=The plan = B",
            "--link=doc.state.task.demo.12",
            "--thread-only",
        ]);
        assert_eq!(
            body.unwrap(),
            json!({"type":"message","text":"Nothing broke.","thread_only":true,
                "links":[{"to":"demo#12","text":"The plan = B"},{"to":"doc.state.task.demo.12"}]})
        );
        let body = reply(&["--unknown", "--asks-back"]).unwrap();
        assert!(body["unknown"] == true && body["asks_back"] == true);
        assert!(body.get("links").is_none() && body.get("outcome").is_none());
        for (more, why) in [
            (&["--link", "=The plan"][..], "expected TO or TO=TEXT"),
            (&["--link"], "needs a value"),
            (&["--unknown=yes"], "takes no value"),
            (&["--unknown", "--unknown"], "given twice"),
            (&["--note", "note-1"], "unexpected argument"),
        ] {
            let e = reply(more).unwrap_err().to_string();
            assert!(e.contains(why), "{more:?}: {e}");
        }
    }

    /// A message of the deputy that the endpoint got, in a thread that has `link`.
    async fn said(link: &str, gone: impl Future<Output = ()>) -> (Result<Value, String>, usize) {
        let mut v = crate::job::example("deputy-answers");
        v["owner_thread"]["record"]["messages"][0]["links"] = json!([{"to":link}]);
        let j = Job::parse(&v).unwrap();
        j.reads.begin(&j);
        let dir = tempfile::tempdir().unwrap();
        let trees = crate::Trees::new(dir.path().to_owned(), crate::Git::default());
        let kept = WorkRecord::default();
        let env = crate::Env::new();
        let handler = TurnHandler {
            env: &env,
            job: &j,
            trees: &trees,
            dir: dir.path(),
            start: None,
            scope: None,
            tests: None,
            debug: None,
            kept: &kept,
            out: Default::default(),
        };
        let words = Words {
            thread: Some("c-39470001".into()),
            body: json!({"type":"message","text":"Yes.","links":[{"to":link}]}),
        };
        let sent = handler.ask(words, gone).await;
        (sent, handler.out.into_inner().messages.len())
    }

    #[tokio::test]
    async fn a_message_whose_command_is_gone_is_not_sent() {
        let (sent, queued) = said("demo#12", std::future::pending()).await;
        assert!(sent.is_ok() && queued == 1, "{sent:?}");
        // The check is ready at once too.
        let (sent, queued) = said("demo#12", std::future::ready(())).await;
        assert!(sent.unwrap_err().contains("is gone") && queued == 0);
    }

    #[tokio::test]
    async fn a_link_is_checked_as_it_goes_out() {
        let link = ["https://other.invalid/", "home", "/a/page"].concat();
        let (sent, queued) = said(&link, std::future::pending()).await;
        let why = sent.unwrap_err();
        assert!(why.contains("[redacted]") && queued == 0, "{why}");
    }

    /// The mask is longer than the short value that it hides (hgl-ai#3574).
    #[test]
    fn a_question_is_checked_as_it_goes_out() {
        let mut body = asked(&VALID).unwrap();
        body["title"] = json!(format!("{} token=a", "t".repeat(191)));
        assert!(check_ask(&body, default_words()).is_ok());
        masked(&mut body);
        let why = check_ask(&body, default_words()).unwrap_err().to_string();
        assert!(why.contains("at most 200 characters"), "{why}");

        let message = |bytes: usize| json!({"kind":KIND,"body":{"text":"x".repeat(bytes)}});
        let around = message(0).to_string().len();
        let most = MAX_REQUEST_BYTES - ENVELOPE - around;
        assert!(check_size(&message(most)).is_ok());
        assert!(check_size(&message(most + 1)).is_err());
    }

    #[test]
    fn a_question_is_of_the_task_its_pull_request_or_another_issue() {
        // Task demo#12 with pull request 40.
        let job = Job::parse(&crate::job::example("assign")).unwrap();
        assert_eq!((job.repo(), job.issue()), ("demo", 12));
        for (issue, holds) in [
            ("demo#12", true),
            ("DEMO#12", true),
            ("team/demo#12", true),
            ("demo#40", true),
            ("demo#7", false),
            ("other#12", false),
            // No issue is named, so nothing says that it is of another one.
            ("#7", true),
            ("another topic", true),
        ] {
            assert_eq!(own(&job, Some(40), issue), holds, "{issue}");
        }
        assert!(!own(&job, None, "demo#40"));
    }

    #[test]
    fn a_refused_ready_names_the_way_past_a_question_that_was_closed() {
        let why = refusal(&["q-0123abcd".into()]);
        for part in ["q-0123abcd", "closed without an answer", "ask withdraw ID"] {
            assert!(why.contains(part), "{part}: {why}");
        }
    }

    #[test]
    fn a_question_that_the_owner_unit_would_refuse_is_refused_here() {
        let two = ["--option", "a:x", "--option", "b:y"];
        for (more, why) in [
            (&["--suggest", "z"][..], "no such option"),
            (&["--consequence", "z:then"], "no such option"),
            (&["--consequence", "a:1", "--consequence", "a:2"], "twice"),
            (&["--consequence", "a:"], "is empty"),
            (&["--option", "a:again"], "a is given twice"),
            (&["--option", "a b:line"], "option label"),
            (&["--option", "c:"], "empty line"),
            (&["--option", "c"], "expected LABEL:TEXT"),
            (&["--reason", "why"], "give --suggest"),
            (&["--suggest", "a", "--example", ""], "empty example"),
            (&["--title", "again"], "--title is given twice"),
            (&["--context", "x", "--context-file", "y"], "give one of"),
            (&["--context-file", "-", "--example-file", "-"], "only one"),
            (&["--from", "seat-b"], "unexpected argument"),
            (&["--suggest"], "needs a value"),
            (
                &["--context", "--reason", "why"],
                "--reason is the next flag",
            ),
        ] {
            let e = asked(&[&two, more].concat()).unwrap_err().to_string();
            assert!(e.contains(why), "{more:?}: {e}");
        }
        for (field, value) in [
            ("title", "two\nlines"),
            ("title", " "),
            ("priority", "p0"),
            ("question", " "),
        ] {
            let mut body = asked(&VALID).unwrap();
            body[field] = json!(value);
            assert!(
                check_ask(&body, default_words()).is_err(),
                "{field} {value:?}"
            );
        }
        assert!(words(&["reply", "q-0123abcd"]).is_err());
        assert!(words(&["reply"]).is_err() && words(&["withdraw"]).is_err());
    }

    #[test]
    fn a_question_requires_two_to_four_options_and_a_suggestion() {
        for (more, why) in [
            (&[][..], "2 to 4 options"),
            (&["--option", "a:Only", "--suggest", "a"], "2 to 4 options"),
            (
                &[
                    "--option",
                    "a:One",
                    "--option",
                    "b:Two",
                    "--option",
                    "c:Three",
                    "--option",
                    "d:Four",
                    "--option",
                    "e:Five",
                    "--suggest",
                    "a",
                ],
                "2 to 4 options",
            ),
            (
                &["--option", "a:One", "--option", "b:Two"],
                "give --suggest",
            ),
        ] {
            let e = asked(more).unwrap_err().to_string();
            assert!(e.contains(why), "{more:?}: {e}");
        }
        for count in 2..=4 {
            let mut args = Vec::new();
            for n in 0..count {
                let label = char::from(b'a' + n);
                args.push("--option".to_owned());
                args.push(format!("{label}:Choice {label}"));
            }
            args.push("--suggest".to_owned());
            args.push("a".to_owned());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            assert!(asked(&refs).is_ok(), "count {count}");
        }
    }

    #[test]
    fn a_question_obeys_the_word_limit() {
        assert_eq!(default_words(), 150);
        // `ASK` + `VALID` hold 8 words ("Drain wording", "Keep it?", "Keep it", "Change it").
        let base = asked(&VALID).unwrap();
        assert_eq!(word_count(&ask_prose(&base)), 8);

        let exact = ["word"; 142].join(" ");
        let args = [&VALID[..], &["--context", &exact]].concat();
        assert!(asked(&args).is_ok());

        let over = ["word"; 143].join(" ");
        let args = [&VALID[..], &["--context", &over]].concat();
        let why = asked(&args).unwrap_err().to_string();
        assert!(
            why.contains("151 words") && why.contains("limit of 150"),
            "{why}"
        );

        // Long text in `--question` or `--reason` counts too, and a custom limit applies.
        let mut custom = asked(&VALID).unwrap();
        custom["question"] = json!("one two three four five");
        assert_eq!(word_count(&ask_prose(&custom)), 11);
        assert!(check_ask(&custom, 11).is_ok());
        let why = check_ask(&custom, 10).unwrap_err().to_string();
        assert!(
            why.contains("11 words") && why.contains("limit of 10"),
            "{why}"
        );
    }

    #[test]
    fn bare_issue_references_are_refused_in_ask_and_reply() {
        for (more, token) in [
            (&["--context", "See #42 for details."][..], "#42"),
            (&["--context", "#42 starts the line."], "#42"),
            (&["--context", "Tracked in (#77) and `_#88_`."], "#77"),
            (&["--context", "Range #10-#12."], "#10"),
            (&["--context", "Inline ```#55``` is not a fence."], "#55"),
            (
                &[
                    "--context",
                    "See [#66](https://forge.invalid/demo/issues/66).",
                ],
                "#66",
            ),
            (&["--context", "####### #91 is seven hashes."], "#91"),
            (&["--reason", "Matches #19."], "#19"),
            (&["--example", "See #23."], "#23"),
            (&["--issue", "#7"], "#7"),
            (&["--consequence", "a:Breaks #31."], "#31"),
        ] {
            let e = asked(&[&VALID[..], more].concat()).unwrap_err().to_string();
            assert!(e.contains(token), "{more:?}: {e}");
        }

        // Bare reference in title, question, option line, and reply text/links.
        for (field, value, token) in [
            ("title", "Fix #14", "#14"),
            ("question", "Keep #15?", "#15"),
        ] {
            let mut body = asked(&VALID).unwrap();
            body[field] = json!(value);
            let why = check_ask(&body, default_words()).unwrap_err().to_string();
            assert!(why.contains(token), "{field}: {why}");
        }
        let mut body = asked(&VALID).unwrap();
        body["options"][0]["line"] = json!("Keep #16");
        let why = check_ask(&body, default_words()).unwrap_err().to_string();
        assert!(why.contains("#16"), "{why}");

        let reply = json!({"type":"message","text":"Done for #42 and #99."});
        let why = check_reply(&reply).unwrap_err().to_string();
        assert!(why.contains("#42") && why.contains("#99"), "{why}");
        let link_reply = json!({"type":"message","text":"Done.",
            "links":[{"to":"demo#12","text":"Fixes #88"}]});
        let why = check_reply(&link_reply).unwrap_err().to_string();
        assert!(why.contains("#88"), "{why}");

        // Ranges after a qualified ref, four-space non-fences, list continuations and
        // thematic breaks before Setext underlines, and single-quoted URLs followed by
        // bare refs are still refused.
        for (text, token) in [
            ("See demo#10-#12.", "#12"),
            ("    ```\nSee #42", "#42"),
            ("See #42\n\n---", "#42"),
            ("- See #42\n---", "#42"),
            ("- Item\n  See #42\n---", "#42"),
            ("- Item\nSee #42\n---", "#42"),
            ("See #42\n***\nPlan\n===", "#42"),
            ("> See #42\n====", "#42"),
            ("See 'https://forge.invalid/page'#42", "#42"),
            ("See 'https://forge.invalid/o'neil/'#42", "#42"),
            ("> ```rust\n> #51\nSee #62", "#62"),
            ("-     # Indented code #42", "#42"),
            ("-\t  # Tab plus two spaces #42", "#42"),
            ("- \t\t# Space plus two tabs #42", "#42"),
        ] {
            let reply = json!({"type":"message","text":text});
            let why = check_reply(&reply).unwrap_err().to_string();
            assert!(why.contains(token), "{text:?}: {why}");
        }

        // Many distinct bare references and deeply nested list markers stay O(N).
        let many: String = (1..=20_000).map(|n| format!("#{n} ")).collect();
        let why = check_reply(&json!({"type":"message","text":many}))
            .unwrap_err()
            .to_string();
        assert!(why.contains("#1, #2, #3, #4, #5, ..."), "{why}");

        let nested_ok = json!({"type":"message","text":format!("{}item", "- ".repeat(50_000))});
        assert!(check_reply(&nested_ok).is_ok());
        let nested_bad = json!({"type":"message","text":format!("{}See #42", "- ".repeat(50_000))});
        let why = check_reply(&nested_bad).unwrap_err().to_string();
        assert!(why.contains("#42"), "{why}");

        // Quoted blank lines and whitespace-only lines after deep lists skip lists in O(1).
        let msg = |text: String| json!({"type":"message","text":text});
        let quoted_blanks = format!("> {}item\n{}", "- ".repeat(50_000), ">\n".repeat(50_000));
        assert!(check_reply(&msg(quoted_blanks.clone())).is_ok());
        let bad = msg(format!("{quoted_blanks}> See #42"));
        let why = check_reply(&bad).unwrap_err().to_string();
        assert!(why.contains("#42"), "{why}");
        let spaces_after = format!("{}item\n{}", "- ".repeat(50_000), " ".repeat(50_000));
        assert!(check_reply(&msg(spaces_after)).is_ok());
    }

    #[test]
    fn qualified_refs_urls_fenced_code_and_headings_are_accepted() {
        let context = "\
# Background for #10
## #20
   ### Step #30
###### #40

Plan for #41
====

Second plan for #42
----

> Quoted plan for #43
> ====

- # List heading for #44

- List Setext for #45
  ===

Qualified: demo#12, demo-#42, demo_#42, team/demo-#9, team/demo_#8, hgl-ai#5351, hgl_spec#7, v3#1.
Colors and zero: #0, #000, #123abc, #ff00aa.
URLs: https://forge.invalid/demo/issues/12#42 and http://forge.invalid/page#7
and [link](https://forge.invalid/demo/issues/12#88) and <https://forge.invalid/a(b)#99>
and https://[::1]/issues/7#42 and https://forge.invalid/o'neil/#42
and 'https://forge.invalid/o'neil/#43'.

```rust
// Inside a backtick fence: #51
let x = \"#52\";
```

   ```
   // Indented 3 spaces: #55
   ```

> ```rust
> // Inside a blockquoted fence: #56
> ```

- ```rust
  // Inside a list fence: #57
  ```

````markdown
```
Still inside a 4-backtick fence: #53
```
````

~~~sh
# Inside a tilde fence: #54
~~~
";
        let args = [&VALID[..], &["--context", context]].concat();
        assert!(asked(&args).is_ok());
        let reply = |text: &str| check_reply(&json!({"type":"message","text":text}));
        assert!(reply(context).is_ok());

        // A bare ref after a URL on the same line, or after a closed fence, is still caught.
        let after_url = "https://[::1]/issues/7#42 and 'https://forge.invalid/o'neil/#43' and #99";
        let why = reply(after_url).unwrap_err().to_string();
        assert!(
            why.contains("#99") && !why.contains("#42") && !why.contains("#43"),
            "{why}"
        );

        let after_fence = "```\n#51\n```\nNow #62.";
        let why = reply(after_fence).unwrap_err().to_string();
        assert!(why.contains("#62") && !why.contains("#51"), "{why}");

        let after_quoted = "> ```\n> #51\n> ```\nNow #63.";
        let why = reply(after_quoted).unwrap_err().to_string();
        assert!(why.contains("#63") && !why.contains("#51"), "{why}");

        // Mixed space and tab padding after a list marker counts in display columns.
        for ok in [
            "- \t# Plan for #42",
            "-  \t# Plan for #42",
            "-\t# Plan for #42",
            "- \tPlan for #42\n    ===",
        ] {
            assert!(reply(ok).is_ok(), "{ok:?}");
        }
    }

    #[tokio::test]
    async fn turn_handler_reads_ask_words_from_host_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[roles]\nask_words = 10\n").unwrap();
        let env: crate::Env = [
            ("HGL_AI_HOST_FILE".into(), file.into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let j = Job::parse(&crate::job::example("assign")).unwrap();
        let trees = crate::Trees::new(dir.path().to_owned(), crate::Git::default());
        let kept = WorkRecord::default();
        let handler = TurnHandler {
            env: &env,
            job: &j,
            trees: &trees,
            dir: dir.path(),
            start: None,
            scope: None,
            kept: &kept,
            tests: None,
            debug: None,
            out: Default::default(),
        };
        let long = words(&[
            "--title",
            "Short",
            "--priority",
            "p2",
            "--question",
            "one two three four five six seven eight",
            "--option",
            "a:Keep",
            "--option",
            "b:Drop",
            "--suggest",
            "a",
        ])
        .unwrap();
        let res = handler.ask(long, std::future::pending()).await;
        let why = res.unwrap_err();
        assert!(
            why.contains("11 words") && why.contains("limit of 10"),
            "{why}"
        );

        let short = words(&[
            "--title",
            "Short",
            "--priority",
            "p2",
            "--question",
            "one two three four five six seven",
            "--option",
            "a:Keep",
            "--option",
            "b:Drop",
            "--suggest",
            "a",
        ])
        .unwrap();
        assert!(handler.ask(short, std::future::pending()).await.is_ok());
    }
}
