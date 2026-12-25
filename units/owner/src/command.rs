//! `hgl-ai thread`: `list` and `show` from v2's `crates/hgl-ai/src/cmd/owner.rs`, the
//! owner's words as the operator relays them, and the ways out ([`crate::way`]).
//! `reply` and `withdraw` are the asker's (the roles unit).

use std::{fs::File, io::Read as _, os::fd::AsFd as _};

use anyhow::{Context, Result, anyhow};
use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
use hgl_ai_kit::{
    Hub, Seat,
    clock::{parse_stamp, utc_stamp},
    command::{Done, MAX_REQUEST_BYTES, Usage, WithValue},
    hub::{is_id, is_repo, is_seat},
};
use serde_json::{Value, json};

use crate::{
    event::check_handle,
    links,
    model::{Decision, Thread, ThreadKind, check_id, day_title, issue_ref},
    old, schema,
    since::{MAX_NEXT_BYTES, Start},
    store,
    terminal::Words,
    way::{self, Order},
};

const TEXT: &str = "usage: hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
                          [--repo REPO] [--issue REPO#N] [--seat SEAT] [--decided] [--limit N | --count]
       hgl-ai thread show ID [--at MESSAGE [--before N] [--after N]]
       hgl-ai thread show ID [--tail N | --decisions-only]
       hgl-ai thread find [WORDS...] [--from D] [--to D] [--around D] [--project REPO] [--changed KIND]
                          [--decided] [--via page|slack|terminal] [--limit N] [--after NEXT]
       hgl-ai thread since [D | --after-file FILE] [--limit N]
       hgl-ai thread answer ID accept|reject|option LABEL|other [--body TEXT | --body-file FILE] [--note TEXT] [RELAY]
       hgl-ai thread say ID (--body TEXT | --body-file FILE) [RELAY]
       hgl-ai thread start --title TEXT (--body TEXT | --body-file FILE) [--seat SEAT] [--issue REPO#N] [RELAY]
       hgl-ai thread close ID [RELAY]
       hgl-ai thread accept ID PROPOSAL [--shown JSON] [RELAY]
       hgl-ai thread decline ID PROPOSAL [RELAY]
       hgl-ai thread decide ID --line TEXT [--issue REPO#N] [--replaces THREAD/DECISION] [--message MESSAGE] [RELAY]
       hgl-ai thread correct ID DECISION [--line TEXT] [--issue REPO#N] [RELAY]
       hgl-ai thread strike ID DECISION [RELAY]
       hgl-ai thread record --of owner|operator --body-file FILE [--day YYYY-MM-DD] [--left-out] [RELAY]
       hgl-ai thread import FILE [--dry-run]
       hgl-ai thread override [WAY ITEM --reason REASON ...]
       hgl-ai thread serve | health
The operator relays the owner's words with answer, say, start, close, accept,
decline, decide, correct and strike. `show` has the ids of decisions and proposals, and
with --json those of messages. --shown is the value that the card of a rule showed, null for
none; it is needed once such a card was shown again.
`show --tail` leaves out all messages but the newest N, and says how many. --decisions-only gives
the decisions in the thread's record and nothing else, with those struck or replaced marked.
`list` has the most urgent first, and --limit keeps the first N of those that match. --repo and
--issue go by the issue that a thread is linked to, --seat by the seat that asked or is talked to,
and --decided by a decision in its record that is neither struck nor replaced. --count prints only
how many match, and does not go with --limit.
`import` brings in v2's threads, as its `thread list --json` prints them, and old decisions.
`record` keeps words of the operator's terminal in the thread of their day, and tells no seat.
`find` finds each word also inside a longer one; words in quotes are one phrase. D is a day
of this machine, YYYY-MM-DD, or a time, YYYYMMDDTHHMMSSZ. --to a day has that day too.
`since` lists what was decided, changed and said in the threads from D on, or in the last 24
hours, and each open card on a rule. It prints nothing where there is nothing. FILE has `next`
of an earlier list, as --json gives it: the list is then of what that one did not have.
RELAY: [--user NAME] [--handle HANDLE] [--id ID]";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Serve,
    /// The settings in force. The service's own health is `req.owner.health`.
    Health,
    Ways,
    /// Asked of the unit, by the operator.
    Order(Order),
    /// A search, or the messages around a place: asked of the unit, which has the texts.
    Find(Order),
    /// What is new in the threads ([`crate::since`]), in so many lines at most.
    Since {
        start: Start,
        limit: Option<usize>,
    },
    /// What is old, a request for each row; or, dry, only what would come in.
    Import {
        rows: Vec<old::Row>,
        dry: bool,
    },
    /// Words of the terminal, asked too, and kept on this machine until they are recorded.
    Record(Words),
    List(Filter),
    Show {
        thread: String,
        part: Part,
    },
}

/// How much of a thread `show` gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Whole,
    /// All but the messages before the newest so many.
    Tail(usize),
    Decisions,
}

/// Which threads `list` gives: those that match all of it, the most urgent first.
#[derive(Debug, Default, PartialEq)]
pub struct Filter {
    open: bool,
    kind: Option<ThreadKind>,
    search: Option<String>,
    /// The repository of the thread's issue.
    repo: Option<String>,
    /// The thread's issue, `repo#n`.
    issue: Option<String>,
    /// The thread's seat, as it is written.
    seat: Option<String>,
    /// With a decision that holds.
    decided: bool,
    limit: Option<usize>,
    /// Give only how many match.
    count: bool,
}

impl Filter {
    fn has(&self, t: &Thread) -> bool {
        let of_repo = |repo: &str| {
            t.repo_issue()
                .is_some_and(|(of, _)| of.eq_ignore_ascii_case(repo))
        };
        let of_issue = |issue: &str| {
            let of = t.issue.as_deref().and_then(issue_ref);
            of.is_some_and(|of| of.eq_ignore_ascii_case(issue))
        };
        (!self.open || t.is_open())
            && self.kind.is_none_or(|k| t.kind == k)
            && self.search.as_deref().is_none_or(|q| t.matches(q))
            && self.repo.as_deref().is_none_or(of_repo)
            && self.issue.as_deref().is_none_or(of_issue)
            && self.seat.as_deref().is_none_or(|s| t.seat == s)
            && (!self.decided || t.decisions.iter().any(Decision::holds))
    }

    fn rows(&self, all: Vec<Thread>) -> Vec<Thread> {
        store::by_urgency(all)
            .into_iter()
            .filter(|t| self.has(t))
            .take(self.limit.unwrap_or(usize::MAX))
            .collect()
    }
}

/// The value of each flag given, once, and the words that are none.
struct Flags<'a> {
    words: Vec<&'a str>,
    values: Vec<(&'a str, &'a str)>,
}

impl<'a> Flags<'a> {
    fn read(args: &[&'a str], known: &[&str]) -> Result<Self> {
        Self::read_with(args, known, &[])
    }

    /// Those of `many` can be given more than once.
    fn read_with(args: &[&'a str], known: &[&str], many: &[&str]) -> Result<Self> {
        let (mut words, mut values) = (Vec::new(), Vec::<(&str, &str)>::new());
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            if !arg.starts_with("--") {
                words.push(arg);
                continue;
            }
            if !known.contains(&arg) && !many.contains(&arg) {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            if !many.contains(&arg) && values.iter().any(|(name, _)| *name == arg) {
                return Err(usage(format!("{arg} is given twice")));
            }
            let value = args
                .next()
                .ok_or_else(|| usage(format!("{arg} needs a value")))?;
            values.push((arg, value));
        }
        Ok(Self { words, values })
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        let found = self.values.iter().find(|(n, _)| *n == name);
        found.map(|(_, v)| *v)
    }

    fn all(&self, name: &str) -> Vec<&'a str> {
        let found = self.values.iter().filter(|(n, _)| *n == name);
        found.map(|(_, v)| *v).collect()
    }

    fn number(&self, name: &str) -> Result<Option<u64>> {
        let n = self.get(name).map(|n| {
            let bad = |_| usage(format!("{name} {n:?} is no number"));
            n.parse().map_err(bad)
        });
        n.transpose()
    }

    /// `--body`, or the text of `--body-file`, `-` for standard input.
    fn body(&self) -> Result<Option<String>> {
        let file = match (self.get("--body"), self.get("--body-file")) {
            (Some(_), Some(_)) => return Err(usage("--body and --body-file are two bodies")),
            (Some(text), None) => return Ok(Some(text.to_owned())),
            (None, None) => return Ok(None),
            (None, Some(file)) => file,
        };
        text_of(file).map(Some)
    }
}

/// Standard input. The kit's `main` holds the lock of [`std::io::Stdin`] while a command
/// runs, so a read through that would wait for ever.
fn stdin() -> std::io::Result<File> {
    Ok(File::from(std::io::stdin().as_fd().try_clone_to_owned()?))
}

/// The text of `file`, `-` for standard input; `None` where it is over `max` bytes.
fn text_up_to(file: &str, max: usize) -> Result<Option<String>> {
    let reader = match file {
        "-" => stdin(),
        path => File::open(path),
    };
    let mut bytes = Vec::new();
    reader
        .with_context(|| file.to_owned())?
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| file.to_owned())?;
    if bytes.len() > max {
        return Ok(None);
    }
    let text = String::from_utf8(bytes).with_context(|| file.to_owned())?;
    Ok(Some(text))
}

fn text_of(file: &str) -> Result<String> {
    text_up_to(file, MAX_REQUEST_BYTES)?
        .ok_or_else(|| anyhow!("{file} is over {MAX_REQUEST_BYTES} bytes"))
}

/// Read the arguments, whole, before the hub is reached.
pub fn parse(args: &[&str]) -> Result<Cmd> {
    // No words at all start the service. The front passes its group word on, and that
    // word alone is a usage error.
    if args.is_empty() {
        return Ok(Cmd::Serve);
    }
    let args = args.strip_prefix(&["thread"]).unwrap_or(args);
    let id = |id: &str| match check_id(id) {
        Ok(()) => Ok(id.to_owned()),
        Err(why) => Err(usage(why)),
    };
    match args {
        ["serve"] => Ok(Cmd::Serve),
        ["health"] => Ok(Cmd::Health),
        ["override"] => Ok(Cmd::Ways),
        ["override", rest @ ..] => Ok(Cmd::Order(way::parse(rest)?)),
        ["show", thread, rest @ ..] => show(id(thread)?, rest),
        ["find", rest @ ..] => find(rest, &Local),
        ["since", rest @ ..] => since(rest),
        ["list", rest @ ..] => list(rest),
        [
            verb @ ("answer" | "say" | "start" | "close" | "accept" | "decline" | "decide"
            | "correct" | "strike"),
            rest @ ..,
        ] => relay(verb, rest),
        ["record", rest @ ..] => {
            let left_out = rest.contains(&"--left-out");
            let rest: Vec<_> = rest
                .iter()
                .copied()
                .filter(|a| *a != "--left-out")
                .collect();
            record(&rest, left_out)
        }
        ["import", rest @ ..] => {
            let dry = rest.contains(&"--dry-run");
            let rest: Vec<_> = rest.iter().filter(|a| **a != "--dry-run").collect();
            let file = match rest[..] {
                [file] if *file == "-" || !file.starts_with("--") => *file,
                _ => return Err(usage("import needs one FILE, or - for standard input")),
            };
            let text = match file {
                "-" => stdin().and_then(std::io::read_to_string),
                path => std::fs::read_to_string(path),
            };
            let rows = old::rows(&text.with_context(|| file.to_owned())?);
            Ok(Cmd::Import { rows, dry })
        }
        ["reply" | "withdraw", ..] => Err(usage(
            "a reply or a withdrawal is the asking seat's, from its turn: `hgl-ai ask reply ID` or \
             `hgl-ai ask withdraw ID`",
        )),
        _ => Err(usage("no such command")),
    }
}

/// A control seat name, or a worker or topic seat as it is written (`<role|name>-<repo>#<issue>`).
fn valid_seat(s: &str) -> bool {
    if is_seat(s) {
        return true;
    }
    let Some((lhs, number)) = s.split_once('#') else {
        return false;
    };
    if number.starts_with(['0', '+']) {
        return false;
    }
    let Ok(issue) = number.parse::<u64>() else {
        return false;
    };
    lhs.match_indices('-').any(|(i, _)| {
        let (head, repo) = (&lhs[..i], &lhs[i + 1..]);
        let worker = Seat::Worker {
            role: head.into(),
            repo: repo.into(),
            issue,
        };
        let topic = Seat::Topic {
            name: head.into(),
            repo: repo.into(),
            issue,
        };
        worker.check().is_ok() || topic.check().is_ok()
    })
}

fn list(args: &[&str]) -> Result<Cmd> {
    let (open, decided) = (args.contains(&"--open"), args.contains(&"--decided"));
    let (only, args): (Vec<_>, Vec<_>) = args.iter().copied().partition(|a| *a == "--count");
    if only.len() > 1 {
        return Err(usage("--count is given twice"));
    }
    let count_only = !only.is_empty();
    let args: Vec<_> = args
        .into_iter()
        .filter(|a| !["--open", "--decided"].contains(a))
        .collect();
    let known = [
        "--kind", "--search", "--repo", "--issue", "--seat", "--limit",
    ];
    let flags = Flags::read(&args, &known)?;
    if let [word, ..] = flags.words[..] {
        return Err(usage(format!("unexpected argument {word:?}")));
    }
    let repo = flags.get("--repo");
    if let Some(repo) = repo.filter(|r| !is_repo(r)) {
        return Err(usage(format!("--repo {repo:?} is no repository's name")));
    }
    let issue = flags.get("--issue");
    // As it is written, so neither `demo#012` nor `demo#+12`.
    if let Some(issue) = issue.filter(|i| issue_ref(i).as_deref() != Some(*i)) {
        return Err(usage(format!("--issue {issue:?} is not REPO#N")));
    }
    let seat = flags.get("--seat");
    if let Some(seat) = seat.filter(|s| !valid_seat(s)) {
        return Err(usage(format!("--seat {seat:?} is no seat's name")));
    }
    let limit = count(&flags, "--limit")?;
    if count_only && limit.is_some() {
        return Err(usage("--count and --limit do not go together"));
    }
    Ok(Cmd::List(Filter {
        open,
        kind: match flags.get("--kind") {
            Some(kind) => Some(kind.parse().map_err(usage)?),
            None => None,
        },
        search: flags.get("--search").map(str::to_owned),
        repo: repo.map(str::to_owned),
        issue: issue.map(str::to_owned),
        seat: seat.map(str::to_owned),
        decided,
        limit,
        count: count_only,
    }))
}

/// The number of the flag `name`, 1 or more.
fn count(flags: &Flags, name: &str) -> Result<Option<usize>> {
    match flags.number(name)? {
        Some(0) => Err(usage(format!("{name} is 1 or more"))),
        n => Ok(n.map(|n| usize::try_from(n).unwrap_or(usize::MAX))),
    }
}

/// The owner's words, marked as relayed.
fn relay(verb: &str, args: &[&str]) -> Result<Cmd> {
    let own: &[&str] = match verb {
        "answer" => &["--body", "--body-file", "--note"],
        "say" => &["--body", "--body-file"],
        "start" => &["--body", "--body-file", "--title", "--seat", "--issue"],
        "decide" => &["--line", "--issue", "--replaces", "--message"],
        "correct" => &["--line", "--issue"],
        "accept" => &["--shown"],
        _ => &[],
    };
    let known = [&["--user", "--handle", "--id"], own].concat();
    let flags = Flags::read(args, &known)?;
    let text = flags.body()?;
    // What the operator writes for the owner to read. The owner's own words go as they are.
    for flag in ["--title", "--line", "--issue"] {
        if let Some(line) = flags.get(flag) {
            links::check(line).map_err(|why| usage(format!("{flag}: {why}")))?;
        }
    }
    let mut body = json!({ "relayed": true, "user": flags.get("--user").unwrap_or("owner") });
    let mut set = |field: &str, v: Option<&str>| {
        if let Some(v) = v {
            body[field] = json!(v);
        }
    };
    if let Some(handle) = flags.get("--handle") {
        check_handle(handle).map_err(usage)?;
        set("handle", Some(handle));
    }
    let what = match (verb, &flags.words[..]) {
        ("answer", [id, choice, option @ ..]) => {
            match (*choice, option) {
                ("option", [label]) => set("option", Some(label)),
                ("accept" | "reject" | "other", []) => {}
                _ => return Err(usage("an answer is accept, reject, option LABEL or other")),
            }
            if (*choice == "other") != text.is_some() {
                return Err(usage("a body goes with `other`, and with it alone"));
            }
            set("id", Some(id));
            set("type", Some("answer"));
            set("choice", Some(choice));
            set("text", text.as_deref());
            set("note", flags.get("--note"));
            format!("answer {id}")
        }
        ("say", [id]) if text.is_some() => {
            set("id", Some(id));
            set("type", Some("owner_message"));
            set("body", text.as_deref());
            format!("say {id}")
        }
        ("start", []) if text.is_some() && flags.get("--title").is_some() => {
            set("type", Some("start"));
            for (flag, field) in [
                ("--title", "title"),
                ("--seat", "seat"),
                ("--issue", "issue"),
            ] {
                set(field, flags.get(flag));
            }
            set("body", text.as_deref());
            "start".into()
        }
        ("close", [id]) => {
            set("id", Some(id));
            set("type", Some("close"));
            format!("close {id}")
        }
        ("decide", [id]) if flags.get("--line").is_some() => {
            set("id", Some(id));
            set("type", Some("decide"));
            for (flag, field) in [
                ("--line", "line"),
                ("--issue", "issue"),
                ("--message", "message"),
            ] {
                set(field, flags.get(flag));
            }
            if let Some(older) = flags.get("--replaces") {
                let (thread, decision) = older
                    .split_once('/')
                    .ok_or_else(|| usage(format!("--replaces {older:?} is not THREAD/DECISION")))?;
                body["replaces"] = json!({ "thread": thread, "id": decision });
            }
            format!("decide {id}")
        }
        ("accept" | "decline", [id, proposal]) => {
            set("id", Some(id));
            set("type", Some(verb));
            set("proposal", Some(proposal));
            if let Some(shown) = flags.get("--shown") {
                body["shown"] = serde_json::from_str(shown)
                    .map_err(|_| usage(format!("--shown {shown:?} is not JSON")))?;
            }
            format!("{verb} {id} {proposal}")
        }
        ("correct" | "strike", [id, decision]) => {
            set("id", Some(id));
            set("type", Some(verb));
            set("decision", Some(decision));
            set("line", flags.get("--line"));
            set("issue", flags.get("--issue"));
            format!("{verb} {id} {decision}")
        }
        _ => return Err(usage(format!("{verb}: wrong arguments"))),
    };
    let contract = match verb {
        "accept" | "decline" => "req.owner.answer.v2",
        _ => "req.owner.answer.v1",
    };
    if !schema::accepts(contract, &body) {
        return Err(usage(format!("{what} does not match {contract}")));
    }
    let id = flags.get("--id").map(str::to_owned);
    let order = Order {
        kind: "req.owner.answer",
        what,
        id,
        body,
    };
    Ok(Cmd::Order(order.checked()?))
}

/// `at` as a stamp: one as it is, or a day of the zone `zone`, `hours` after it begins.
fn stamp(zone: &impl TimeZone, flag: &str, at: &str, hours: i64) -> Result<String> {
    if parse_stamp(at).is_some_and(|t| utc_stamp(t) == at) {
        return Ok(at.to_owned());
    }
    let day = NaiveDate::parse_from_str(at, "%Y-%m-%d").ok();
    let day = day.filter(|_| at.len() == 10);
    let time = day.and_then(|day| {
        day.and_hms_opt(0, 0, 0)?
            .checked_add_signed(Duration::hours(hours))
    });
    // Where the clocks go forward at that hour, the next one.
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

/// A search. A day is one of the zone `zone`.
fn find(args: &[&str], zone: &impl TimeZone) -> Result<Cmd> {
    let decided = args.contains(&"--decided");
    let args: Vec<_> = args.iter().copied().filter(|a| *a != "--decided").collect();
    let known = ["--from", "--to", "--around", "--via", "--limit", "--after"];
    let flags = Flags::read_with(&args, &known, &["--project", "--changed"])?;
    let mut body = json!({});
    // An argument of several words came in the quotes of the shell.
    let words =
        flags.words.iter().map(
            |w| match w.contains(char::is_whitespace) && !w.contains('"') {
                true => format!("\"{w}\""),
                false => (*w).to_owned(),
            },
        );
    let words: Vec<String> = words.collect();
    if !words.is_empty() {
        body["words"] = json!(words.join(" "));
    }
    for (flag, field, hours) in [
        ("--from", "from", 0),
        ("--to", "to", 24),
        ("--around", "around", 12),
    ] {
        if let Some(at) = flags.get(flag) {
            body[field] = json!(stamp(zone, flag, at, hours)?);
        }
    }
    for (flag, field) in [("--project", "projects"), ("--changed", "changes")] {
        let all = flags.all(flag);
        if !all.is_empty() {
            body[field] = json!(all);
        }
    }
    if decided {
        body["decided"] = json!(true);
    }
    for (flag, field) in [("--via", "via"), ("--after", "after")] {
        if let Some(v) = flags.get(flag) {
            body[field] = json!(v);
        }
    }
    if let Some(n) = flags.number("--limit")? {
        body["limit"] = json!(n);
    }
    asked("find".into(), body)
}

/// What is new in the threads.
fn since(args: &[&str]) -> Result<Cmd> {
    let flags = Flags::read(args, &["--after-file", "--limit"])?;
    let start = match (&flags.words[..], flags.get("--after-file")) {
        ([], None) => Start::Back,
        ([at], None) => Start::At(stamp(&Local, "since", at, 0)?),
        // One that another version of this program gave can differ: a list is better than none.
        ([], Some(file)) => {
            let given = text_up_to(file, MAX_NEXT_BYTES)?;
            match given.and_then(|text| serde_json::from_str(&text).ok()) {
                Some(given) => Start::After(given),
                None => {
                    tracing::warn!("{file} is not `next` of a list, so this one has a day");
                    Start::Back
                }
            }
        }
        _ => return Err(usage("since takes one time, or --after-file")),
    };
    let limit = count(&flags, "--limit")?;
    Ok(Cmd::Since { start, limit })
}

/// A thread, a part of it, or the messages around one of it.
fn show(thread: String, args: &[&str]) -> Result<Cmd> {
    const DECISIONS: &str = "--decisions-only";
    let (only, args): (Vec<&str>, Vec<&str>) = args.iter().copied().partition(|a| *a == DECISIONS);
    if only.len() > 1 {
        return Err(usage(format!("{DECISIONS} is given twice")));
    }
    let flags = Flags::read(&args, &["--at", "--before", "--after", "--tail"])?;
    if let [word, ..] = flags.words[..] {
        return Err(usage(format!("unexpected argument {word:?}")));
    }
    let part = match (count(&flags, "--tail")?, only.is_empty()) {
        (Some(_), false) => {
            return Err(usage(format!("--tail and {DECISIONS} do not go together")));
        }
        (Some(n), true) => Part::Tail(n),
        (None, false) => Part::Decisions,
        (None, true) => Part::Whole,
    };
    let around = ["--at", "--before", "--after"];
    let around = around.into_iter().find(|name| flags.get(name).is_some());
    match (part, around) {
        (Part::Whole, Some(_)) => place(thread, &flags),
        (_, Some(name)) => Err(usage(format!(
            "{name} does not go with --tail or {DECISIONS}"
        ))),
        (part, None) => Ok(Cmd::Show { thread, part }),
    }
}

/// The messages around one of a thread.
fn place(thread: String, flags: &Flags) -> Result<Cmd> {
    let message = flags.get("--at");
    let message = message.ok_or_else(|| usage("--before and --after go with --at MESSAGE"))?;
    let what = format!("show {thread} --at {message}");
    let mut body = json!({ "thread": thread, "message": message });
    for (flag, field) in [("--before", "before"), ("--after", "after")] {
        if let Some(n) = flags.number(flag)? {
            body[field] = json!(n);
        }
    }
    asked(what, body)
}

fn asked(what: String, body: Value) -> Result<Cmd> {
    if !schema::accepts("req.owner.find.v1", &body) {
        return Err(usage(format!("{what} does not match req.owner.find.v1")));
    }
    Ok(Cmd::Find(Order {
        kind: "req.owner.find",
        what,
        id: None,
        body,
    }))
}

/// The words of the terminal. They are in a file, never on the command line, which every
/// process of the machine can read.
fn record(args: &[&str], left_out: bool) -> Result<Cmd> {
    let known = ["--of", "--day", "--body-file", "--user", "--handle", "--id"];
    let flags = Flags::read(args, &known)?;
    if let [word, ..] = flags.words[..] {
        return Err(usage(format!("unexpected argument {word:?}")));
    }
    let of = flags
        .get("--of")
        .ok_or_else(|| usage("record needs --of owner or --of operator"))?;
    let of = of.parse().map_err(usage)?;
    let day = flags.get("--day");
    if let Some(day) = day.filter(|d| d.len() != 10 || day_title(d).is_none()) {
        return Err(usage(format!("--day {day:?} is no day, YYYY-MM-DD")));
    }
    let handle = flags.get("--handle");
    if let Some(handle) = handle {
        check_handle(handle).map_err(usage)?;
    }
    let id = flags.get("--id");
    if let Some(id) = id.filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let body = flags
        .body()?
        .ok_or_else(|| usage("record needs --body-file"))?;
    if body.trim().is_empty() && !left_out {
        return Err(usage("there are no words, and no --left-out"));
    }
    Ok(Cmd::Record(Words {
        of,
        day: day.map(str::to_owned),
        body,
        left_out,
        user: flags.get("--user").unwrap_or("owner").to_owned(),
        handle: handle.map(str::to_owned),
        id: id.map(str::to_owned),
    }))
}

/// `list` and `show`. The text of `show` has a link for each `repo#n` where the address `forge` is
/// known; its value, and the columns of `list`, stay as the record has them.
pub async fn read(hub: &dyn Hub, cmd: &Cmd, forge: Option<&str>) -> Result<Done> {
    match cmd {
        Cmd::List(filter) => {
            let (all, bad) = store::list(hub).await?;
            let (value, text) = if filter.count {
                let n = all.iter().filter(|t| filter.has(t)).count();
                (json!({ "count": n, "unreadable": bad }), format!("{n}\n"))
            } else {
                let rows = filter.rows(all);
                let mut text: String = rows.iter().map(|t| store::line(t) + "\n").collect();
                if filter.open && rows.iter().any(|t| t.kind == ThreadKind::Question) {
                    text.push_str(&format!(
                        "The operator ends a question that nothing will answer with {}\n",
                        way::close("ID")
                    ));
                }
                (json!({ "threads": rows, "unreadable": bad }), text)
            };
            if bad.is_empty() {
                return Ok(Done::new(value, text));
            }
            let why = anyhow!("not every thread can be read: {}", bad.join("; "));
            Err(WithValue::new(why, value).text(text).into())
        }
        Cmd::Show { thread, part } => match store::show_full(hub, thread).await? {
            Some(t) => shown(t, *part, forge),
            None => Err(WithValue::new(anyhow!("no thread {thread}"), Value::Null).into()),
        },
        _ => Err(anyhow!("not a read")),
    }
}

/// The part `part` of the thread `t`.
fn shown(mut t: Thread, part: Part, forge: Option<&str>) -> Result<Done> {
    let text = match part {
        Part::Whole => t.render_linked(forge),
        Part::Tail(n) => {
            let left_out = t.messages.len().saturating_sub(n);
            let text = t.render_tail(left_out, forge);
            t.messages.drain(..left_out);
            // As in a record without its oldest messages, so `import` refuses it as not whole.
            t.older += left_out as u64;
            text
        }
        Part::Decisions => {
            let value = json!({ "thread": t.id, "decisions": t.decisions, "partial": t.partial() });
            return Ok(Done::new(value, t.render_decisions(forge)));
        }
    };
    Ok(Done::new(serde_json::to_value(&t)?, text))
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use hgl_ai_kit::hub::memory::MemoryHub;

    use super::*;

    /// `base` with the fields of `more`.
    fn with(mut base: Value, more: Value) -> Value {
        let more = more.as_object().unwrap().clone();
        base.as_object_mut().unwrap().extend(more);
        base
    }

    /// Records of threads, the most urgent first.
    fn records() -> [Value; 5] {
        let record = |id: &str, state: &str, at: &str, more: Value| {
            let kind = match id.starts_with("q-") {
                true => "question",
                false => "conversation",
            };
            let base = json!({ "id": id, "kind": kind, "title": format!("About {id}"),
                "state": state, "seat": "seat-ctl", "created_at": at, "updated_at": at,
                "messages": [], "seq": 1 });
            with(base, more)
        };
        let decision = |id: &str| json!({ "id": id, "at": "20261210T100000Z", "line": "Weekly.", "by": "owner" });
        let struck = with(decision("d-1"), json!({ "struck_at": "20261211T100000Z" }));
        let newer = json!({ "thread": "c-00000004", "id": "d-2" });
        let replaced = with(decision("d-1"), json!({ "replaced_by": newer }));
        [
            record(
                "q-00000001",
                "open",
                "20261209T100000Z",
                json!({ "priority": "p1", "issue": "demo#12", "seat": "impl-demo#12",
                    "decisions": [struck] }),
            ),
            record(
                "q-00000002",
                "open",
                "20261203T100000Z",
                json!({ "priority": "p2", "issue": "demo#1",
                    "decisions": [struck, decision("d-3")] }),
            ),
            record(
                "c-00000003",
                "open",
                "20261204T100000Z",
                json!({ "issue": "demo-two#12", "seat": "desk-demo#7", "decisions": [replaced] }),
            ),
            record(
                "c-00000004",
                "closed",
                "20261208T100000Z",
                json!({ "issue": "demo#12", "decisions": [decision("d-2")] }),
            ),
            record(
                "c-00000005",
                "closed",
                "20261207T100000Z",
                json!({ "issue": "demo/rule-7", "seat": "release" }),
            ),
        ]
    }

    /// The last digit of each thread that `list` gives with `args`.
    fn listed(args: &[&str]) -> String {
        let Cmd::List(filter) = parse(&[&["list"], args].concat()).unwrap() else {
            panic!("no list")
        };
        let all = records().map(|t| serde_json::from_value::<Thread>(t).unwrap());
        let rows = filter.rows(all.into_iter().rev().collect());
        rows.iter().map(|t| &t.id[t.id.len() - 1..]).collect()
    }

    #[test]
    fn a_list_has_what_each_filter_keeps() {
        for (args, ids) in [
            (&["--open"][..], "123"),
            (&[], "12345"),
            (&["--repo", "demo"], "124"),
            (&["--repo", "Demo"], "124"),
            (&["--repo", "demo-two"], "3"),
            (&["--repo", "dem"], ""),
            (&["--issue", "demo#12"], "14"),
            (&["--issue", "demo#1"], "2"),
            (&["--issue", "demo#2"], ""),
            (&["--seat", "impl-demo#12"], "1"),
            (&["--seat", "seat-ctl"], "24"),
            (&["--seat", "desk-demo#7"], "3"),
            (&["--seat", "release"], "5"),
            (&["--seat", "review-security-hgl-ai#12"], ""),
            (&["--seat", "impl-Demo#12"], ""),
            (&["--seat", "other-seat"], ""),
            // Neither one that is struck nor one that is replaced holds.
            (&["--decided"], "24"),
            (&["--limit", "1"], "1"),
            (&["--limit", "3"], "123"),
            (&["--limit", "5"], "12345"),
            (&["--limit", "18446744073709551615"], "12345"),
        ] {
            assert_eq!(listed(args), ids, "{args:?}");
        }
    }

    #[test]
    fn a_list_has_what_all_its_filters_keep() {
        for (args, ids) in [
            (&["--repo", "demo", "--open"][..], "12"),
            (&["--issue", "demo#12", "--kind", "conversation"], "4"),
            (&["--repo", "demo-two", "--issue", "demo#12"], ""),
            (&["--decided", "--repo", "demo", "--search", "0002"], "2"),
            (&["--open", "--seat", "seat-ctl"], "2"),
            (&["--seat", "impl-demo#12", "--repo", "demo"], "1"),
            (&["--seat", "seat-ctl", "--decided"], "24"),
            (&["--seat", "seat-ctl", "--kind", "conversation"], "4"),
            (&["--open", "--seat", "release"], ""),
            // The limit counts what is left, not what was looked at.
            (&["--limit", "1", "--decided"], "2"),
            (&["--limit", "2", "--kind", "conversation"], "34"),
        ] {
            assert_eq!(listed(args), ids, "{args:?}");
        }
    }

    #[test]
    fn a_list_refuses_a_bad_filter() {
        for bad in [
            &["--limit", "0"][..],
            &["--limit", "-1"],
            &["--limit", "1.5"],
            &["--limit", "ten"],
            &["--limit", ""],
            &["--limit", "18446744073709551616"],
            &["--limit"],
            &["--limit", "1", "--limit", "2"],
            &["--issue", "demo"],
            &["--issue", "#12"],
            &["--issue", "demo#"],
            &["--issue", "demo#0"],
            &["--issue", "demo#012"],
            &["--issue", "demo#+12"],
            &["--issue", "demo#x"],
            &["--issue", "team/demo#12"],
            &["--issue", " demo#12"],
            &["--repo", ""],
            &["--repo", "demo#12"],
            &["--repo", "team/demo"],
            &["--repo"],
            &["--seat"],
            &["--seat", ""],
            &["--seat", "Bad.Seat"],
            &["--seat", "UPPER"],
            &["--seat", " seat-ctl"],
            &["--seat", "demo#12"],
            &["--seat", "impl-demo#0"],
            &["--seat", "impl-demo#012"],
            &["--seat", "impl-demo#+12"],
            &["--seat", "impl-demo#"],
            &["--seat", "impl-team/demo#12"],
            &["--seat", "worker.impl.demo.12"],
            &["--seat", "seat-ctl", "--seat", "release"],
            &["--seat", "--count"],
            &["--count", "--count"],
            &["--count", "--limit", "1"],
            &["--limit", "1", "--count"],
            &["--limit", "--count"],
            &["--count", "5"],
            &["demo"],
        ] {
            let why = parse(&[&["list"], bad].concat()).unwrap_err();
            assert!(why.downcast_ref::<Usage>().is_some(), "{bad:?}: {why}");
        }
    }

    /// The whole records, under the same two names, with no flag and with one.
    #[tokio::test]
    async fn the_value_of_a_list_stays_as_it_was() {
        let (bus, _clock) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        let records = records();
        for t in &records {
            let name = format!("{}{}", store::THREAD, t["id"].as_str().unwrap());
            hub.doc_create(&name, t.clone()).await.unwrap();
        }
        let all = read(&hub, &parse(&["list"]).unwrap(), None).await.unwrap();
        assert_eq!(all.value, json!({ "threads": records, "unreadable": [] }));
        assert_eq!(all.text.lines().count(), 5);
        let one = parse(&["list", "--limit", "1"]).unwrap();
        let one = read(&hub, &one, None).await.unwrap();
        let first = json!({ "threads": [records[0]], "unreadable": [] });
        assert_eq!(one.value, first);
        assert_eq!(one.text.lines().count(), 1);
        let by_seat = parse(&["list", "--seat", "seat-ctl"]).unwrap();
        let by_seat = read(&hub, &by_seat, None).await.unwrap();
        let kept = json!({ "threads": [records[1], records[3]], "unreadable": [] });
        assert_eq!(by_seat.value, kept);
        assert_eq!(by_seat.text.lines().count(), 2);
    }

    /// `--count` gives only how many match, in text and `--json`, with no extra hint line.
    #[tokio::test]
    async fn a_list_count_prints_only_how_many_match() {
        let (bus, _clock) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        for t in &records() {
            let name = format!("{}{}", store::THREAD, t["id"].as_str().unwrap());
            hub.doc_create(&name, t.clone()).await.unwrap();
        }
        for (args, want) in [
            (&["list", "--count"][..], 5),
            (&["list", "--open", "--count"], 3),
            (&["list", "--open", "--seat", "seat-ctl", "--count"], 1),
            (&["list", "--open", "--seat", "impl-demo#12", "--count"], 1),
            (&["list", "--open", "--seat", "release", "--count"], 0),
        ] {
            let done = read(&hub, &parse(args).unwrap(), None).await.unwrap();
            let expected = json!({ "count": want, "unreadable": [] });
            assert_eq!(done.value, expected, "{args:?}");
            assert_eq!(done.text, format!("{want}\n"), "{args:?}");
        }
        // Unreadable records still fail the command while carrying the count and names.
        let bad = format!("{}q-bad00001", store::THREAD);
        let value = json!({ "id": "q-bad00001" });
        hub.doc_create(&bad, value).await.unwrap();
        let cmd = parse(&["list", "--open", "--seat", "seat-ctl", "--count"]).unwrap();
        let err = read(&hub, &cmd, None).await.unwrap_err();
        let with = err.downcast_ref::<WithValue>().unwrap();
        assert_eq!(with.value["count"], json!(1));
        assert_eq!(with.value["unreadable"].as_array().unwrap().len(), 1);
        assert_eq!(with.text, "1\n");
    }

    const C: &str = "c-00000004";

    /// What `show C` gives with `args`, of a thread with `messages` messages and `more`.
    async fn shown_of(messages: usize, more: Value, args: &[&str]) -> Done {
        let (bus, _clock) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        let messages: Vec<_> = (1..=messages)
            .map(|n| {
                json!({ "id": format!("m-{n}"), "sender": "seat-ctl",
                    "at": format!("20261208T10000{n}Z"), "body": format!("Word {n}.") })
            })
            .collect();
        let [.., t, _] = records();
        let t = with(with(t, json!({ "messages": messages })), more);
        let name = format!("{}{C}", store::THREAD);
        hub.doc_create(&name, t).await.unwrap();
        let cmd = parse(&[&["show", C], args].concat()).unwrap();
        let forge = Some("https://forge.example/team");
        read(&hub, &cmd, forge).await.unwrap()
    }

    #[test]
    fn show_reads_which_part_is_asked_for() {
        for (args, part) in [
            (&["--tail", "1"][..], Part::Tail(1)),
            (&[], Part::Whole),
            (&["--tail", "20"], Part::Tail(20)),
            (&["--decisions-only"], Part::Decisions),
        ] {
            let cmd = parse(&[&["thread", "show", C], args].concat()).unwrap();
            let thread = C.to_owned();
            assert_eq!(cmd, Cmd::Show { thread, part }, "{args:?}");
        }
    }

    #[test]
    fn show_refuses_a_bad_part() {
        for bad in [
            &["--tail"][..],
            &["--tail", "0"],
            &["--tail", "-1"],
            &["--tail", "1.5"],
            &["--tail", "ten"],
            &["--tail", ""],
            &["--tail", "1", "--tail", "2"],
            &["--tail", "--decisions-only"],
            &["--tail", "1", "2"],
            &["--decisions-only", "--decisions-only"],
            &["--decisions-only", "yes"],
            &["--tail", "1", "--decisions-only"],
            &["--decisions-only", "--tail", "1"],
            &["--at", "r-1", "--tail", "1"],
            &["--tail", "1", "--before", "1"],
            &["--at", "r-1", "--decisions-only"],
            &["--decisions-only", "--after", "1"],
        ] {
            let why = parse(&[&["show", C], bad].concat()).unwrap_err();
            assert!(why.downcast_ref::<Usage>().is_some(), "{bad:?}: {why}");
        }
    }

    #[tokio::test]
    async fn a_tail_has_the_newest_messages_and_all_else() {
        let whole = shown_of(3, json!({}), &[]).await;
        let tail = shown_of(3, json!({}), &["--tail", "2"]).await;
        let newest = &whole.value["messages"].as_array().unwrap()[1..];
        let sliced = json!({ "messages": newest, "older": 1 });
        assert_eq!(tail.value, with(whole.value.clone(), sliced));
        assert!(!tail.text.contains("Word 1."), "{}", tail.text);
        let note = "\n(1 earlier message is not shown)\n";
        assert!(tail.text.contains(note), "{}", tail.text);
        for kept in [
            "About c-00000004",
            "Word 2.",
            "Word 3.",
            "Decisions:\n  d-2",
        ] {
            assert!(tail.text.contains(kept), "{kept}: {}", tail.text);
        }
        // Nothing of the thread is said to be missing or shortened.
        assert!(!tail.text.contains("Not all of it"), "{}", tail.text);
        let one = shown_of(3, json!({}), &["--tail", "1"]).await.text;
        let note = "\n(2 earlier messages are not shown)\n";
        assert!(one.contains(note), "{one}");
    }

    #[tokio::test]
    async fn a_tail_that_leaves_nothing_out_is_the_whole_thread() {
        for (messages, n) in [(0, "1"), (3, "3"), (3, "18446744073709551615")] {
            let whole = shown_of(messages, json!({}), &[]).await;
            let tail = shown_of(messages, json!({}), &["--tail", n]).await;
            assert_eq!(tail, whole, "{messages} {n}");
        }
    }

    #[tokio::test]
    async fn only_the_decisions_are_shown() {
        let decision = |id: &str| {
            json!({ "id": id, "at": "20261210T100000Z", "line": "As demo#7 has it.",
                "by": "owner" })
        };
        let struck = with(decision("d-1"), json!({ "struck_at": "20261211T100000Z" }));
        let decisions = json!([struck, decision("d-2")]);
        let more = json!({ "decisions": decisions });
        let done = shown_of(3, more, &["--decisions-only"]).await;
        let want = json!({ "thread": C, "decisions": decisions, "partial": false });
        assert_eq!(done.value, want);
        let link = "[demo#7](https://forge.example/team/demo/issues/7)";
        let line = format!("10 Dec 10:00, by owner: As {link} has it.");
        assert_eq!(done.text, format!("d-1, {line} [struck]\nd-2, {line}\n"));
    }

    #[tokio::test]
    async fn a_thread_with_no_decisions_says_so() {
        let done = shown_of(3, json!({ "decisions": [] }), &["--decisions-only"]).await;
        let want = json!({ "thread": C, "decisions": [], "partial": false });
        assert_eq!(done.value, want);
        assert_eq!(done.text, format!("{C} has no recorded decisions\n"));
    }

    #[tokio::test]
    async fn a_part_of_no_thread_is_an_error() {
        let (bus, _clock) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        for args in [&["--tail", "1"][..], &["--decisions-only"]] {
            let cmd = parse(&[&["show", C], args].concat()).unwrap();
            let why = read(&hub, &cmd, None).await.unwrap_err();
            assert!(why.to_string().contains("no thread"), "{args:?}: {why}");
        }
    }

    /// A day is the owner's, not UTC's, and `--to` has it whole.
    #[test]
    fn a_day_is_of_the_machines_zone() {
        let zone = FixedOffset::east_opt(3600).unwrap();
        let args = [
            "--from",
            "2026-12-22",
            "--to",
            "2026-12-22",
            "--around",
            "2026-12-22",
        ];
        let Cmd::Find(order) = find(&args, &zone).unwrap() else {
            panic!("no search")
        };
        let day = json!({ "from": "20261221T230000Z", "to": "20261222T230000Z",
            "around": "20261222T110000Z" });
        assert_eq!(order.body, day);
    }
}
