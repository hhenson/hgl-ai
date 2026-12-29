//! What a message of the deputy rests on (hgl-ai#3962; design/v3/9-chat.md, "The deputy").
//! A link to a record is of one that this turn read through its bridge, or that stands in
//! the thread. A link into a repository is checked for its target alone: a file read in a
//! checkout does not pass through the bridge.
use crate::{
    ask::names_thread,
    base, check_head,
    child::Stop,
    job::Job,
    limits::{FORGE_ANSWER, Limits},
    redact::{escape, redact, single_line},
    relay::{FIND, THREADS},
};
use regex::Regex;
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use url::Url;

/// The documents that are of the one issue or pull request that they name.
const OF_ISSUE: [&str; 5] = [
    "doc.state.task.",
    "doc.state.thread.",
    "doc.state.timeline.",
    "doc.state.pr.",
    "doc.forge.",
];
const BUILD: &str = "doc.builder.build.";
const TEST: &str = "doc.tester.run.";
const FORMS: &str = "TO is `repo#n`, the name of a document, the ID of a thread, a build or a \
     test run, a whole commit ID, or an address on the forge";

/// Bytes of a refusal as the endpoint shows it, which cuts it at 1024. The rest is for the
/// count of what is left out.
const REFUSAL: usize = 960;
/// What a repository's address has first where it is to an issue, a commit or a file. Another
/// page of it is none that can be checked.
const CHECKED: [&str; 10] = [
    "issues", "pulls", "pull", "commit", "src", "raw", "blob", "tree", "blame", "media",
];

/// Each is asked of every word of a thread, so it is compiled once.
fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern")
}
static ISSUE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}#[1-9][0-9]{0,18}$"));
static REPO: LazyLock<Regex> = LazyLock::new(|| pattern(crate::lines::REPO));
static DOC: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^doc\.[a-z][a-z0-9-]*(\.[A-Za-z0-9_=-]+)*$"));
/// The ID of a build or of a test run.
static RUN: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{6}$"));

/// The names of the records that the turn has read, or that stand in its thread.
#[derive(Default)]
pub struct Reads {
    names: RefCell<BTreeSet<String>>,
    /// Where the turn has no thread of its own: what stands in each one that the run read. It
    /// counts for a message in that thread alone.
    within: RefCell<BTreeMap<String, BTreeSet<String>>>,
}

/// Where a link goes.
#[derive(Debug, PartialEq)]
enum Target {
    /// The one name of a record, whichever of its names the link has.
    Record(String),
    /// A commit of `repo`, else the tip of its `main`, and a file or a directory there.
    Repository {
        repo: String,
        commit: Option<String>,
        file: Option<String>,
    },
}

fn address(to: &str) -> bool {
    to.starts_with("https://") || to.starts_with("http://")
}

/// The one name of the record `to`, if that is the name of one. The ID of a build or a test
/// run alone does not say which of the two it is, so it stays as it is ([`stands`]).
fn key(to: &str) -> Option<String> {
    if ISSUE.is_match(to) {
        // The forge does not tell the cases of a repository's name apart.
        return Some(to.to_lowercase());
    }
    let thread = to.strip_prefix("doc.owner.thread.").unwrap_or(to);
    if names_thread(thread) {
        return Some(thread.into());
    }
    let named = RUN.is_match(to) || check_head(to).is_ok() || DOC.is_match(to);
    named.then(|| to.into())
}

/// Whether the record `key` is one of `records`.
fn stands(records: &BTreeSet<String>, key: &str) -> bool {
    let of = |doc: &str| records.contains(&format!("{doc}{key}"));
    records.contains(key) || (RUN.is_match(key) && (of(BUILD) || of(TEST)))
}

/// The text of a part of an address, without its `%XX`.
fn decoded(part: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let mut rest = part.as_bytes();
    while let [first, more @ ..] = rest {
        rest = more;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let hex = std::str::from_utf8(more.get(..2)?).ok()?;
        bytes.push(u8::from_str_radix(hex, 16).ok()?);
        rest = &more[2..];
    }
    String::from_utf8(bytes).ok()
}

fn web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Whether two addresses have one host and, on the web, one port, where [`Url::port`] leaves
/// out the one that the scheme has anyway. A dot at the end of the name makes no other host.
fn one_host(forge: &Url, other: &Url) -> bool {
    let name = |url: &Url| {
        let name = url.host_str().unwrap_or_default();
        name.trim_end_matches('.').to_ascii_lowercase()
    };
    name(forge) == name(other) && (!web(forge) || forge.port() == other.port())
}

/// The repository of the forge that the address `url` is in, and what follows it there, both
/// of `path`, its decoded path. None: it is of another place, or of another page of the forge.
fn placed<'a>(
    limits: &Limits,
    url: &Url,
    path: &'a str,
) -> Result<Option<(&'a str, &'a str)>, String> {
    let forge = limits.forge().and_then(|url| url.split_once("{repo}"));
    let Some((before, after)) = forge else {
        return Ok(None);
    };
    let Some(forge) = Url::parse(before).ok().filter(|f| one_host(f, url)) else {
        return Ok(None);
    };
    if web(&forge) && forge.scheme() != url.scheme() {
        // Another service, though it may well lead to the forge.
        return Err(format!("write it with {}://", forge.scheme()));
    }
    if path.contains("//") {
        return Err("its path cannot be read: a part of it is empty".into());
    }
    if !matches!(after, "" | "/" | ".git" | ".git/") {
        return Ok(None);
    }
    let start = decoded(forge.path()).ok_or("[roles] clone_url has a path that cannot be read")?;
    let Some((given, rest)) = path.split_at_checked(start.len()) else {
        return Ok(None);
    };
    if given != start {
        // The forge may take both for one, and only the one that is set can be looked up.
        return match given.eq_ignore_ascii_case(&start) {
            true => Err(format!("write it with {before} as it is here")),
            false => Ok(None),
        };
    }
    Ok(Some(rest.split_once('/').unwrap_or((rest, ""))))
}

fn target(limits: &Limits, to: &str) -> Result<Target, String> {
    if let Some(key) = key(to) {
        return Ok(Target::Record(key));
    }
    if to.starts_with('#') {
        return Err("it names no repository. Write it as `repo#n`".into());
    }
    if !address(to) {
        return Err(format!("it names no record. {FORMS}"));
    }
    let plain = to.split(['?', '#']).next().unwrap_or_default();
    let whole = decoded(plain).ok_or("its path cannot be read")?;
    if whole.contains('\\') || whole.split('/').any(|part| matches!(part, "." | "..")) {
        return Err("its path has a `.`, a `..` or a backslash. Write the address in full".into());
    }
    // Everything below is asked of the address as a browser takes it, so that no other way to
    // write it gets past.
    let url = Url::parse(to).map_err(|e| format!("it is no address: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("write it without a user".into());
    }
    let path = decoded(url.path()).ok_or("its path cannot be read")?;
    let Some((repo, rest)) = placed(limits, &url, &path)?.filter(|(repo, _)| REPO.is_match(repo))
    else {
        // No read brings a page of another place: only the thread can have it.
        return Ok(Target::Record(to.into()));
    };
    let parts: Vec<_> = match rest {
        "" => Vec::new(),
        rest => rest.split('/').collect(),
    };
    let page = |first: &&str| !first.is_empty() && !CHECKED.contains(first);
    if parts.first().is_some_and(page) {
        // Such as a page of its wiki: only the thread can have it.
        return Ok(Target::Record(to.into()));
    }
    if path.matches('/').count() != url.path().matches('/').count() {
        return Err("its path has a `/` that is written as `%2F`".into());
    }
    let (commit, file) = match parts[..] {
        ["issues" | "pulls", n] => {
            let issue = key(&format!("{repo}#{n}"));
            return issue
                .map(Target::Record)
                .ok_or_else(|| "it names no issue".into());
        }
        [] => (None, &[][..]),
        ["src", "branch", "main", ..] => (None, &parts[3..]),
        ["src", "commit", commit, ..] => (Some(commit), &parts[3..]),
        ["commit", commit] => (Some(commit), &[][..]),
        _ => {
            return Err(
                "expected `issues/N`, `pulls/N`, `commit/ID`, `src/branch/main/PATH` or \
                 `src/commit/ID/PATH` after the repository"
                    .into(),
            );
        }
    };
    if commit.is_some_and(|commit| check_head(commit).is_err()) {
        return Err("expected `main` or a whole commit ID in it".into());
    }
    if file.contains(&"") {
        return Err("its path cannot be read: a part of it is empty".into());
    }
    let file = file.join("/");
    Ok(Target::Repository {
        repo: repo.into(),
        commit: commit.map(str::to_owned),
        file: Some(file).filter(|file| !file.is_empty()),
    })
}

impl Reads {
    fn add(&self, name: impl Into<String>) {
        self.names.borrow_mut().insert(name.into());
    }

    fn field(&self, name: &Value) {
        if let Some(name) = name.as_str() {
            self.add(name);
        }
    }

    /// The issue and the pull request that `of` names with its `repo`.
    fn numbered(&self, of: &Value) {
        let Some(repo) = of["repo"].as_str() else {
            return;
        };
        for n in ["issue", "number", "pr"] {
            if let Some(n) = of[n].as_u64() {
                self.add(format!("{repo}#{n}"));
            }
        }
    }

    /// The records that a text names.
    fn words(&self, text: &Value) {
        let apart = |c: char| c.is_whitespace() || "()<>[]{}\"'`*|,;".contains(c);
        for word in text.as_str().unwrap_or_default().split(apart) {
            let word = word.trim_end_matches(['.', ':', '!', '?']);
            if address(word) || key(word).is_some() {
                self.add(word);
            }
        }
    }

    /// The commits that a record names. A bare one names no repository in which it could be
    /// looked up.
    fn commits(&self, value: &Value) {
        match value {
            Value::String(s) if check_head(s).is_ok() => self.add(s),
            Value::Array(all) => all.iter().for_each(|v| self.commits(v)),
            Value::Object(all) => all.values().for_each(|v| self.commits(v)),
            _ => {}
        }
    }

    /// What messages of the turn's thread name. The deputy's own text was not checked, but
    /// its links were.
    fn messages(&self, seat: &Value, messages: &Value) {
        for m in messages.as_array().into_iter().flatten() {
            for link in m["links"].as_array().into_iter().flatten() {
                self.field(&link["to"]);
            }
            if m["sender"] != *seat {
                self.words(&m["body"]);
            }
        }
    }

    /// What the record of the turn's thread names.
    fn thread(&self, seat: &Value, record: &Value) {
        for part in ["title", "issue", "context", "question", "reason", "example"] {
            self.words(&record[part]);
        }
        self.words(&record["answer"]["text"]);
        self.words(&record["answer"]["note"]);
        for option in record["options"].as_array().into_iter().flatten() {
            self.words(&option["line"]);
            self.words(&option["consequence"]);
        }
        self.messages(seat, &record["messages"]);
        for change in record["changes"].as_array().into_iter().flatten() {
            self.numbered(change);
            self.words(&change["what"]);
        }
        for decision in record["decisions"].as_array().into_iter().flatten() {
            if decision["by"] != *seat {
                self.words(&decision["line"]);
            }
            self.field(&decision["issue"]);
            self.field(&decision["replaces"]["thread"]);
            self.field(&decision["replaced_by"]["thread"]);
        }
    }

    /// Let `take` add what the run read in `thread`: to all that the turn read where it is the
    /// turn's own, and apart where the turn has none.
    fn stood(&self, j: &Job, thread: &str, take: impl FnOnce(&Reads)) {
        match crate::deputy::thread(j) {
            Some(own) if own == thread => take(self),
            Some(_) => {}
            None => {
                let there = Reads::default();
                take(&there);
                let mut within = self.within.borrow_mut();
                let names = within.entry(thread.into()).or_default();
                names.extend(there.names.into_inner());
            }
        }
    }

    /// What the turn begins with: the thread, its record and the note.
    pub fn begin(&self, j: &Job) {
        if let Some(own) = crate::deputy::thread(j) {
            self.add(own);
        }
        if let Some(thread) = &j.owner_thread {
            // The record of a thread that a wake only names is apart, as one that was read.
            let id = thread.record["id"].as_str().unwrap_or_default();
            self.stood(j, id, |to| {
                to.add(id);
                to.thread(&j.seat["name"], &thread.record);
            });
        }
        for item in j.items() {
            let body = &item.note["body"];
            self.words(&body["text"]);
            // An event that woke the turn is what its message is about.
            self.words(&body["event"]["title"]);
            self.field(&body["event"]["link"]);
        }
    }

    /// Rows of a search of the threads: a thread, or a line of the day with what it is of.
    pub fn rows<'a>(&self, rows: impl IntoIterator<Item = &'a Value>) {
        for row in rows {
            self.field(&row["id"]);
            self.field(&row["thread"]);
            self.numbered(row);
            if let Some(day) = row["day"].as_str() {
                self.add(format!("doc.state.day.{day}"));
            }
        }
    }

    fn document(&self, j: &Job, doc: &str, value: &Value) {
        self.add(doc);
        if let Some(thread) = doc.strip_prefix("doc.owner.thread.") {
            // It has the deputy's own text too.
            self.stood(j, thread, |to| to.thread(&j.seat["name"], value));
            return;
        }
        self.commits(value);
        if OF_ISSUE.iter().any(|of| doc.starts_with(*of)) {
            self.numbered(value);
        }
    }

    /// Take what the bridge answered, in `line`, to an operation of the run.
    pub fn reply(&self, j: &Job, operation: &str, asked: &Value, line: &[u8]) {
        let Ok(reply) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let ok = &reply["ok"];
        let value = &ok["value"];
        if operation == "read" {
            if let Some(doc) = asked["doc"].as_str().filter(|_| !value.is_null()) {
                self.document(j, doc, value);
            }
            return;
        }
        // A list gives names, and none of what they hold.
        if operation != "send" || ok["state"] != "done" {
            return;
        }
        let all = |part: &str| value[part].as_array().into_iter().flatten();
        match asked["kind"].as_str() {
            Some(FIND) => {
                all("issues").for_each(|issue| self.numbered(issue));
                self.numbered(&value["issue"]);
            }
            Some(THREADS) => {
                self.rows(all("threads").chain(all("days")));
                self.field(&value["thread"]);
                if let Some(thread) = value["thread"].as_str() {
                    let said = &value["messages"];
                    self.stood(j, thread, |to| to.messages(&j.seat["name"], said));
                }
            }
            // A log that went with its task has no bytes.
            Some(log @ ("req.builder.log" | "req.tester.log")) if value.get("gone").is_none() => {
                let of = if log == "req.builder.log" {
                    BUILD
                } else {
                    TEST
                };
                if let Some(id) = asked["body"]["id"].as_str() {
                    self.add(format!("{of}{id}"));
                }
            }
            _ => {}
        }
    }

    /// The records that a message in `thread` may link.
    fn records(&self, limits: &Limits, thread: Option<&str>) -> BTreeSet<String> {
        let (names, within) = (self.names.borrow(), self.within.borrow());
        let there = thread.and_then(|id| within.get(id)).into_iter().flatten();
        let records = names
            .iter()
            .chain(there)
            .filter_map(|name| match target(limits, name) {
                Ok(Target::Record(key)) => Some(key),
                _ => None,
            });
        records.collect()
    }
}

/// What a run writes for the link of the event that woke it. The link itself can have a `=`,
/// where `--link` ends it, or a quote of the shell.
pub const EVENT: &str = "event";

/// The link of the event that woke the turn, as the note has it. With no page for it the
/// notifier gives the event's kind and ID, which is neither a record nor an address.
fn event(j: &Job) -> Option<&str> {
    let item = j.items().first().filter(|_| j.woken())?;
    item.note["body"]["event"]["link"].as_str().map(str::trim)
}

/// Put the event's link in the place of each [`EVENT`] in the links of `body`.
pub fn name_event(j: &Job, body: &mut Value) {
    let links = body.get_mut("links").and_then(Value::as_array_mut);
    let (Some(event), Some(links)) = (event(j), links) else {
        return;
    };
    for link in links.iter_mut().filter(|link| link["to"] == EVENT) {
        link["to"] = event.into();
    }
}

/// Whether each link of `body`, a message in `thread`, may stand, or why which of them may not.
pub async fn check(j: &Job, stop: &Stop, thread: Option<&str>, body: &Value) -> Result<(), String> {
    let limits = Limits::read(&stop.env);
    let records = j.reads.records(&limits, thread);
    let mut fetched = BTreeMap::new();
    let mut bad = Vec::new();
    for link in body["links"].as_array().into_iter().flatten() {
        let to = link["to"].as_str().unwrap_or_default();
        // A message has its masks by now.
        if event(j).is_some_and(|event| redact(event) == to) {
            continue;
        }
        let checked = match target(&limits, to) {
            Ok(Target::Record(key)) if stands(&records, &key) => Ok(()),
            Ok(Target::Record(_)) => {
                Err("this turn has not read it, and it does not stand in the thread".into())
            }
            Ok(Target::Repository { repo, commit, file }) => {
                let at = (repo, commit);
                if !fetched.contains_key(&at) {
                    let got = match limits.clone_url(&at.0) {
                        Ok(url) => {
                            base::fetch(&url, at.1.as_deref(), stop.clone(), Some(&FORGE_ANSWER))
                                .await
                                .map_err(|e| e.to_string())
                        }
                        Err(why) => Err(why),
                    };
                    fetched.insert(at.clone(), got);
                }
                match (&fetched[&at], file) {
                    (Err(why), _) => Err(format!("its target was not found: {why}")),
                    (Ok(got), Some(file)) => match got.has(&file) {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(format!("there is no `{file}` at {}", got.commit)),
                        Err(e) => Err(e.to_string()),
                    },
                    (Ok(_), None) => Ok(()),
                }
            }
            Err(why) => Err(why),
        };
        if let Err(why) = checked {
            let (to, why) = (clip(to, 120), clip(&why, 240));
            bad.push(format!("--link {to}: {why}."));
        }
    }
    if bad.is_empty() {
        return Ok(());
    }
    Err(refusal(&bad))
}

/// `text` masked, and cut so that it has at most `most` bytes and a mark once the endpoint
/// has escaped it. It is not escaped here: twice would double each backslash again.
fn clip(text: &str, most: usize) -> String {
    let text = redact(text);
    let mut size = 0;
    let over = text.char_indices().find(|(_, c)| {
        size += escape(&c.to_string()).len();
        size > most
    });
    match over {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// What to do comes first, and then as many of the bad links as fit.
fn refusal(bad: &[String]) -> String {
    let mut text = "nothing was sent. Read each record with a command of this turn or leave its \
                    link out, and send the message again."
        .to_owned();
    for (i, one) in bad.iter().enumerate() {
        let longer = format!("{text} {one}");
        if i > 0 && single_line(&longer, usize::MAX).len() > REFUSAL {
            text += &format!(" {} more links are refused.", bad.len() - i);
            break;
        }
        text = longer;
    }
    text
}

#[cfg(test)]
#[path = "links/tests.rs"]
mod tests;
