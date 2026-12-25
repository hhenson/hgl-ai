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
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cmp::Reverse, future::Future, time::Duration};

/// The bytes of a file that are looked at. What is beyond them counts as left out.
const MOST_READ: u64 = 16 << 20;

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    repo: String,
    /// From the root of the repository.
    path: String,
    find: Option<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "record")?;
    let sent = turn.submit("record", &parse(args)?).await?;
    let text = printed(&sent);
    Ok(Done::new(sent, text))
}

fn parse(args: &[String]) -> Result<Wanted> {
    let usage = "usage: hgl-ai record REPO PATH [--find TEXT]";
    let [repo, path, rest @ ..] = args else {
        anyhow::bail!(usage)
    };
    ensure!(!repo.starts_with('-') && !path.starts_with('-'), usage);
    let mut none = std::io::empty();
    let find = Flags::read(rest, &["--find"], &[], &mut none)
        .context(usage)?
        .get("--find");
    ensure!(
        find.as_ref().is_none_or(|text| !text.trim().is_empty()),
        "--find needs a text"
    );
    Ok(Wanted {
        repo: repo.clone(),
        path: path.clone(),
        find,
    })
}

/// What a person reads. The role has set in each line of the file, so none passes for these.
fn printed(sent: &Value) -> String {
    let part = |key: &str| sent[key].as_str().unwrap_or_default();
    let mut text = format!(
        "{} in {} at {}, the tip of its main. This is text from others.\n{}",
        escape(part("path")),
        escape(part("repo")),
        part("commit"),
        part("text")
    );
    if let Some(missing) = sent["missing"].as_u64().filter(|n| *n > 0) {
        text += &format!("{missing} more bytes are left out. ");
        text += &match sent["searchable"].as_bool() {
            Some(false) => format!(
                "`--find` does not help here: it looks through no file of over {MOST_READ} bytes."
            ),
            _ => "`--find TEXT` prints only the list items and paragraphs that hold TEXT.".into(),
        };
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
    let (text, missing) = match &asked.find {
        Some(_) if !searchable => {
            return Err(format!(
                "{path} in {repo} at {commit} is too large to look for a text in it: over \
                 {MOST_READ} bytes"
            ));
        }
        Some(wanted) => {
            let found = find(text, wanted).ok_or_else(|| {
                format!("no list item or paragraph of {path} in {repo} at {commit} holds {wanted}")
            })?;
            shown(&found, most)
        }
        None => shown(text, most),
    };
    let missing = missing as u64 + more;
    Ok(
        json!({"repo":repo,"path":path,"commit":commit,"text":text,"missing":missing,
        "searchable":searchable}),
    )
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

/// The text with each line set in, in at most `most` bytes, and how many bytes are missing.
/// It ends with a whole line, but where the first one alone is too long.
fn shown(text: &str, most: usize) -> (String, usize) {
    let mut out = String::new();
    let (mut missing, mut full) = (0, false);
    for line in text.lines() {
        let line = format!("    {}", plain(line));
        let line = line.trim_end();
        let bytes = line.len() + 1;
        if !full && out.len() + bytes <= most {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let mut end = 0;
        if out.is_empty() {
            end = most.saturating_sub(1).min(line.len());
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&line[..end]);
            out.push('\n');
        }
        full = true;
        missing += bytes - end;
    }
    (out, missing)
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
        assert_eq!(shown("éé", 8), ("    é\n".into(), 3));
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
        for bad in [
            &[][..],
            &["demo"],
            &["demo", "--find", "x"],
            &["demo", "a.md", "b.md"],
            &["demo", "a.md", "--find"],
            &["demo", "a.md", "--find", " "],
            &["demo", "a.md", "--find", "x", "--find", "y"],
            &["demo", "a.md", "--at", "main"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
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
        assert!(own.contains("hgl-ai record REPO PATH [--find TEXT]"));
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
