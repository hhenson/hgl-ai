//! `hgl-ai record`: a turn opens the record that a layer's line names (hgl-ai#5150). A run
//! has no Git and its checkout is of one repository, so the role reads the file, as it
//! reads the layers. The bridge has no part in it.
use crate::{
    ask::Flags,
    base,
    child::Stop,
    job::Job,
    limits::{Limits, RECORD_ANSWER, RECORD_BYTES},
    note_send::{TurnHandler, TurnSend},
    redact::escape,
};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::command::{Done, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cmp::Reverse, future::Future, time::Duration};

/// The bytes of a file that are looked at. What is beyond them counts as left out.
const MOST_READ: u64 = 16 << 20;
const USAGE: &str = "usage: hgl-ai record REPO PATH [--find TEXT | --lines START-END]";

fn usage_err(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}; {USAGE}")).into()
}

/// 1-indexed inclusive line range (`1 <= start <= end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lines {
    start: usize,
    end: usize,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    repo: String,
    /// From the root of the repository.
    path: String,
    find: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lines: Option<Lines>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let wanted = parse(args)?;
    let turn = TurnSend::detect(env, "record")?;
    let sent = turn.submit("record", &wanted).await?;
    let text = printed(&sent);
    Ok(Done::new(sent, text))
}

fn parse(args: &[String]) -> Result<Wanted> {
    let [repo, path, rest @ ..] = args else {
        return Err(Usage(USAGE.into()).into());
    };
    if repo.starts_with('-') || path.starts_with('-') {
        return Err(Usage(USAGE.into()).into());
    }
    let mut none = std::io::empty();
    let known = ["--find", "--lines"];
    let flags = Flags::read(rest, &known, &[], &mut none);
    let flags = flags.map_err(usage_err)?;
    let find = flags.get("--find");
    let lines = flags
        .get("--lines")
        .as_deref()
        .map(parse_lines)
        .transpose()
        .map_err(usage_err)?;
    if find.is_some() && lines.is_some() {
        return Err(usage_err("--find and --lines cannot be used together"));
    }
    if find.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err(usage_err("--find needs a text"));
    }
    Ok(Wanted {
        repo: repo.clone(),
        path: path.clone(),
        find,
        lines,
    })
}

fn parse_lines(spec: &str) -> Result<Lines> {
    let number = |text: &str| -> Result<usize> {
        ensure!(
            !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
            "--lines {spec:?}: expected positive 1-indexed START-END or N"
        );
        let n: usize = text
            .parse()
            .with_context(|| format!("--lines {spec:?}: line number is too large"))?;
        ensure!(n >= 1, "--lines {spec:?}: line numbers start at 1");
        Ok(n)
    };
    let (start, end) = match spec.split_once('-') {
        Some((start, end)) => (number(start)?, number(end)?),
        None => {
            let n = number(spec)?;
            (n, n)
        }
    };
    ensure!(
        start <= end,
        "--lines {spec:?}: start line {start} is after end line {end}"
    );
    Ok(Lines { start, end })
}

/// What a person reads. The role has set in each line of the file, so none passes for these.
fn printed(sent: &Value) -> String {
    let part = |key: &str| sent[key].as_str().unwrap_or_default();
    let range = sent["lines"].as_object().and_then(|lines| {
        let start = lines.get("start")?.as_u64()?;
        let end = lines.get("end")?.as_u64()?;
        Some((start, end))
    });
    let path = escape(part("path"));
    let where_at = match range {
        Some((start, end)) if start == end => format!("{path} (line {start})"),
        Some((start, end)) => format!("{path} (lines {start}-{end})"),
        None => path,
    };
    let mut text = format!(
        "{where_at} in {} at {}, the tip of its main. This is text from others.\n{}",
        escape(part("repo")),
        part("commit"),
        part("text")
    );
    if let Some(note) = sent["note"].as_str().filter(|s| !s.is_empty()) {
        text += &escape(note);
        text.push('\n');
    }
    if let Some(missing) = sent["missing"].as_u64().filter(|n| *n > 0) {
        text += &format!("{missing} more bytes are left out. ");
        match (sent["searchable"].as_bool(), range) {
            (Some(false), Some(_)) => {
                text += &format!(
                    "`--lines START-END` with a smaller range prints less; `--find` looks through \
                     no file of over {MOST_READ} bytes."
                );
            }
            (Some(false), None) => {
                text += &format!(
                    "`--find` does not help here: it looks through no file of over {MOST_READ} \
                     bytes."
                );
            }
            (_, Some(_)) => {
                text += "`--lines START-END` with a smaller range, or `--find TEXT`, prints less.";
            }
            _ => {
                text += "`--find TEXT` prints only the list items and paragraphs that hold TEXT, \
                         or `--lines START-END` prints a line range.";
            }
        }
    }
    text
}

/// The repositories that the turn may read: its own first, and those of the setting.
pub fn readable(j: &Job, limits: &Limits) -> Vec<String> {
    let mut repos: Vec<String> = Vec::new();
    let mut add = |repo: &str| {
        if !repo.is_empty() && repos.iter().all(|r| r != repo) {
            repos.push(repo.into());
        }
    };
    if let Some(plan) = j.lines.get() {
        for group in &plan.groups {
            if let Ok(usable) = &group.state {
                add(&usable.place.repo);
            }
        }
    } else {
        add(j.repo());
    }
    for repo in limits.record_repos() {
        add(repo);
    }
    repos
}

/// The command, for the prompt. A turn with no repository to read is told why.
pub fn told(j: &Job, limits: &Limits) -> String {
    let repos = readable(j, limits);
    if repos.is_empty() {
        return "Open the record that a line names\n- `hgl-ai record REPO PATH` would print it, but \
                this turn may read no repository: it has none of its own, and the setting \
                record_repos of [roles] names none. Say so where you need a record.\n"
            .into();
    }
    format!(
        "Open the record that a line names\n{}- REPO is one of these: {}.\n",
        include_str!("../skills/record.md"),
        repos.join(", ")
    )
}

/// Why the turn may not read it, if it may not.
fn refusal(asked: &Wanted, repos: &[String]) -> Option<String> {
    if !repos.contains(&asked.repo) {
        let may = match repos {
            [] => "none".to_owned(),
            _ => repos.join(", "),
        };
        return Some(format!(
            "this turn may not read the repository {}. It may read: {may}. The setting \
             record_repos of [roles] names the others",
            asked.repo
        ));
    }
    if asked.find.is_some() && asked.lines.is_some() {
        return Some("give at most one of --find and --lines".into());
    }
    if let Some(Lines { start, end }) = asked.lines
        && (start == 0 || start > end)
    {
        return Some(format!(
            "invalid line range {start}-{end}: expected 1 <= START <= END"
        ));
    }
    let inside = |part: &str| !matches!(part, "" | "." | "..");
    (!asked.path.split('/').all(inside) || asked.path.contains(char::is_control)).then(|| {
        format!(
            "{} is no path of a file from the root of the repository",
            asked.path
        )
    })
}

/// Why a read was ended.
#[derive(Debug, PartialEq)]
enum End {
    Gone,
    Late,
}

/// `read`, until the command that asked is `gone` or it took `longest`. Then `stop` ends its
/// Git, and this waits for that.
async fn within<T>(
    read: impl Future<Output = T>,
    gone: impl Future<Output = ()>,
    longest: Duration,
    stop: &Stop,
) -> Result<T, End> {
    tokio::pin!(read);
    let end = tokio::select! {
        biased;
        done = &mut read => return Ok(done),
        () = gone => End::Gone,
        () = tokio::time::sleep(longest) => End::Late,
    };
    stop.set(true);
    read.await;
    Err(end)
}

impl TurnHandler<'_> {
    /// `gone` ends when the command that asked does.
    pub async fn record(
        &self,
        asked: Wanted,
        gone: impl Future<Output = ()>,
    ) -> Result<Value, String> {
        let limits = Limits::read(self.env);
        if let Some(why) = refusal(&asked, &readable(self.job, &limits)) {
            return Err(why);
        }
        let url = limits.clone_url(&asked.repo)?;
        let stop = Stop::new(self.env);
        let most = usize::try_from(limits.count(&RECORD_BYTES)).unwrap_or(usize::MAX);
        // `record_answer` holds for all of it, so no Git command has a limit of its own.
        let fetch = base::fetch(&url, None, stop.clone(), None);
        let read = async {
            let fetched = fetch.await.map_err(|e| unread(&e))?;
            let start = fetched.start(&asked.path, MOST_READ).await;
            let start = start.map_err(|e| unread(&e))?;
            let commit = fetched.commit.clone();
            // Beside the runtime, which goes on to serve the run.
            let work = tokio::task::spawn_blocking(move || answer(&start, &commit, &asked, most));
            work.await.map_err(|e| unread(&e))?
        };
        match within(read, gone, limits.get(&RECORD_ANSWER), &stop).await {
            Ok(answer) => answer,
            Err(End::Gone) => Err("the command that asked is gone".into()),
            Err(End::Late) => {
                let shown = limits.shown(&RECORD_ANSWER);
                Err(format!("the forge gave no answer in time: {shown}"))
            }
        }
    }
}

/// The answer for a file, of which `text` was read and `more` bytes were not. It blocks.
fn answer(
    (text, more): &(String, u64),
    commit: &str,
    asked: &Wanted,
    most: usize,
) -> Result<Value, String> {
    let (path, repo) = (&asked.path, &asked.repo);
    let searchable = *more == 0;
    let mut total_lines = None;
    let mut note = None;
    let (text, missing) = match (&asked.find, asked.lines) {
        (Some(_), Some(_)) => return Err("give at most one of --find and --lines".into()),
        (_, Some(Lines { start, end })) if start == 0 || start > end => {
            return Err(format!(
                "invalid line range {start}-{end}: expected 1 <= START <= END"
            ));
        }
        (Some(_), None) if !searchable => {
            return Err(format!(
                "{path} in {repo} at {commit} is too large to look for a text in it: over \
                 {MOST_READ} bytes"
            ));
        }
        (Some(wanted), None) => {
            let found = find(text, wanted).ok_or_else(|| {
                format!("no list item or paragraph of {path} in {repo} at {commit} holds {wanted}")
            })?;
            let (out, missing) = shown(&found, most);
            (out, missing as u64)
        }
        (None, Some(range)) => {
            let (start, end) = (range.start, range.end);
            let (out, missing, total) = shown_lines(text, range, most);
            if !searchable && start > total {
                return Err(format!(
                    "{path} in {repo} at {commit} is too large to read lines {start}-{end}: over \
                     {MOST_READ} bytes"
                ));
            }
            if searchable {
                total_lines = Some(total);
                if start > total {
                    let plural = if total == 1 { "line" } else { "lines" };
                    note = Some(format!(
                        "Line {start} is past the end of the file ({total} {plural})."
                    ));
                }
            }
            let complete = if searchable || text.ends_with('\n') {
                total
            } else {
                total.saturating_sub(1)
            };
            let unread_tail = if !searchable && end > complete {
                *more
            } else {
                0
            };
            (out, missing as u64 + unread_tail)
        }
        (None, None) => {
            let (out, missing) = shown(text, most);
            (out, missing as u64 + *more)
        }
    };
    let mut out = json!({
        "repo": repo,
        "path": path,
        "commit": commit,
        "text": text,
        "missing": missing,
        "searchable": searchable,
    });
    if let Some(range) = asked.lines {
        out["lines"] = json!({"start": range.start, "end": range.end});
        if let Some(total) = total_lines {
            out["total_lines"] = json!(total);
        }
        if let Some(note) = note {
            out["note"] = json!(note);
        }
    }
    Ok(out)
}

fn unread(why: &dyn std::fmt::Display) -> String {
    format!("the record was not read: {why}")
}

/// `line` as the forge unit prints others' text: no control character, nor one that turns
/// the direction of the line.
fn plain(line: &str) -> String {
    let turns = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let shown = |c: char| match c {
        '\t' => c,
        c if c.is_control() || turns(c) => ' ',
        c => c,
    };
    line.chars().map(shown).collect()
}

/// Format `lines` within `most` bytes, returning the rendered text and how many bytes are
/// missing. It ends with a whole line, but where the first one alone is too long.
fn render(lines: impl IntoIterator<Item = String>, most: usize) -> (String, usize) {
    let mut out = String::new();
    let (mut missing, mut full) = (0, false);
    for raw in lines {
        let line = raw.trim_end();
        let bytes = line.len() + 1;
        if !full && out.len() + bytes <= most {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let mut emitted = 0;
        if out.is_empty() {
            let mut end = most.saturating_sub(1).min(line.len());
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&line[..end]);
            out.push('\n');
            emitted = end + 1;
        }
        full = true;
        missing += bytes - emitted;
    }
    (out, missing)
}

/// The text with each line set in, in at most `most` bytes, and how many bytes are missing.
/// It ends with a whole line, but where the first one alone is too long.
fn shown(text: &str, most: usize) -> (String, usize) {
    let lines = text.lines().map(|line| format!("    {}", plain(line)));
    render(lines, most)
}

/// The 1-indexed inclusive `range` of `text`, each line set in with its line number and
/// escaped, in at most `most` bytes. Returns the rendered text, missing bytes, and total
/// lines in `text`.
fn shown_lines(text: &str, range: Lines, most: usize) -> (String, usize, usize) {
    let mut total = 0;
    let selected = text.lines().enumerate().filter_map(|(idx, line)| {
        let line_no = idx + 1;
        total = line_no;
        (range.start..=range.end)
            .contains(&line_no)
            .then(|| format!("    {line_no}: {}", escape(line)))
    });
    let (out, missing) = render(selected, most);
    (out, missing, total)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Item,
    /// A row of a table.
    Row,
    /// With its level.
    Heading(usize),
}

/// Some lines of a Markdown text: a paragraph, or an item up to the next part.
struct Part {
    start: usize,
    /// Where the next part starts.
    next: usize,
    /// Where it ends with all that belongs to it: an item with what is set in below it, and
    /// a heading with its section.
    end: usize,
    indent: usize,
    kind: Kind,
    /// The nearest item that it is set in below.
    item: Option<usize>,
}

fn kind(line: &str) -> Kind {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&level) && line[level..].starts_with(' ') {
        return Kind::Heading(level);
    }
    if line.starts_with('|') {
        return Kind::Row;
    }
    let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let numbered = number.len() < line.len() && [". ", ") "].iter().any(|m| number.starts_with(m));
    if numbered || ["- ", "* ", "+ "].iter().any(|m| line.starts_with(m)) {
        return Kind::Item;
    }
    Kind::Text
}

/// The mark that opens a code block, or closes one. Code within a line opens none.
fn fence(line: &str) -> Option<&str> {
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = line.trim_start_matches(mark);
    let opens = mark == '~' || !rest.contains(mark);
    let mark = &line[..line.len() - rest.len()];
    (mark.len() >= 3 && opens).then_some(mark)
}

/// The parts in their order, each line looked at once: a file can have very many.
fn parts(lines: &[&str]) -> Vec<Part> {
    let mut parts: Vec<Part> = Vec::new();
    // The items and the headings that the next part can still belong to, the outer ones first.
    let (mut items, mut headings) = (Vec::<usize>::new(), Vec::<(usize, usize)>::new());
    let mut code: Option<&str> = None;
    // Whether the next line of text goes on with the last part.
    let mut goes_on = false;
    for (start, line) in lines.iter().enumerate() {
        let text = line.trim();
        if let Some(open) = code {
            if fence(text).is_some_and(|mark| mark == text && mark.starts_with(open)) {
                code = None;
            }
            continue;
        }
        if text.is_empty() {
            goes_on = false;
            continue;
        }
        let kind = kind(text);
        if !goes_on || kind != Kind::Text {
            let indent = line.len() - line.trim_start().len();
            let at = parts.len();
            if let Some(last) = parts.last_mut() {
                last.next = start;
                if matches!(last.kind, Kind::Text | Kind::Row) {
                    last.end = start;
                }
            }
            while let Some(item) = items.pop_if(|item| parts[*item].indent >= indent) {
                parts[item].end = start;
            }
            let item = items.last().copied();
            if kind == Kind::Item {
                items.push(at);
            }
            if let Kind::Heading(level) = kind {
                while let Some((_, heading)) = headings.pop_if(|(outer, _)| *outer >= level) {
                    parts[heading].end = start;
                }
                headings.push((level, at));
            }
            parts.push(Part {
                start,
                next: lines.len(),
                end: lines.len(),
                indent,
                kind,
                item,
            });
        }
        goes_on = !matches!(kind, Kind::Heading(_) | Kind::Row);
        code = fence(text);
    }
    parts
}

/// Whether `text` holds `wanted`, wherever its lines break. A number is a whole one: `WRK-1`
/// is not in `WRK-11`.
fn holds(text: &[&str], wanted: &str) -> bool {
    let text = words(&text.join("\n"));
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    text.match_indices(wanted).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + wanted.len()..]);
        let starts_in = digit(before.chars().next_back()) && digit(wanted.chars().next());
        let ends_in = digit(wanted.chars().next_back()) && digit(after.chars().next());
        !starts_in && !ends_in
    })
}

/// The words of `text` with one space between.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The list items and paragraphs that hold `wanted`, each whole, or none. A paragraph in an
/// item stands for that item.
fn find(text: &str, wanted: &str) -> Option<String> {
    let lines: Vec<_> = text.lines().collect();
    let wanted = words(wanted);
    let parts = parts(&lines);
    let mut found = Vec::new();
    for part in &parts {
        if !holds(&lines[part.start..part.next], &wanted) {
            continue;
        }
        let whole = match (part.kind, part.item) {
            (Kind::Text | Kind::Row, Some(item)) => &parts[item],
            _ => part,
        };
        found.push((whole.start, whole.end));
    }
    // Of two that overlap, one is in the other.
    found.sort_by_key(|(start, end)| (*start, Reverse(*end)));
    let mut last = 0;
    found.retain(|(_, end)| {
        let new = *end > last;
        last = last.max(*end);
        new
    });
    let texts = found.iter().map(|(start, end)| {
        let text = lines[*start..*end].join("\n");
        text.trim_end().to_owned()
    });
    let text = texts.collect::<Vec<_>>().join("\n\n");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Env, job::example};
    use tokio::time::Instant;

    const PAGE: &str = "\
# Work

Read WRK-2 first.

- **WRK-1 — Small.** One
  bounded task.
- **WRK-11 — Whole.** Say what
  was checked.

  A second paragraph on evidence.
  - a nested point
- **WRK-12 — Last.**
  ```
  - no item

  ```
  After the code.

## WRK-20

Its section.

| Rule | What |
| --- | --- |
| FND-1 | first |
| FND-2 | second |
Prose after the table.
";

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    fn wanted(repo: &str, path: &str) -> Wanted {
        Wanted {
            repo: repo.into(),
            path: path.into(),
            find: None,
            lines: None,
        }
    }

    #[test]
    fn a_rule_is_found_whole_by_its_id_and_nothing_else_is() {
        let rule = "- **WRK-11 — Whole.** Say what\n  was checked.\n\n  A second paragraph on \
                    evidence.\n  - a nested point";
        for text in ["WRK-11", "what was checked", "second paragraph"] {
            assert_eq!(find(PAGE, text).as_deref(), Some(rule), "{text}");
        }
        for (text, part) in [
            ("WRK-1", "- **WRK-1 — Small.** One\n  bounded task."),
            ("nested point", "  - a nested point"),
            ("WRK-2", "Read WRK-2 first."),
            (
                "WRK-20",
                "## WRK-20\n\nIts section.\n\n| Rule | What |\n| --- | --- |\n| FND-1 | first |\n| FND-2 | second |\nProse after the table.",
            ),
            ("FND-1", "| FND-1 | first |"),
            ("FND-2", "| FND-2 | second |"),
            ("after the table", "Prose after the table."),
            (
                "no item",
                "- **WRK-12 — Last.**\n  ```\n  - no item\n\n  ```\n  After the code.",
            ),
        ] {
            assert_eq!(find(PAGE, text).as_deref(), Some(part), "{text}");
        }
        // An item in one that is found comes once, and two that are apart have a line between.
        let two = find("- a x\n  - b x\n- c\n- d x\n", "x");
        assert_eq!(two.as_deref(), Some("- a x\n  - b x\n\n- d x"));
        let outer = find("- a\n  - b x\n\n  then x\n", "x");
        assert_eq!(outer.as_deref(), Some("- a\n  - b x\n\n  then x"));
        assert_eq!(find(PAGE, "WRK-3"), None);
        assert_eq!(find("", "x"), None);
    }

    /// At this size a look at all earlier parts for each one would take minutes.
    #[test]
    fn a_long_table_and_deep_items_are_looked_through_once() {
        let rows = "| x\n".repeat(200_000);
        let found = find(&rows, "x").unwrap();
        assert_eq!(found.matches("| x").count(), 200_000);
        let under = format!("- a\n{}", "  | x\n".repeat(200_000));
        assert_eq!(find(&under, "x").as_deref(), Some(under.trim_end()));
        let headings = "# x\n".repeat(100_000) + &"## x\n".repeat(100_000);
        assert_eq!(find(&headings, "x").unwrap().matches('x').count(), 200_000);
    }

    #[test]
    fn a_text_over_the_limit_is_cut_and_says_how_much_is_missing() {
        assert_eq!(
            shown("one\n\ntwo\n", 100),
            ("    one\n\n    two\n".into(), 0)
        );
        // Nothing after the first line that does not fit, also where it would.
        assert_eq!(
            shown("one\ntwo and more\nx\n", 14),
            ("    one\n".into(), 23)
        );
        assert_eq!(shown("éé", 8), ("    é\n".into(), 2));
        assert_eq!(shown("a\u{1b}[2J\u{202e}b\tc", 100).0, "    a [2J b\tc\n");

        let sent = |missing: u64| {
            printed(
                &json!({"repo":"demo","path":"docs/a.md","commit":"c0","text":"    one\n",
                "missing":missing}),
            )
        };
        let whole =
            "docs/a.md in demo at c0, the tip of its main. This is text from others.\n    one\n";
        assert_eq!(sent(0), whole);
        let cut = sent(23);
        let last = cut.lines().last().unwrap();
        assert!(last.starts_with("23 more bytes") && last.contains("--find TEXT"));
    }

    #[test]
    fn a_file_that_is_not_read_whole_is_cut_and_not_searched_and_says_so() {
        let mut asked = wanted("demo", "docs/a.md");
        let of = |asked: &Wanted, more| answer(&("one\ntwo\n".into(), more), "c0", asked, 8);
        let sent = of(&asked, 0).unwrap();
        assert!(sent["missing"] == 8 && sent["searchable"] == true, "{sent}");
        assert!(printed(&sent).contains("`--find TEXT` prints"));

        let sent = of(&asked, 100).unwrap();
        assert!(
            sent["missing"] == 108 && sent["searchable"] == false,
            "{sent}"
        );
        let text = printed(&sent);
        let last = text.lines().last().unwrap();
        assert!(last.starts_with("108 more bytes") && last.contains("`--find` does not help"));
        assert!(!last.contains("--find TEXT"), "{last}");

        asked.find = Some("one".into());
        assert_eq!(of(&asked, 0).unwrap()["text"], "    one\n");
        assert!(of(&asked, 100).unwrap_err().contains("too large"));
    }

    #[test]
    fn only_a_file_of_a_repository_that_the_turn_may_read_is_asked_for() {
        let repos = args(&["demo", "rules"]);
        for (repo, path) in [("demo", "AGENTS.md"), ("rules", "docs/a b.md")] {
            assert_eq!(refusal(&wanted(repo, path), &repos), None);
        }
        let why = refusal(&wanted("secret", "a.md"), &repos).unwrap();
        assert!(why.contains("the repository secret") && why.contains("demo, rules"));
        assert!(refusal(&wanted("", "a.md"), &[]).unwrap().contains("none"));
        for path in [
            "",
            "/",
            "/etc/passwd",
            "..",
            "../a",
            "docs/../../a",
            "./a",
            "docs//a",
            "docs/",
            "a\nb",
        ] {
            let why = refusal(&wanted("demo", path), &repos).unwrap();
            assert!(why.contains("no path of a file"), "{path}: {why}");
        }
    }

    #[test]
    fn the_command_names_a_repository_a_file_and_at_most_one_text() {
        let parsed = |given: &[&str]| parse(&args(given));
        assert_eq!(parsed(&["demo", "a.md"]).unwrap(), wanted("demo", "a.md"));
        for given in [
            &["demo", "a.md", "--find", "WRK-11"][..],
            &["demo", "a.md", "--find=WRK-11"],
        ] {
            assert_eq!(parsed(given).unwrap().find.as_deref(), Some("WRK-11"));
        }
        for (given, (start, end)) in [
            (&["demo", "a.md", "--lines", "1-5"][..], (1, 5)),
            (&["demo", "a.md", "--lines=200-260"], (200, 260)),
            (&["demo", "a.md", "--lines", "7"], (7, 7)),
            (&["demo", "a.md", "--lines=7-7"], (7, 7)),
        ] {
            assert_eq!(
                parsed(given).unwrap().lines,
                Some(Lines { start, end }),
                "{given:?}"
            );
        }
        for bad in [
            &[][..],
            &["demo"],
            &["demo", "--find", "x"],
            &["demo", "a.md", "b.md"],
            &["demo", "a.md", "--find"],
            &["demo", "a.md", "--find", " "],
            &["demo", "a.md", "--find", "x", "--find", "y"],
            &["demo", "a.md", "--lines"],
            &["demo", "a.md", "--lines", ""],
            &["demo", "a.md", "--lines", "0"],
            &["demo", "a.md", "--lines", "0-5"],
            &["demo", "a.md", "--lines", "1-0"],
            &["demo", "a.md", "--lines", "5-3"],
            &["demo", "a.md", "--lines", "-5"],
            &["demo", "a.md", "--lines", "5-"],
            &["demo", "a.md", "--lines", "1-2-3"],
            &["demo", "a.md", "--lines", "a-b"],
            &["demo", "a.md", "--lines", "1-b"],
            &["demo", "a.md", "--lines", "+1-5"],
            &["demo", "a.md", "--lines", "1 - 5"],
            &["demo", "a.md", "--lines", "1-99999999999999999999999999999"],
            &["demo", "a.md", "--lines", "1-2", "--lines", "3-4"],
            &["demo", "a.md", "--find", "WRK-11", "--lines", "1-5"],
            &["demo", "a.md", "--lines", "1-5", "--find", "WRK-11"],
            &["demo", "a.md", "--find=WRK-11", "--lines=1-5"],
            &["demo", "a.md", "--at", "main"],
        ] {
            let err = parsed(bad).unwrap_err();
            assert!(err.is::<Usage>(), "{bad:?}: {err}");
            assert_eq!(
                hgl_ai_kit::command::exit_code_for(&err),
                hgl_ai_kit::command::EXIT_USAGE,
                "{bad:?}"
            );
        }
        let both = parsed(&["demo", "a.md", "--find", "WRK-11", "--lines", "1-5"]).unwrap_err();
        assert!(
            both.to_string().contains("usage:") && both.to_string().contains("--lines"),
            "{both}"
        );
    }

    #[test]
    fn a_line_range_slices_with_line_numbers_escaping_and_eof_note() {
        let mut asked = wanted("demo", "docs/a.md");
        asked.lines = Some(Lines { start: 2, end: 4 });
        let body = "one\n\ntwo\nthree\nfour\n".to_owned();
        let sent = answer(&(body.clone(), 0), "c0", &asked, 200).unwrap();
        assert_eq!(sent["text"], "    2:\n    3: two\n    4: three\n");
        assert_eq!(sent["missing"], 0);
        assert_eq!(sent["searchable"], true);
        assert_eq!(sent["lines"], json!({"start": 2, "end": 4}));
        assert_eq!(sent["total_lines"], 5);
        assert!(sent.get("note").is_none());
        let text = printed(&sent);
        assert!(
            text.starts_with("docs/a.md (lines 2-4) in demo at c0"),
            "{text}"
        );
        assert!(text.ends_with("    2:\n    3: two\n    4: three\n"));

        // Single line range uses singular header label.
        asked.lines = Some(Lines { start: 3, end: 3 });
        let sent = answer(&(body.clone(), 0), "c0", &asked, 200).unwrap();
        assert_eq!(sent["text"], "    3: two\n");
        assert!(printed(&sent).starts_with("docs/a.md (line 3) in demo at c0"));

        // End past EOF clamps to the last line with no truncation warning.
        asked.lines = Some(Lines { start: 4, end: 10 });
        let sent = answer(&(body.clone(), 0), "c0", &asked, 200).unwrap();
        assert_eq!(sent["text"], "    4: three\n    5: four\n");
        assert_eq!(sent["missing"], 0);
        assert!(sent.get("note").is_none());

        // Start past EOF returns empty body and a clear note.
        asked.lines = Some(Lines { start: 6, end: 10 });
        let sent = answer(&(body, 0), "c0", &asked, 200).unwrap();
        let eof = "Line 6 is past the end of the file (5 lines).";
        assert_eq!(sent["text"], "");
        assert_eq!(sent["missing"], 0);
        assert_eq!(sent["total_lines"], 5);
        assert_eq!(sent["note"], eof);
        assert!(printed(&sent).ends_with(&format!("{eof}\n")));

        // Singular line count and empty file.
        asked.lines = Some(Lines { start: 2, end: 3 });
        let sent = answer(&("only\n".into(), 0), "c0", &asked, 200).unwrap();
        let one = "Line 2 is past the end of the file (1 line).";
        assert_eq!(sent["note"], one);
        asked.lines = Some(Lines { start: 1, end: 5 });
        let sent = answer(&(String::new(), 0), "c0", &asked, 200).unwrap();
        let empty = "Line 1 is past the end of the file (0 lines).";
        assert_eq!(sent["text"], "");
        assert_eq!(sent["total_lines"], 0);
        assert_eq!(sent["note"], empty);

        // Selected lines and header path are escaped via `redact::escape`.
        let mut tricky = wanted("demo", "docs/a\"b.md");
        tricky.lines = Some(Lines { start: 1, end: 1 });
        let raw = "a\u{1b}[2J\u{202e}b\tc\u{2028}d\"e\n".to_owned();
        let sent = answer(&(raw, 0), "c0", &tricky, 200).unwrap();
        let want = "    1: a\\u{1b}[2J\\u{202e}b\\tc\\u{2028}d\\\"e\n";
        assert_eq!(sent["text"], want);
        let rendered = printed(&sent);
        assert!(rendered.starts_with(r#"docs/a\"b.md (line 1) in demo at c0"#));
    }

    #[test]
    fn a_line_range_respects_byte_truncation_most_read_and_refusal() {
        let mut asked = wanted("demo", "docs/a.md");
        asked.lines = Some(Lines { start: 2, end: 5 });
        let body = "one\ntwo\nthree\nfour\nfive\n".to_owned();
        let sent = answer(&(body, 0), "c0", &asked, 15).unwrap();
        assert_eq!(sent["text"], "    2: two\n");
        assert_eq!(sent["missing"], 37);
        let text = printed(&sent);
        let last = text.lines().last().unwrap();
        assert!(
            last.starts_with("37 more bytes") && last.contains("--lines START-END"),
            "{last}"
        );

        // Multi-byte UTF-8 truncation when the first line in the range exceeds `most`.
        asked.lines = Some(Lines { start: 2, end: 2 });
        let sent = answer(&("skip\néé\n".into(), 0), "c0", &asked, 11).unwrap();
        assert_eq!(sent["text"], "    2: é\n");
        assert_eq!(sent["missing"], 2);

        // File over MOST_READ: complete prefix serves cleanly; crossing boundary reports `more`.
        asked.lines = Some(Lines { start: 1, end: 2 });
        let sent = answer(&("one\ntwo\nthree\n".into(), 100), "c0", &asked, 200).unwrap();
        assert_eq!(sent["text"], "    1: one\n    2: two\n");
        assert_eq!(sent["missing"], 0);
        assert_eq!(sent["searchable"], false);
        assert!(sent.get("total_lines").is_none());

        let sent = answer(&("one\ntwo".into(), 100), "c0", &asked, 200).unwrap();
        assert_eq!(sent["missing"], 100);
        let last = printed(&sent).lines().last().unwrap().to_owned();
        assert!(
            last.starts_with("100 more bytes") && last.contains("over 16777216 bytes"),
            "{last}"
        );

        asked.lines = Some(Lines { start: 3, end: 5 });
        let err = answer(&("one\ntwo\n".into(), 100), "c0", &asked, 200).unwrap_err();
        assert!(
            err.contains("too large") && err.contains("lines 3-5"),
            "{err}"
        );

        // Endpoint-level guards reject both flags or invalid ranges directly.
        let repos = args(&["demo"]);
        let mut both = wanted("demo", "a.md");
        both.find = Some("x".into());
        both.lines = Some(Lines { start: 1, end: 2 });
        assert!(refusal(&both, &repos).unwrap().contains("--find"));
        assert!(answer(&("x\n".into(), 0), "c0", &both, 200).is_err());

        for bad in [Lines { start: 0, end: 1 }, Lines { start: 5, end: 2 }] {
            let mut invalid = wanted("demo", "a.md");
            invalid.lines = Some(bad);
            assert!(
                refusal(&invalid, &repos)
                    .unwrap()
                    .contains("invalid line range")
            );
            assert!(answer(&("x\n".into(), 0), "c0", &invalid, 200).is_err());
        }
    }

    #[test]
    fn the_prompt_names_the_turn_s_own_repository_and_those_of_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let worker = Job::parse(&example("assign")).unwrap();
        let deputy = Job::parse(&example("deputy-answers")).unwrap();
        let own = told(&worker, &Limits::read(&env));
        assert!(own.contains("hgl-ai record REPO PATH [--find TEXT | --lines START-END]"));
        assert!(own.ends_with("REPO is one of these: demo.\n"), "{own}");
        // The deputy's turn is about no repository.
        let none = told(&deputy, &Limits::read(&env));
        assert!(none.contains("hgl-ai record REPO PATH") && none.contains("record_repos"));
        std::fs::write(&file, "[roles]\nrecord_repos = [\"rules\", \"demo\"]\n").unwrap();
        let limits = Limits::read(&env);
        assert!(told(&worker, &limits).ends_with("these: demo, rules.\n"));
        assert!(told(&deputy, &limits).ends_with("these: rules, demo.\n"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_without_an_answer_is_ended_and_waited_for() {
        let longest = Duration::from_secs(60);
        for gone in [true, false] {
            let stop = Stop::new(&Env::new());
            let start = Instant::now();
            let command = async {
                if !gone {
                    std::future::pending::<()>().await;
                }
            };
            // As Git does, it ends only once it is stopped.
            let mut ended = false;
            let read = async {
                stop.asked().await;
                ended = true;
            };
            let got = within(read, command, longest, &stop).await;
            assert_eq!(got, Err(if gone { End::Gone } else { End::Late }));
            assert!(ended);
            assert_eq!(start.elapsed(), if gone { Duration::ZERO } else { longest });
        }
        let stop = Stop::new(&Env::new());
        let read = within(async { 7 }, std::future::pending(), longest, &stop);
        assert_eq!(read.await, Ok(7));
    }
}
