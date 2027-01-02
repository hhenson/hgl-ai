//! Closing directives in the author's Ready text and the corresponding PR edit.
use super::{Cause, Intent, Ready, Refusal, Result, Stop, To, retry, said::Numbers, shown, unread};
use crate::{MAX_JSON, http::Method};
use hgl_ai_kit::Hub;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Keep the prior prefix as well as the desired one until the next edit.
/// A lost reply to the create or the PATCH can leave either prefix on the forge.
#[derive(Serialize, Deserialize)]
pub(super) struct Edit {
    before: String,
    after: String,
}

/// What a Ready changes in the description.
pub(super) struct Change {
    /// Of its closing block.
    pub(super) edit: Option<Edit>,
    /// With the author's words.
    pub(super) numbers: Option<Numbers>,
    pub(super) body: String,
}

/// Which lines of a text are its own words, outside a code block and a comment.
#[derive(Default)]
pub(super) struct Scan<'a> {
    /// The open block's mark, its width and what stands before it.
    fence: Option<(u8, usize, &'a str)>,
    /// The most columns before the line that ends the block. With more it is code.
    reach: usize,
    /// The columns at which the text of each open list item starts, the outer one first.
    items: Vec<usize>,
    last: Last,
    comment: bool,
}

/// What the line before is for a list mark or lazy continuation that follows it.
#[derive(Default)]
enum Last {
    /// A paragraph can go on, and not each mark interrupts it.
    Text,
    /// An open HTML block: `Some(end)` closes on a line containing `end`, `None` on a blank line.
    Html(Option<&'static str>),
    /// A list item without text yet, which a blank line ends.
    Empty,
    #[default]
    Other,
}

/// Whether `text` is an ATX heading, which ends a paragraph and is none itself.
fn heading(text: &str) -> bool {
    let hashes = text.bytes().take_while(|&byte| byte == b'#').count();
    (1..=6).contains(&hashes) && matches!(text.as_bytes().get(hashes), None | Some(b' ' | b'\t'))
}

/// Whether `text` is a setext heading underline (`=` or `-` alone).
fn setext(text: &str) -> bool {
    let mut bytes = text.bytes();
    matches!(bytes.next(), Some(first @ (b'=' | b'-')) if bytes.all(|byte| byte == first))
}

/// The closing marker of a CommonMark HTML block of type 1–5 (which interrupts a paragraph).
/// `<!--` (type 2) is tracked separately by `Scan::comment` and returns `Some("")`.
fn html_block_end(text: &str) -> Option<&'static str> {
    let rest = text.strip_prefix('<')?;
    if rest.starts_with("!--") {
        return Some("");
    }
    if rest.starts_with('?') {
        return Some("?>");
    }
    if rest.starts_with("![CDATA[") {
        return Some("]]>");
    }
    if rest
        .strip_prefix('!')
        .is_some_and(|s| s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
    {
        return Some(">");
    }
    let end = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
    let tag = &rest[..end];
    let tail = &rest[end..];
    if !matches!(tail.as_bytes().first(), None | Some(b' ' | b'\t' | b'>')) {
        return None;
    }
    match tag.to_ascii_lowercase().as_str() {
        "pre" => Some("</pre>"),
        "script" => Some("</script>"),
        "style" => Some("</style>"),
        "textarea" => Some("</textarea>"),
        _ => None,
    }
}

/// Whether `text` ends an open type 1–5 HTML block whose closing marker is `end`.
fn html_closed(text: &str, end: &str) -> bool {
    end.is_empty()
        || text.contains(end)
        || (end.starts_with("</") && text.to_ascii_lowercase().contains(end))
}

/// Whether `text` begins a CommonMark HTML block of type 6 (which interrupts a paragraph
/// and lasts until a blank line).
fn html_block_tag(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
    let tag = &rest[..end];
    let tail = &rest[end..];
    let known = matches!(
        tag.to_ascii_lowercase().as_str(),
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    );
    known
        && (matches!(tail.as_bytes().first(), None | Some(b' ' | b'\t' | b'>'))
            || tail.starts_with("/>"))
}

/// Whether `text` is a lone open or close HTML tag (CommonMark 0.31.2 §§4.6, 6.6).
fn html_block_lone_tag(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let close = rest.starts_with('/');
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        .count();
    if end == 0 || !rest.as_bytes()[0].is_ascii_alphabetic() {
        return false;
    }
    if !close
        && matches!(
            rest[..end].to_ascii_lowercase().as_str(),
            "pre" | "script" | "style" | "textarea"
        )
    {
        return false;
    }
    let tail = &rest[end..];
    if close {
        tail.trim_start_matches([' ', '\t']) == ">"
    } else {
        html_attrs(tail)
    }
}

/// Whether `s` is valid CommonMark open-tag attributes ending with the closing `>` alone.
fn html_attrs(mut s: &str) -> bool {
    loop {
        let trimmed = s.trim_start_matches([' ', '\t']);
        if trimmed == ">" || trimmed == "/>" {
            return true;
        }
        if trimmed.len() == s.len() {
            return false;
        }
        let name = trimmed
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
            .count();
        if name == 0 || !matches!(trimmed.as_bytes()[0], b'A'..=b'Z' | b'a'..=b'z' | b'_' | b':') {
            return false;
        }
        s = &trimmed[name..];
        let after = s.trim_start_matches([' ', '\t']);
        let Some(val) = after.strip_prefix('=') else {
            continue;
        };
        let val = val.trim_start_matches([' ', '\t']);
        s = match val.as_bytes().first() {
            Some(q @ (b'"' | b'\'')) => {
                let Some((_, rest)) = val[1..].split_once(*q as char) else {
                    return false;
                };
                rest
            }
            Some(_) => {
                let len = val
                    .bytes()
                    .take_while(|b| {
                        !matches!(b, b' ' | b'\t' | b'"' | b'\'' | b'=' | b'<' | b'>' | b'`')
                    })
                    .count();
                if len == 0 {
                    return false;
                }
                &val[len..]
            }
            None => return false,
        };
    }
}

/// Parses a CommonMark link destination (§6.3) from the start of `s`, returning the remainder.
fn link_dest(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b'<') {
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
                b'<' => return None,
                b'>' => return Some(&s[i + 1..]),
                _ => i += 1,
            }
        }
        return None;
    }
    let mut i = 0;
    let mut parens = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b if b <= 0x20 || b == 0x7f => break,
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b'(' => {
                parens += 1;
                if parens > 32 {
                    return None;
                }
                i += 1;
            }
            b')' => {
                parens = parens.checked_sub(1)?;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (i > 0 && parens == 0).then_some(&s[i..])
}

/// Whether `s` is a valid CommonMark link title (§6.3) alone, with no trailing text.
fn link_title(s: &str) -> bool {
    let bytes = s.as_bytes();
    let (open, close) = match bytes.first() {
        Some(&b'"') => (b'"', b'"'),
        Some(&b'\'') => (b'\'', b'\''),
        Some(&b'(') => (b'(', b')'),
        _ => return false,
    };
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b if b == close => return i + 1 == bytes.len(),
            b if open == b'(' && b == b'(' => return false,
            _ => i += 1,
        }
    }
    false
}

/// Whether `text` is a single-line CommonMark link reference definition (§§4.7, 6.3).
fn link_def(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('[') else {
        return false;
    };
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => i += 2,
            b'[' => return false,
            b']' => break,
            _ => i += 1,
        }
    }
    let label = &rest[..i];
    if label.trim_matches([' ', '\t']).is_empty() || label.chars().count() > 999 {
        return false;
    }
    let Some(after) = rest[i..].strip_prefix("]:") else {
        return false;
    };
    let after = after.trim_start_matches([' ', '\t']);
    let Some(tail) = link_dest(after) else {
        return false;
    };
    if tail.is_empty() {
        return true;
    }
    let title = tail.trim_start_matches([' ', '\t']);
    title.len() < tail.len() && link_title(title)
}

/// Whether `text` is a thematic break, such as `- - -`, and no list item.
fn thematic(text: &str) -> bool {
    let mut marks = text.bytes().filter(|byte| !matches!(byte, b' ' | b'\t'));
    let first = marks.next();
    matches!(first, Some(b'-' | b'*' | b'_'))
        && marks.try_fold(1, |n, byte| (Some(byte) == first).then_some(n + 1)) >= Some(3)
}

/// The column at which `line` has its first character after `from` columns.
fn column(line: &str, from: usize) -> usize {
    let blank = line.bytes().take_while(|byte| matches!(byte, b' ' | b'\t'));
    blank.fold(from, |at, byte| match byte {
        b'\t' => at / 4 * 4 + 4,
        _ => at + 1,
    })
}

/// The characters of the list mark that `text` starts with.
fn list_mark(text: &str) -> Option<usize> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let mark = text.as_bytes().get(digits)?;
    let marks = match digits {
        0 => matches!(mark, b'-' | b'+' | b'*'),
        1..=9 => matches!(mark, b'.' | b')'),
        _ => false,
    };
    let rest = &text.as_bytes()[digits..];
    let apart = matches!(rest.get(1), None | Some(b' ' | b'\t'));
    (marks && apart).then_some(digits + 1)
}

/// Whether the item that `text` starts with a list mark of this length can follow a line of
/// a paragraph: it has text, and a number is 1.
fn interrupts(text: &str, mark: usize) -> bool {
    let number = &text[..mark - 1];
    text.len() > mark && (number.is_empty() || number.parse() == Ok(1))
}

impl<'a> Scan<'a> {
    pub(super) fn plain(&mut self, line: &'a str) -> bool {
        let trimmed = line.trim_matches([' ', '\t']);
        let first = trimmed.as_bytes().first().copied();
        if !self.comment
            && let Some(mark @ (b'`' | b'~')) = first
        {
            let len = trimmed.bytes().take_while(|&byte| byte == mark).count();
            // With another backtick in its line it is a code span.
            let span = mark == b'`' && trimmed[len..].contains('`');
            if len >= 3 && (self.fence.is_some() || !span) {
                match self.fence {
                    None => {
                        let indent =
                            &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                        self.fence = Some((mark, len, indent));
                        let at = column(line, 0);
                        self.leave(at);
                        self.last = Last::Other;
                        // A fence that is itself too far in still ends at its own indent.
                        self.reach = at.max(self.items.last().unwrap_or(&0) + 3);
                    }
                    Some((open, width, _))
                        if open == mark
                            && len >= width
                            && trimmed.len() == len
                            && column(line, 0) <= self.reach =>
                    {
                        self.fence = None;
                        self.leave(column(line, 0));
                    }
                    Some(_) => (),
                }
                return false;
            }
        }
        if self.fence.is_some() {
            return false;
        }
        if self.comment || line.contains("<!--") {
            match self.comment {
                // An HTML comment block ends a list item on dedent; an inline comment
                // inside a paragraph keeps lazy continuation across lines.
                true if !trimmed.is_empty() && !matches!(self.last, Last::Text) => {
                    self.leave(column(line, 0));
                }
                true if trimmed.is_empty() => {
                    if !matches!(self.last, Last::Html(Some(_))) {
                        self.last = Last::Other;
                    }
                }
                true => (),
                false => self.list(line),
            }
            let mut rest = line;
            while let Some((_, tail)) = rest.split_once(if self.comment { "-->" } else { "<!--" }) {
                self.comment = !self.comment;
                rest = tail;
            }
            return false;
        }
        self.list(line);
        true
    }

    /// Text at this column ends the list items whose own text starts further in.
    fn leave(&mut self, at: usize) {
        self.items.retain(|&item| item <= at);
    }

    /// Follows the list items through a line of text.
    fn list(&mut self, line: &str) {
        let mut text = line.trim_matches([' ', '\t']);
        let last = std::mem::take(&mut self.last);
        if text.is_empty() {
            match last {
                Last::Empty => {
                    self.items.pop();
                }
                Last::Html(Some(end)) => self.last = Last::Html(Some(end)),
                _ => (),
            }
            return;
        }
        let mut at = column(line, 0);
        let same = self.items.last().is_none_or(|&item| item <= at);
        if let Last::Html(end) = last
            && same
        {
            if !end.is_some_and(|end| html_closed(text, end)) {
                self.last = Last::Html(end);
            }
            return;
        }
        let parent = self
            .items
            .iter()
            .copied()
            .rfind(|&item| item <= at)
            .unwrap_or(0);
        let indented = at >= parent + 4;
        if matches!(last, Last::Text) {
            if !indented && same && setext(text) {
                return;
            }
            let starts_list = list_mark(text).is_some_and(|mark| !same || interrupts(text, mark));
            let breaks = !indented
                && (thematic(text)
                    || heading(text)
                    || text.starts_with('>')
                    || html_block_end(text).is_some()
                    || html_block_tag(text)
                    || starts_list);
            if !breaks {
                self.last = Last::Text;
                return;
            }
        }
        self.leave(at);
        if indented {
            return;
        }
        while !thematic(text)
            && let Some(mark) = list_mark(text)
        {
            let rest = &text[mark..];
            at += mark;
            let next = column(rest, at);
            text = rest.trim_start_matches([' ', '\t']);
            // Five columns or more are one and code.
            if text.is_empty() || next > at + 4 {
                self.items.push(at + 1);
                if text.is_empty() {
                    self.last = Last::Empty;
                }
                return;
            }
            at = next;
            self.items.push(at);
        }
        if let Some(end) = html_block_end(text) {
            if !html_closed(text, end) {
                self.last = Last::Html(Some(end));
            }
        } else if html_block_tag(text) || html_block_lone_tag(text) {
            self.last = Last::Html(None);
        } else if !thematic(text) && !heading(text) && !text.starts_with('>') && !link_def(text) {
            self.last = Last::Text;
        }
    }

    /// Whether the next line stands in a code block.
    pub(super) fn fenced(&self) -> bool {
        self.fence.is_some()
    }

    /// The line that ends the code block that is open.
    pub(super) fn close(&self) -> Option<String> {
        let (mark, width, indent) = self.fence?;
        Some(format!(
            "{indent}{}",
            char::from(mark).to_string().repeat(width)
        ))
    }
}

pub(super) fn lines(text: &str, issue: u64) -> Option<Vec<String>> {
    let mut scan = Scan::default();
    let lines = text.lines().filter(|line| scan.plain(line));
    let closes: Vec<_> = lines.filter_map(|line| directive(line, issue)).collect();
    (!closes.is_empty()).then_some(closes)
}

/// The text below its first line, which names the runtime and the action, without
/// [`lines`].
pub(super) fn undirected(text: &str, issue: u64) -> String {
    let mut scan = Scan::default();
    let words = text.lines().enumerate().filter(|(n, line)| {
        let directs = scan.plain(line) && directive(line, issue).is_some();
        *n > 0 && !directs
    });
    words.map(|(_, line)| line).collect::<Vec<_>>().join("\n")
}

fn directive(line: &str, issue: u64) -> Option<String> {
    let part = format!("Part of #{issue}");
    let trimmed = line.trim();
    let directive = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if !line.starts_with(char::is_whitespace)
        && (directive == format!("Refs #{issue}") || directive == part)
    {
        return Some(part);
    }
    let settles = line.starts_with(ALSO_SETTLES)
        || line.strip_prefix("Closes ").is_some_and(|target| {
            let reference = |s: &str| s.contains('#') || s.contains("://");
            (target.split_whitespace().count() == 1 && reference(target))
                || target
                    .split(',')
                    .all(|part| reference(part) && !part.trim().contains(char::is_whitespace))
        });
    settles.then(|| line.to_owned())
}

const ALSO_SETTLES: &str = "Also settles ";

/// What stands below the closing lines that the adaptor wrote, or all of it.
pub(super) fn below(body: &str, issue: u64) -> &str {
    let Some((block, rest)) = body.split_once("\n\n") else {
        return body;
    };
    let (first, second) = block.split_once('\n').unzip();
    let first = first.unwrap_or(block);
    let own = ["Closes", "Part of", "Refs"]
        .iter()
        .any(|verb| first == format!("{verb} #{issue}"));
    // Any other words there are a person's.
    let settles = second.is_none_or(|line| {
        line.strip_prefix(ALSO_SETTLES)
            .is_some_and(|all| all.split(", ").all(|one| issue_number(one).is_some()))
    });
    match own && settles {
        true => rest,
        false => body,
    }
}

fn issue_number(reference: &str) -> Option<u64> {
    reference
        .strip_prefix('#')
        .filter(|n| n.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn worker(cause: Cause, why: String) -> Stop {
    Stop::Refused(Refusal::new(cause, why).to(To::Worker))
}

impl Ready<'_> {
    fn local_issue(&self, reference: &str) -> Option<u64> {
        if let Some(number) = issue_number(reference) {
            return Some(number);
        }
        let base = self
            .repo
            .api_base
            .trim_end_matches('/')
            .strip_suffix("/api/v1")?;
        let base = url::Url::parse(base).ok()?;
        let url = url::Url::parse(reference).ok()?;
        if url.origin() != base.origin() {
            return None;
        }
        let (path, number) = url.path().trim_end_matches('/').rsplit_once('/')?;
        let issues = format!(
            "{}/{}/issues",
            base.path().trim_end_matches('/'),
            self.repo.full(&self.work.repo)
        );
        if !path.eq_ignore_ascii_case(&issues) {
            return None;
        }
        issue_number(&format!("#{number}"))
    }

    pub(super) async fn closing_block(&self) -> Result<Option<String>> {
        let Some(lines) = &self.work.closing else {
            return Ok(None);
        };
        let api = self.api()?;
        let own = self.work.issue;
        let part = format!("Part of #{own}");
        let mut keep_open = lines.is_empty();
        let mut targets = Vec::new();
        for line in lines {
            if line == &part {
                keep_open = true;
                continue;
            }
            let target = line
                .strip_prefix("Closes ")
                .or_else(|| line.strip_prefix(ALSO_SETTLES))
                .unwrap_or_default()
                .trim_end();
            let target = target.strip_suffix('.').unwrap_or(target);
            for reference in target.split(',').map(str::trim) {
                let Some(number) = self.local_issue(reference) else {
                    return Err(worker(
                        Cause::Closed,
                        format!(
                            "{} must name issues in this repository using #N",
                            shown(line, self.quoted)
                        ),
                    ));
                };
                if number == own || targets.contains(&number) {
                    continue;
                }
                let issue = self
                    .repo
                    .get_opt(
                        "Ready issue to settle",
                        &format!("{api}/issues/{number}"),
                        MAX_JSON,
                    )
                    .await
                    .map_err(|_| unread("an issue the Ready settles"))?;
                if !issue
                    .is_some_and(|row| row["number"] == number && row["pull_request"].is_null())
                {
                    return Err(worker(
                        Cause::Closed,
                        format!("#{number} is not an issue in {}", self.work.repo),
                    ));
                }
                targets.push(number);
            }
        }
        let mut block = if keep_open {
            part
        } else {
            format!("Closes #{own}")
        };
        if !targets.is_empty() {
            let references = targets
                .iter()
                .map(|number| format!("#{number}"))
                .collect::<Vec<_>>();
            block += &format!("\n{ALSO_SETTLES}{}", references.join(", "));
        }
        Ok(Some(format!("{block}\n\n")))
    }

    pub(super) async fn write_body(&self, number: u64, body: &str) -> Result<()> {
        let path = format!("{}/pulls/{number}", self.api()?);
        let payload = json!({"body":body});
        super::super::landings::write(
            self.repo,
            Method::Patch,
            &path,
            &payload,
            "the pull request description",
        )
        .await
        .map_err(retry)
    }
}

impl Intent {
    /// Before the create that carries this block. An earlier create can still appear
    /// with the block that it had, so that one stays known.
    pub(super) fn create_closing(&mut self, block: &str) {
        let generated = format!("Closes #{}\n\n", self.issue);
        let before = match self.closing_edit.take() {
            Some(edit) if edit.after == block => edit.before,
            Some(edit) => edit.after,
            None if generated == block => return,
            None => generated,
        };
        self.closing_edit = Some(Edit {
            before,
            after: block.into(),
        });
    }

    /// After a create or an edit with the author's words the body is no longer the
    /// generated one, and only an edit that is known lets the marker alone prove it.
    pub(super) fn known_edit(&mut self) -> bool {
        let known = self.closing_edit.is_some();
        self.closing_edit.get_or_insert_with(|| {
            let generated = format!("Closes #{}\n\n", self.issue);
            Edit {
                before: generated.clone(),
                after: generated,
            }
        });
        known
    }

    /// The description as this Ready wants it, with the edit of its closing block if that
    /// changes. Words alone ask for no such block: a person can have changed it.
    pub(super) fn edited(
        &self,
        pull: &Value,
        closing: Option<&str>,
        said: Option<&str>,
    ) -> Result<Option<Change>> {
        let (edit, body) = match closing {
            Some(block) => self.edit_closing(pull, block)?.unzip(),
            None => (None, None),
        };
        let now = body.as_deref().or(pull["body"].as_str());
        let placed = now.zip(said).and_then(|(now, said)| self.place(now, said));
        let (numbers, placed) = placed.map(|p| (p.numbers, p.body)).unzip();
        Ok(placed.or(body).map(|body| Change {
            edit,
            numbers,
            body,
        }))
    }

    fn edit_closing(&self, pull: &Value, desired: &str) -> Result<Option<(Edit, String)>> {
        let body = pull["body"]
            .as_str()
            .ok_or_else(|| unread("the pull request description"))?;
        let generated = format!("Closes #{}\n\n", self.issue);
        let legacy = format!("Refs #{}\n\n", self.issue);
        let missing = || {
            worker(
                Cause::Branch,
                "the pull request description no longer has its generated closing block and its marker outside a code block"
                    .into(),
            )
        };
        if self.marked(body).is_none() {
            return Err(missing());
        }

        let mut prefixes = vec![generated.as_str(), legacy.as_str()];
        if let Some(edit) = &self.closing_edit {
            prefixes.extend([edit.before.as_str(), edit.after.as_str()]);
        }
        // An empty prefix is also a valid previous edit. Try the longer
        // prefixes first to distinguish it from a write that has yet to land.
        let before = prefixes
            .into_iter()
            .filter(|prefix| body.starts_with(*prefix))
            .max_by_key(|prefix| prefix.len())
            .ok_or_else(missing)?;
        if before == desired {
            return Ok(None);
        }
        let updated = format!("{desired}{}", &body[before.len()..]);
        Ok(Some((
            Edit {
                before: before.into(),
                after: desired.into(),
            },
            updated,
        )))
    }
}

#[derive(Serialize, Deserialize)]
pub(in crate::adaptor) struct Settlement {
    request: String,
    pub(in crate::adaptor) keep_open: bool,
    pub(in crate::adaptor) issues: Vec<u64>,
}

fn settlement_key(repo: &str, pr: u64, head: &str) -> String {
    format!(
        "doc.forge.ready-settlement.{}",
        super::digest(&(repo, pr, head))
    )
}

pub(super) async fn save(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    head: &str,
    request: &str,
    block: &str,
) -> Result<()> {
    let key = settlement_key(repo, pr, head);
    let saved = hub.doc_get(&key).await.map_err(|_| super::hub_away())?;
    let mut entries: Vec<Settlement> = match &saved {
        Some(doc) => serde_json::from_value(doc.value.clone()).map_err(|_| super::hub_away())?,
        None => Vec::new(),
    };
    if entries.iter().any(|entry| entry.request == request) {
        return Ok(());
    }
    let issues = block
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix(ALSO_SETTLES))
        .into_iter()
        .flat_map(|line| line.split(", "))
        .filter_map(issue_number)
        .collect();
    entries.push(Settlement {
        request: request.into(),
        keep_open: block.starts_with("Part of #"),
        issues,
    });
    match saved {
        Some(doc) => hub.doc_update(&key, json!(entries), doc.revision).await,
        None => hub.doc_create(&key, json!(entries)).await,
    }
    .map_err(|_| super::hub_away())?;
    Ok(())
}

pub(in crate::adaptor) async fn accepted(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    head: &str,
) -> std::result::Result<Option<Settlement>, String> {
    let key = settlement_key(repo, pr, head);
    let unread = || "the accepted Ready settlement could not be read".to_owned();
    let Some(doc) = hub.doc_get(&key).await.map_err(|_| unread())? else {
        return Ok(None);
    };
    let entries: Vec<Settlement> = serde_json::from_value(doc.value).map_err(|_| unread())?;
    let cursor = super::record::key(repo, pr);
    for entry in entries.into_iter().rev() {
        if super::record::recorded(hub, &[&cursor], &entry.request)
            .await
            .map_err(|_| unread())?
        {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}
