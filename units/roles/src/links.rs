//! What a message of the deputy rests on (hgl-ai#3962; design/v3/9-chat.md, "The deputy").
//! A link to a record is of one that this turn read through its bridge, or that stands in
//! the thread. A link into a repository is checked for its target alone: a file read in a
//! checkout does not pass through the bridge.
use crate::{
    ask::names_thread,
    base, check_head,
    child::Stop,
    job::{Job, build_id, matches},
    limits::Limits,
    lines::REPO,
    redact::single_line,
    relay::{FIND, THREADS},
};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

/// The documents that are of the one issue or pull request that they name.
const OF_ISSUE: [&str; 5] = [
    "doc.state.task.",
    "doc.state.thread.",
    "doc.state.timeline.",
    "doc.state.pr.",
    "doc.forge.",
];
const FORMS: &str = "TO is `repo#n`, the name of a document, the ID of a thread, a build or a \
     test run, a whole commit ID, or an address on the forge";

/// The names of the records that the turn has read, or that stand in its thread.
#[derive(Default)]
pub struct Reads(RefCell<BTreeSet<String>>);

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

/// The one name of the record `to`, if that is the name of one. It is asked of every word
/// of a thread, so a pattern comes after what is cheap.
fn key(to: &str) -> Option<String> {
    let run = |id: &str| id.len() == 22 && build_id(id);
    let id = ["doc.owner.thread.", "doc.builder.build.", "doc.tester.run."]
        .iter()
        .find_map(|doc| to.strip_prefix(*doc))
        .unwrap_or(to);
    if names_thread(id) || run(id) || check_head(id).is_ok() {
        return Some(id.into());
    }
    if to.starts_with("doc.") {
        let doc = r"^doc\.[a-z][a-z0-9-]*(\.[A-Za-z0-9_=-]+)*$";
        return matches(to, doc).then(|| to.into());
    }
    let (repo, n) = to.rsplit_once('#')?;
    // The forge does not tell the cases of a repository's name apart.
    (matches(repo, REPO) && matches(n, r"^[1-9][0-9]{0,18}$")).then(|| to.to_lowercase())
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

fn target(limits: &Limits, to: &str) -> Result<Target, String> {
    if let Some(key) = key(to) {
        return Ok(Target::Record(key));
    }
    let plain = to.split(['?', '#']).next().unwrap_or_default();
    let Some((repo, rest)) = limits.placed(plain).filter(|(repo, _)| matches(repo, REPO)) else {
        if address(to) {
            // No read brings a page of another place: only the thread can have it.
            return Ok(Target::Record(to.into()));
        }
        if to.starts_with('#') {
            return Err("it names no repository. Write it as `repo#n`".into());
        }
        return Err(format!("it names no record. {FORMS}"));
    };
    let parts: Vec<_> = rest.split('/').filter(|part| !part.is_empty()).collect();
    let (commit, file) = match parts[..] {
        ["issues" | "pulls" | "pull", n, ..] => {
            let issue = key(&format!("{repo}#{n}"));
            return issue
                .map(Target::Record)
                .ok_or_else(|| "it names no issue".into());
        }
        [] => (None, &[][..]),
        ["src" | "raw", "branch", "main", ..] => (None, &parts[3..]),
        ["blob" | "tree" | "raw", "main", ..] => (None, &parts[2..]),
        ["src" | "raw", "commit", commit, ..] => (Some(commit), &parts[3..]),
        ["commit", commit] => (Some(commit), &[][..]),
        ["blob" | "tree" | "raw", commit, ..] => (Some(commit), &parts[2..]),
        _ => {
            return Err(
                "expected an issue, a pull request, a commit, or a file on `main` or at a commit"
                    .into(),
            );
        }
    };
    if commit.is_some_and(|commit| check_head(commit).is_err()) {
        return Err("expected `main` or a whole commit ID in it".into());
    }
    let file = file.join("/");
    let file = decoded(&file).ok_or("its path cannot be read")?;
    Ok(Target::Repository {
        repo: repo.into(),
        commit: commit.map(str::to_owned),
        file: Some(file).filter(|file| !file.is_empty()),
    })
}

impl Reads {
    fn add(&self, name: impl Into<String>) {
        self.0.borrow_mut().insert(name.into());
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
        self.messages(seat, &record["messages"]);
        for change in record["changes"].as_array().into_iter().flatten() {
            self.numbered(change);
        }
        for decision in record["decisions"].as_array().into_iter().flatten() {
            self.field(&decision["issue"]);
            self.field(&decision["replaces"]["thread"]);
            self.field(&decision["replaced_by"]["thread"]);
        }
    }

    /// What the turn begins with: the thread, its record and the note.
    pub fn begin(&self, j: &Job) {
        if let Some(own) = crate::said::thread(j) {
            self.add(own);
        }
        if let Some(thread) = &j.owner_thread {
            self.thread(&j.seat["name"], &thread.record);
        }
        for item in j.items() {
            self.words(&item.note["body"]["text"]);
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
        self.commits(value);
        if OF_ISSUE.iter().any(|of| doc.starts_with(*of)) {
            self.numbered(value);
        }
        if doc.starts_with("doc.state.day.") {
            self.rows(value["lines"].as_array().into_iter().flatten());
        }
        if doc.strip_prefix("doc.owner.thread.") == crate::said::thread(j) {
            self.thread(&j.seat["name"], value);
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
                if value["thread"].as_str() == crate::said::thread(j) {
                    self.messages(&j.seat["name"], &value["messages"]);
                }
            }
            // A log that went with its task has no bytes.
            Some("req.builder.log" | "req.tester.log") if value.get("gone").is_none() => {
                self.field(&asked["body"]["id"]);
            }
            _ => {}
        }
    }

    fn records(&self, limits: &Limits) -> BTreeSet<String> {
        let names = self.0.borrow();
        let records = names.iter().filter_map(|name| match target(limits, name) {
            Ok(Target::Record(key)) => Some(key),
            _ => None,
        });
        records.collect()
    }
}

/// Whether each link of `body` may stand, or why which of them may not.
pub async fn check(j: &Job, stop: &Stop, body: &Value) -> Result<(), String> {
    let limits = Limits::read(&stop.env);
    let records = j.reads.records(&limits);
    let mut fetched = BTreeMap::new();
    let mut bad = Vec::new();
    for link in body["links"].as_array().into_iter().flatten() {
        let to = link["to"].as_str().unwrap_or_default();
        let checked = match target(&limits, to) {
            Ok(Target::Record(key)) if records.contains(&key) => Ok(()),
            Ok(Target::Record(_)) => {
                Err("this turn has not read it, and it does not stand in the thread".into())
            }
            Ok(Target::Repository { repo, commit, file }) => {
                let at = (repo, commit);
                if !fetched.contains_key(&at) {
                    let got = match limits.clone_url(&at.0) {
                        Ok(url) => base::fetch(&url, at.1.as_deref(), stop.clone())
                            .await
                            .map_err(|e| e.to_string()),
                        Err(why) => Err(why),
                    };
                    fetched.insert(at.clone(), got);
                }
                match (&fetched[&at], file) {
                    (Err(why), _) => Err(format!(
                        "its target was not found: {}",
                        single_line(why, 200)
                    )),
                    (Ok(got), Some(file)) => match got.has(&file) {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(format!("there is no `{file}` at {}", got.commit)),
                        Err(e) => Err(single_line(&e.to_string(), 200)),
                    },
                    (Ok(_), None) => Ok(()),
                }
            }
            Err(why) => Err(why),
        };
        if let Err(why) = checked {
            bad.push(format!("--link {to}: {why}"));
        }
    }
    if bad.is_empty() {
        return Ok(());
    }
    Err(format!(
        "nothing was sent. {}. Read the record with a command of this turn or leave the link \
         out, and send the message again",
        bad.join(". ")
    ))
}

#[cfg(test)]
#[path = "links/tests.rs"]
mod tests;
