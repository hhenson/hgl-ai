//! `hgl-ai issues`: what the adaptor is asked of the issues by hand or in a seat's turn. It
//! reads its copy (`req.forge.find`) and writes on the forge (`req.forge.write`; [`write`]).
//! In a turn it goes by the turn's relay, like every command of the kit, and the bridge
//! gives the version of the request.
use crate::{
    adaptor::{FindFigures, HttpFigures, WriteFigures},
    schema,
    text::plain,
};
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
use hgl_ai_kit::{
    Answer, Clock as _, Draft, Hub, Reply, State, Time, UtcClock,
    clock::{parse_stamp, utc_stamp},
    command::{self, Command, Ctx, Done, Usage, WithValue},
    hub::relay::RELAY_ENV,
    settings,
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    io::{BufRead, Write},
};

mod write;

const FIND: &str = "req.forge.find";
const FIND_WAIT_HINT: &str = "[forge.find] answer_wait_s: see the health of forge, and ask again";

const TEXT: &str = "usage: hgl-ai issues find WORDS... [--repo R] [--open|--closed] [--label L]
                          [--without L] [--from D] [--to D] [--limit N] [--after NEXT]
                          [--count] [--json]
       hgl-ai issues list --repo R [--open|--closed] [--label L] [--without L] [--from D]
                          [--to D] [--limit N] [--after NEXT] [--count]
                          [--sort number|updated] [--reverse] [--json]
       hgl-ai issues show REPO#N [--after NEXT] [--tail N] [--comments-only] [--json]
       hgl-ai issues new --repo R --title T --body-file F [--label L] [--key K] [--json]
       hgl-ai issues comment REPO#N --body-file F [--key K] [--json]
       hgl-ai issues label REPO#N add|remove NAME [--thread ID] [--key K] [--json]
       hgl-ai issues close REPO#N --reason-file F [--key K] [--json]
find finds issues and pull requests by their titles, texts and comments, the newest first.
Each word must be there, in any order, also inside a longer word; words in quotes are one
phrase. list gives the issues of a repository, the open ones unless --closed is given, by
their numbers. Both give those with every --label and with no --without. --count prints how
many issues are in the page (N+ where there are more, or {\"count\":N,\"more\":bool,\"after\":...}
with --json). On list, --sort number|updated sorts the returned page (lowest number or newest
change first), and --reverse reverses the order; neither can be used with --count. show gives
one with its text and its comments; --tail N keeps only the newest N comments (cannot be used
with --after), and --comments-only omits the issue text. --repo, --label and --without can be
given more than once, but new takes one --repo. D is a day of this machine, YYYY-MM-DD, or a
time, YYYYMMDDTHHMMSSZ: --from and --to go by the last change, and --to a day has that day
too. F can be - for standard input.
Each write has a key, by which it is made once. It is printed on standard error before the
write is sent: where a run is stopped or gets no answer, the same command with that --key
asks again, and makes nothing twice.
A label that lowers the risk needs the --thread of the owner's direction.";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// `at` as a stamp: one as it is, or a day of the zone `zone`, `days` after it begins.
fn stamp(zone: &impl TimeZone, flag: &str, at: &str, days: i64) -> Result<String> {
    if parse_stamp(at).is_some() {
        return Ok(at.to_owned());
    }
    let day = NaiveDate::parse_from_str(at, "%Y-%m-%d").ok();
    let time = day.filter(|_| at.len() == 10).and_then(|day| {
        day.checked_add_signed(Duration::days(days))?
            .and_hms_opt(0, 0, 0)
    });
    // Where the clocks go forward at midnight, the next hour.
    let time = time.and_then(|t| {
        let next = t.checked_add_signed(Duration::hours(1))?;
        let of = |t| zone.from_local_datetime(&t).earliest();
        of(t).or_else(|| of(next))
    });
    let time = time.ok_or_else(|| {
        usage(format!(
            "{flag} {at:?} is neither a day, YYYY-MM-DD, nor a time, YYYYMMDDTHHMMSSZ"
        ))
    })?;
    Ok(utc_stamp(time.with_timezone(&Utc)))
}

/// What the command line has.
struct Given<'a> {
    words: Vec<&'a str>,
    flags: Vec<(&'a str, &'a str)>,
}

impl<'a> Given<'a> {
    /// `bare` take no value, `one` have one, and `many` can come more than once.
    fn read(args: &[&'a str], bare: &[&str], one: &[&str], many: &[&str]) -> Result<Self> {
        let (mut words, mut flags) = (Vec::new(), Vec::<(&str, &str)>::new());
        let mut rest = args.iter();
        while let Some(&arg) = rest.next() {
            if !arg.starts_with("--") {
                words.push(arg);
                continue;
            }
            if ![bare, one, many].iter().any(|all| all.contains(&arg)) {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            if !many.contains(&arg) && flags.iter().any(|(flag, _)| *flag == arg) {
                return Err(usage(format!("{arg} is given twice")));
            }
            let value = match bare.contains(&arg) {
                true => "",
                false => *rest
                    .next()
                    .ok_or_else(|| usage(format!("{arg} needs a value")))?,
            };
            flags.push((arg, value));
        }
        Ok(Self { words, flags })
    }

    fn all(&self, flag: &str) -> Vec<&'a str> {
        let own = self.flags.iter().filter(|(name, _)| *name == flag);
        own.map(|(_, value)| *value).collect()
    }

    fn one(&self, flag: &str) -> Option<&'a str> {
        self.all(flag).first().copied()
    }

    fn need(&self, flag: &str) -> Result<&'a str> {
        self.one(flag)
            .ok_or_else(|| usage(format!("{flag} is missing")))
    }

    /// The one state that is asked for.
    fn state(&self) -> Result<Option<&'static str>> {
        match (self.one("--open"), self.one("--closed")) {
            (Some(_), Some(_)) => Err(usage("give one of --open and --closed")),
            (Some(_), None) => Ok(Some("open")),
            (None, Some(_)) => Ok(Some("closed")),
            (None, None) => Ok(None),
        }
    }

    /// The fields that a search and a list both have.
    fn bounds(&self, zone: &impl TimeZone) -> Result<Value> {
        let mut body = json!({});
        for (flag, field, days) in [("--from", "from", 0), ("--to", "to", 1)] {
            if let Some(at) = self.one(flag) {
                body[field] = json!(stamp(zone, flag, at, days)?);
            }
        }
        if let Some(n) = self.one("--limit") {
            let n: u64 = n
                .parse()
                .map_err(|_| usage(format!("--limit {n:?} is no number")))?;
            body["limit"] = json!(n);
        }
        if let Some(after) = self.one("--after") {
            body["after"] = json!(after);
        }
        let repos = self.all("--repo");
        if !repos.is_empty() {
            body["repos"] = json!(repos);
        }
        for (flag, field) in [("--label", "labels"), ("--without", "without_labels")] {
            let labels = self.all(flag);
            if !labels.is_empty() {
                body[field] = json!(labels);
            }
        }
        Ok(body)
    }
}

/// `REPO#N`.
fn issue(word: &str) -> Result<(&str, u64)> {
    let parts = word.split_once('#');
    let parts = parts.and_then(|(repo, n)| Some((repo, n.parse::<u64>().ok()?)));
    parts.ok_or_else(|| usage(format!("{word:?} is not an issue, REPO#N")))
}

/// How `issues list` orders the returned page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sort {
    Number,
    Updated,
}

/// How `issues find`, `issues list`, and `issues show` render the returned result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum View {
    #[default]
    Default,
    Count,
    Sorted(Option<Sort>, bool),
    Show(Option<usize>, bool),
}

/// One request, whole, before the hub is reached.
pub(crate) struct Asked {
    pub kind: &'static str,
    pub v: u32,
    pub body: Value,
    pub view: View,
}

impl Asked {
    fn new(kind: &'static str, v: u32, body: Value) -> Result<Self> {
        let id = format!("{kind}.v{v}");
        if !schema::accepts(&id, &body) {
            return Err(usage(format!("the arguments do not match {id}")));
        }
        Ok(Self {
            kind,
            v,
            body,
            view: View::Default,
        })
    }

    fn with_view(mut self, view: View) -> Self {
        self.view = view;
        self
    }
}

/// What a command takes from where it runs.
pub(crate) struct Place<'a, Z> {
    pub zone: &'a Z,
    pub now: Time,
    /// The text of a file, or of standard input for `-`.
    pub read: &'a mut dyn FnMut(&str) -> Result<String>,
}

pub(crate) fn parse<Z: TimeZone>(args: &[&str], place: &mut Place<'_, Z>) -> Result<Asked> {
    match args {
        ["issues", "find", rest @ ..] => find(rest, place.zone),
        ["issues", "list", rest @ ..] => list(rest, place.zone),
        ["issues", "show", rest @ ..] => show(rest),
        ["issues", op, rest @ ..] => write::parse(op, rest, place),
        _ => Err(usage("issues needs a command")),
    }
}

fn find(args: &[&str], zone: &impl TimeZone) -> Result<Asked> {
    let bare = ["--open", "--closed", "--count"];
    let one = ["--from", "--to", "--limit", "--after"];
    let many = ["--repo", "--label", "--without"];
    let given = Given::read(args, &bare, &one, &many)?;
    let words = given.words.iter().map(|word| {
        // An argument of several words came in the quotes of the shell.
        match word.contains(char::is_whitespace) && !word.contains('"') {
            true => format!("\"{word}\""),
            false => (*word).to_owned(),
        }
    });
    let words: Vec<String> = words.collect();
    if words.is_empty() {
        return Err(usage("find needs a word to look for"));
    }
    let mut body = given.bounds(zone)?;
    body["words"] = json!(words.join(" "));
    if let Some(state) = given.state()? {
        body["state"] = json!(state);
    }
    let view = if given.one("--count").is_some() {
        View::Count
    } else {
        View::Default
    };
    Ok(Asked::new(FIND, 2, body)?.with_view(view))
}

fn list(args: &[&str], zone: &impl TimeZone) -> Result<Asked> {
    let bare = ["--open", "--closed", "--count", "--reverse"];
    let one = ["--from", "--to", "--limit", "--after", "--sort"];
    let many = ["--repo", "--label", "--without"];
    let given = Given::read(args, &bare, &one, &many)?;
    if let Some(word) = given.words.first() {
        return Err(usage(format!("unexpected argument {word:?}")));
    }
    let sort = match given.one("--sort") {
        None => None,
        Some("number") => Some(Sort::Number),
        Some("updated") => Some(Sort::Updated),
        Some(other) => {
            let msg = format!("--sort {other:?} is not number or updated");
            return Err(usage(msg));
        }
    };
    let count = given.one("--count").is_some();
    let reverse = given.one("--reverse").is_some();
    if count && (sort.is_some() || reverse) {
        return Err(usage("--count cannot be used with --sort or --reverse"));
    }
    given.need("--repo")?;
    let mut body = given.bounds(zone)?;
    // A list is of one state.
    body["state"] = json!(given.state()?.unwrap_or("open"));
    let view = if count {
        View::Count
    } else if sort.is_some() || reverse {
        View::Sorted(sort, reverse)
    } else {
        View::Default
    };
    Ok(Asked::new(FIND, 2, body)?.with_view(view))
}

fn show(args: &[&str]) -> Result<Asked> {
    let bare = ["--comments-only"];
    let one = ["--after", "--tail"];
    let given = Given::read(args, &bare, &one, &[])?;
    let after = given.one("--after");
    if after.is_some_and(|v| v.starts_with('-')) {
        return Err(usage("--after needs a value"));
    }
    let [word] = given.words[..] else {
        return Err(usage("show needs one issue, REPO#N"));
    };
    let tail = match given.one("--tail") {
        None => None,
        Some(n) => {
            let parsed = n.parse::<usize>().ok();
            let valid = parsed.filter(|&v| v > 0 && !n.starts_with('+'));
            let msg = format!("--tail {n:?} must be a positive integer");
            Some(valid.ok_or_else(|| usage(msg))?)
        }
    };
    if tail.is_some() && after.is_some() {
        return Err(usage("--tail cannot be used with --after"));
    }
    let (repo, number) = issue(word)?;
    let mut body = json!({ "issue": { "repo": repo, "number": number } });
    if let Some(after) = after {
        body["after"] = json!(after);
    }
    let comments_only = given.one("--comments-only").is_some();
    let view = if tail.is_some() || comments_only {
        View::Show(tail, comments_only)
    } else {
        View::Default
    };
    Ok(Asked::new(FIND, 2, body)?.with_view(view))
}

fn time(at: &Value) -> String {
    let at = at.as_str().unwrap_or_default();
    parse_stamp(at).map_or_else(
        || plain(at, false),
        |at| at.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

/// The labels of a row, where its answer has them.
fn labels(row: &Value) -> String {
    let all = row["labels"].as_array().into_iter().flatten();
    let all: Vec<_> = all.filter_map(Value::as_str).collect();
    match all.is_empty() {
        true => String::new(),
        false => format!("  [{}]", all.join(", ")),
    }
}

/// `REPO#N  STATE  TITLE  [LABELS]`
fn head(row: &Value) -> String {
    let word = |field: &str| row[field].as_str().unwrap_or_default();
    let head = format!(
        "{}#{}  {}  {}{}",
        word("repo"),
        row["issue"],
        word("state"),
        word("title"),
        labels(row)
    );
    plain(&head, false)
}

/// One issue. Each line of others' text is set in, so that none looks like one of ours.
fn shown(issue: &Value) -> String {
    let mut s = format!(
        "{}\nOpened {}, last changed {}\n",
        head(issue),
        time(&issue["created_at"]),
        time(&issue["updated_at"])
    );
    for text in issue["texts"].as_array().into_iter().flatten() {
        let mut line = match text["comment"].as_u64() {
            Some(id) => format!("comment {id}"),
            None => "text".into(),
        };
        if let Some(by) = text["by"].as_str() {
            line.push_str(&format!(" by {}", plain(by, false)));
        }
        if text["at"].is_string() {
            line.push_str(&format!(", {}", time(&text["at"])));
        }
        s.push_str(&format!("\n{line}:\n"));
        let body = plain(text["text"].as_str().unwrap_or_default(), true);
        for line in body.lines() {
            s.push_str(format!("    {line}").trim_end());
            s.push('\n');
        }
        if text["goes_on"] == true {
            s.push_str("(it is cut here and goes on in the next part)\n");
        }
    }
    s.push('\n');
    s
}

/// The lines after an answer's rows or count: pagination, freshness and withheld repositories.
fn footer(v: &Value, s: &mut String) {
    if let Some(next) = v["next"].as_str() {
        let next = plain(next, false);
        s.push_str(&format!("There is more: the same with --after {next}\n"));
    }
    if v["filling"] == true {
        s.push_str("The copy of the issues is still being filled, so some can be missing.\n");
    } else {
        s.push_str(&format!("As of {}\n", time(&v["as_of"])));
    }
    let withheld = v["withheld"].as_array().into_iter().flatten();
    let withheld: Vec<_> = withheld.filter_map(Value::as_str).collect();
    if !withheld.is_empty() {
        let names = plain(&withheld.join(", "), false);
        s.push_str(&format!(
            "Not searched, since they are private or not known to be public: {names}\n"
        ));
    }
}

/// What a person reads of an answer. The text is others' words.
fn printed(v: &Value) -> String {
    let mut s = v.get("issue").map(shown).unwrap_or_default();
    for row in v["issues"].as_array().into_iter().flatten() {
        s.push_str(&format!("{}  {}\n", time(&row["updated_at"]), head(row)));
        for hit in row["hits"].as_array().into_iter().flatten() {
            let part = |field: &str| hit[field].as_str().unwrap_or_default();
            let place = match hit["comment"].as_u64() {
                Some(id) => format!("comment {id}"),
                None => "text".into(),
            };
            let line = format!(
                "{place}: {}[{}]{}",
                part("before"),
                part("hit"),
                part("after")
            );
            s.push_str(&format!("    {}\n", plain(&line, false)));
        }
    }
    if s.is_empty() {
        s.push_str("nothing found\n");
    }
    footer(v, &mut s);
    s
}

/// What a person and `--json` get for `--count`.
fn counted(v: &Value) -> Done {
    let count = v["issues"].as_array().map_or(0, Vec::len);
    let next = v["next"].as_str();
    let more = next.is_some();
    let mut out = json!({ "count": count, "more": more });
    if let Some(after) = next {
        out["after"] = json!(after);
    }
    if let Some(as_of) = v["as_of"].as_str() {
        out["as_of"] = json!(as_of);
    }
    if v["filling"] == true {
        out["filling"] = json!(true);
    }
    let withheld = v["withheld"].as_array().into_iter().flatten();
    let withheld: Vec<_> = withheld.filter_map(Value::as_str).collect();
    if !withheld.is_empty() {
        out["withheld"] = json!(withheld);
    }
    let suffix = if more { "+" } else { "" };
    let mut text = format!("{count}{suffix}\n");
    footer(v, &mut text);
    Done::new(out, text)
}

/// Sort the returned page of `issues` deterministically before rendering.
fn sort_issues(value: &mut Value, sort: Option<Sort>, reverse: bool) {
    fn num(v: &Value) -> u64 {
        v["issue"].as_u64().unwrap_or(0)
    }
    fn repo(v: &Value) -> &str {
        v["repo"].as_str().unwrap_or_default()
    }
    fn updated(v: &Value) -> &str {
        v["updated_at"].as_str().unwrap_or_default()
    }
    let Some(issues) = value.get_mut("issues").and_then(Value::as_array_mut) else {
        return;
    };
    let compare = |a: &Value, b: &Value, sort: Sort| {
        let ord = match sort {
            Sort::Number => (num(a), repo(a)).cmp(&(num(b), repo(b))),
            Sort::Updated => (updated(b), num(b), repo(a)).cmp(&(updated(a), num(a), repo(b))),
        };
        if reverse { ord.reverse() } else { ord }
    };
    match sort {
        Some(sort) => issues.sort_by(|a, b| compare(a, b, sort)),
        None if reverse => issues.reverse(),
        None => {}
    }
}

/// Filter `issue.texts` according to `--tail` and `--comments-only`.
fn filter_show(value: &mut Value, tail: Option<usize>, comments_only: bool) {
    let Some(issue) = value.get_mut("issue") else {
        return;
    };
    let Some(texts) = issue.get_mut("texts").and_then(Value::as_array_mut) else {
        return;
    };
    let all = std::mem::take(texts);
    let (mut body, mut comments): (Vec<Value>, Vec<Value>) = all
        .into_iter()
        .partition(|entry| entry["comment"].as_u64().is_none());
    if comments_only {
        body.clear();
    }
    if let Some(n) = tail {
        let drop = comments.len().saturating_sub(n);
        comments.drain(..drop);
    }
    body.extend(comments);
    *texts = body;
}

fn append_text(target: &mut Value, part: &Value) {
    let prev = target["text"].as_str().unwrap_or_default();
    let next = part["text"].as_str().unwrap_or_default();
    let mut combined = String::with_capacity(prev.len() + next.len());
    combined.push_str(prev);
    combined.push_str(next);
    target["text"] = json!(combined);
}

struct TailBuffer {
    tail: usize,
    comments_only: bool,
    body: Option<Value>,
    comments: VecDeque<Value>,
    goes_on: bool,
    in_body: bool,
}

impl TailBuffer {
    fn new(tail: usize, comments_only: bool) -> Self {
        Self {
            tail,
            comments_only,
            body: None,
            comments: VecDeque::new(),
            goes_on: false,
            in_body: false,
        }
    }

    fn push_page(&mut self, page_texts: Vec<Value>) {
        for mut entry in page_texts {
            let flag = entry.as_object_mut().and_then(|m| m.remove("goes_on"));
            let more = flag == Some(Value::Bool(true));
            let is_comment = entry["comment"].as_u64().is_some();
            let merged = match (self.goes_on, self.in_body, is_comment) {
                (true, true, false) => {
                    if let Some(prev) = self.body.as_mut() {
                        append_text(prev, &entry);
                    }
                    true
                }
                (true, false, true) => match self.comments.back_mut() {
                    Some(prev) if prev["comment"] == entry["comment"] => {
                        append_text(prev, &entry);
                        true
                    }
                    _ => false,
                },
                _ => false,
            };
            if !merged {
                self.push_entry(entry, is_comment);
            }
            self.goes_on = more;
        }
    }

    fn push_entry(&mut self, entry: Value, is_comment: bool) {
        if is_comment {
            self.in_body = false;
            if self.tail == 0 {
                return;
            }
            if self.comments.len() == self.tail {
                self.comments.pop_front();
            }
            self.comments.push_back(entry);
        } else {
            self.in_body = true;
            if !self.comments_only {
                self.body = Some(entry);
            }
        }
    }

    fn into_texts(self) -> Vec<Value> {
        let cap = usize::from(self.body.is_some()) + self.comments.len();
        let mut out = Vec::with_capacity(cap);
        if let Some(body) = self.body {
            out.push(body);
        }
        out.extend(self.comments);
        out
    }
}

fn rendered(mut value: Value, view: View) -> Done {
    match view {
        View::Count => counted(&value),
        View::Default => {
            let text = printed(&value);
            Done::new(value, text)
        }
        View::Sorted(sort, reverse) => {
            sort_issues(&mut value, sort, reverse);
            let text = printed(&value);
            Done::new(value, text)
        }
        View::Show(tail, comments_only) => {
            filter_show(&mut value, tail, comments_only);
            let text = printed(&value);
            Done::new(value, text)
        }
    }
}

/// What came of a request.
enum Came {
    Done(Value),
    /// Its body and the reason.
    Refused(Value, anyhow::Error),
}

/// Send it, and wait for its reply.
async fn send(hub: &dyn Hub, asked: &Asked, wait: u32, limit: &str) -> Result<Came> {
    let until = hub.clock().now() + Duration::seconds(wait.into());
    let draft = Draft::new(asked.kind, asked.body.clone()).v(asked.v);
    let reply = match hub.request(draft, until).await? {
        Answer::Reply(m) => m,
        Answer::NoAnswer { id } => {
            bail!("no answer to {} in time ({limit})", plain(&id, false))
        }
    };
    let (id, reply) = Reply::of(&reply.body).context("invalid reply")?;
    if reply.state == State::Refused {
        let value = reply.body(&id);
        let reason = reply.with_reason().reason.unwrap_or_default();
        let why = plain(&format!("{reason} ({id})"), false);
        let why = anyhow!("refused: {why}");
        return Ok(Came::Refused(value, why));
    }
    let value = reply.value.context("a reply with no result")?;
    Ok(Came::Done(value))
}

async fn ask_show_tail(
    hub: &dyn Hub,
    mut asked: Asked,
    tail: usize,
    comments_only: bool,
    wait: u32,
) -> Result<Done> {
    let mut buffer = TailBuffer::new(tail, comments_only);
    let mut seen = BTreeSet::new();
    let mut filling = false;
    loop {
        let mut page = match send(hub, &asked, wait, FIND_WAIT_HINT).await? {
            Came::Done(value) => value,
            Came::Refused(value, why) => return Err(WithValue::new(why, value).into()),
        };
        let next = page["next"].as_str().map(str::to_owned);
        if seen.is_empty() && next.is_none() {
            return Ok(rendered(page, asked.view));
        }
        if page["filling"] == true {
            filling = true;
        }
        let page_texts = page
            .get_mut("issue")
            .and_then(|issue| issue.get_mut("texts"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        buffer.push_page(page_texts);
        match next {
            Some(cursor) => {
                if !seen.insert(cursor.clone()) {
                    bail!("repeated pagination cursor from forge");
                }
                asked.body["after"] = json!(cursor);
            }
            None => {
                if filling {
                    page["filling"] = json!(true);
                }
                if let Some(texts) = page.get_mut("issue").and_then(|i| i.get_mut("texts")) {
                    *texts = Value::Array(buffer.into_texts());
                }
                let text = printed(&page);
                return Ok(Done::new(page, text));
            }
        }
    }
}

/// Ask it, each kind for its own time. `err` is told the key of a write before it is sent.
pub(crate) async fn ask(
    hub: &dyn Hub,
    asked: Asked,
    caller: &Caller,
    err: &mut dyn Write,
) -> Result<Done> {
    if asked.kind == write::KIND {
        return write::ask(hub, asked, caller.write.limit_s, err).await;
    }
    let wait = caller.find.answer_wait_s;
    if let View::Show(Some(tail), comments_only) = asked.view {
        return ask_show_tail(hub, asked, tail, comments_only, wait).await;
    }
    let mut fields = ["labels", "without_labels"].into_iter();
    let filtered = fields.any(|field| asked.body.get(field).is_some());
    match send(hub, &asked, wait, FIND_WAIT_HINT).await? {
        Came::Done(value) => {
            let mut rows = value["issues"].as_array().into_iter().flatten();
            if filtered && rows.any(|row| row.get("labels").is_none()) {
                bail!(
                    "the answer is not filtered by --label and --without: the bridge of this \
                     turn asks in version 1, which does not have them. Ask without them"
                );
            }
            Ok(rendered(value, asked.view))
        }
        Came::Refused(value, why) => Err(WithValue::new(why, value).into()),
    }
}

/// What the command reads of `[forge]`, which on most machines is not the adaptor's.
#[derive(Default)]
pub(crate) struct Caller {
    find: FindFigures,
    write: WriteFigures,
}

/// What `[forge]` can have: the fields of the adaptor's `Settings`.
const KEYS: [&str; 25] = [
    "hub",
    "url",
    "events",
    "ready",
    "refused",
    "secret_file",
    "token_file",
    "api_base",
    "owner",
    "repositories",
    "main_branch",
    "landing_settings",
    "review_bot",
    "http",
    "override",
    "risk",
    "read",
    "tier",
    "landed",
    "decided",
    "write",
    "receipt",
    "find",
    "comparison",
    "standby",
];

impl Caller {
    /// In a turn there may be no host file, and nobody there can put a wrong one right: the
    /// defaults hold then. Anywhere else what is wrong with the file is an error.
    fn read(ctx: &Ctx) -> Result<Self> {
        let read = || -> Result<Self> {
            let file = ctx.host_file()?;
            let text = std::fs::read_to_string(&file);
            let text = text.with_context(|| format!("reading {}", file.display()))?;
            let all: BTreeMap<String, IgnoredAny> = settings::parse_at(&text, &file, "forge")?;
            if let Some(key) = all.keys().find(|key| !KEYS.contains(&key.as_str())) {
                bail!("[forge] of the host file has the unknown key {key:?}");
            }
            #[derive(Default, Deserialize)]
            #[serde(default)]
            struct Own {
                http: HttpFigures,
                find: FindFigures,
                write: WriteFigures,
            }
            let Own { http, find, write } = settings::parse_at(&text, &file, "forge")?;
            let http = http.valid()?;
            Ok(Self {
                find: find.valid()?,
                write: write.valid_for(http.timeout_s)?,
            })
        };
        match ctx.env.contains_key(OsStr::new(RELAY_ENV)) {
            true => Ok(read().unwrap_or_default()),
            false => read(),
        }
    }
}

/// The text of a file that a command names.
fn read_text(file: &str, stdin: &mut dyn BufRead) -> Result<String> {
    let limit = command::MAX_REQUEST_BYTES;
    if file == "-" {
        return command::read_bounded(stdin, "standard input", limit);
    }
    let read = std::fs::File::open(file).with_context(|| format!("opening {file}"))?;
    command::read_bounded(read, file, limit)
}

pub struct Issues;

impl Command for Issues {
    fn unit(&self) -> &str {
        "forge"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> Result<Done> {
        self.run_with_io(ctx, &mut std::io::empty(), &mut std::io::sink())
    }

    fn run_with_io(
        &self,
        ctx: &Ctx,
        stdin: &mut dyn BufRead,
        _out: &mut dyn Write,
    ) -> Result<Done> {
        if ctx.request.is_some() {
            return Err(usage("issues takes no --request"));
        }
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let asked = parse(
            &args,
            &mut Place {
                zone: &Local,
                now: UtcClock.now(),
                read: &mut |file| read_text(file, stdin),
            },
        )?;
        let caller = Caller::read(ctx)?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub = command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?));
                ask(hub.await?.as_ref(), asked, &caller, &mut std::io::stderr()).await
            })
    }
}

#[cfg(test)]
mod tests;
