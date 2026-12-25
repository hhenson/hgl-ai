//! `hgl-ai thread`: `list` and `show` from v2's `crates/hgl-ai/src/cmd/owner.rs`, the
//! owner's words as the operator relays them, and the ways out ([`crate::way`]).
//! `reply` and `withdraw` are the asker's (the roles unit).

use std::{fs::File, io::Read as _, os::fd::AsFd as _};

use anyhow::{Context, Result, anyhow};
use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
use hgl_ai_kit::{
    Hub,
    clock::{parse_stamp, utc_stamp},
    command::{Done, MAX_REQUEST_BYTES, Usage, WithValue},
    hub::is_id,
};
use serde_json::{Value, json};

use crate::{
    event::check_handle,
    links,
    model::{ThreadKind, check_id, day_title},
    old, schema,
    since::{MAX_NEXT_BYTES, Start},
    store,
    terminal::Words,
    way::{self, Order},
};

const TEXT: &str = "usage: hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
       hgl-ai thread show ID [--at MESSAGE [--before N] [--after N]]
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
    List {
        open: bool,
        kind: Option<ThreadKind>,
        search: Option<String>,
    },
    Show(String),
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
        ["show", thread] => Ok(Cmd::Show(id(thread)?)),
        ["show", thread, rest @ ..] => place(id(thread)?, rest),
        ["find", rest @ ..] => find(rest, &Local),
        ["since", rest @ ..] => since(rest),
        ["list", rest @ ..] => {
            let open = rest.contains(&"--open");
            let rest: Vec<_> = rest.iter().copied().filter(|a| *a != "--open").collect();
            let flags = Flags::read(&rest, &["--kind", "--search"])?;
            if let [word, ..] = flags.words[..] {
                return Err(usage(format!("unexpected argument {word:?}")));
            }
            Ok(Cmd::List {
                open,
                kind: match flags.get("--kind") {
                    Some(kind) => Some(kind.parse().map_err(usage)?),
                    None => None,
                },
                search: flags.get("--search").map(str::to_owned),
            })
        }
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
    let limit = match flags.number("--limit")? {
        Some(0) => return Err(usage("--limit 0 is no list")),
        n => n.map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
    };
    Ok(Cmd::Since { start, limit })
}

/// The messages around one of a thread.
fn place(thread: String, args: &[&str]) -> Result<Cmd> {
    let flags = Flags::read(args, &["--at", "--before", "--after"])?;
    if let [word, ..] = flags.words[..] {
        return Err(usage(format!("unexpected argument {word:?}")));
    }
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
        Cmd::List { open, kind, search } => {
            let (all, bad) = store::list(hub).await?;
            let rows: Vec<_> = store::by_urgency(all)
                .into_iter()
                .filter(|t| {
                    (!open || t.is_open())
                        && kind.is_none_or(|k| t.kind == k)
                        && search.as_deref().is_none_or(|q| t.matches(q))
                })
                .collect();
            let mut text: String = rows.iter().map(|t| store::line(t) + "\n").collect();
            if *open && rows.iter().any(|t| t.kind == ThreadKind::Question) {
                text.push_str(&format!(
                    "The operator ends a question that nothing will answer with {}\n",
                    way::close("ID")
                ));
            }
            let value = json!({ "threads": rows, "unreadable": bad });
            if bad.is_empty() {
                return Ok(Done::new(value, text));
            }
            let why = anyhow!("not every thread can be read: {}", bad.join("; "));
            Err(WithValue::new(why, value).text(text).into())
        }
        Cmd::Show(id) => match store::show_full(hub, id).await? {
            Some(t) => Ok(Done::new(serde_json::to_value(&t)?, t.render_linked(forge))),
            None => Err(WithValue::new(anyhow!("no thread {id}"), Value::Null).into()),
        },
        _ => Err(anyhow!("not a read")),
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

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
