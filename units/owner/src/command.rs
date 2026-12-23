//! `hgl-ai thread`: `list` and `show` from v2's `crates/hgl-ai/src/cmd/owner.rs`, the
//! owner's words as the operator relays them, and the ways out ([`crate::way`]).
//! `reply` and `withdraw` are the asker's (the roles unit).

use std::io::Read as _;

use anyhow::{Context, Result, anyhow};
use hgl_ai_kit::{
    Hub,
    command::{Done, MAX_REQUEST_BYTES, Usage, WithValue},
    hub::is_id,
};
use serde_json::{Value, json};

use crate::{
    event::check_handle,
    model::{ThreadKind, check_id, day_title},
    schema, store,
    terminal::Words,
    way::{self, Order},
};

const TEXT: &str = "usage: hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
       hgl-ai thread show ID
       hgl-ai thread answer ID accept|reject|option LABEL|other [--body TEXT | --body-file FILE] [--note TEXT] [RELAY]
       hgl-ai thread say ID (--body TEXT | --body-file FILE) [RELAY]
       hgl-ai thread start --title TEXT (--body TEXT | --body-file FILE) [--seat SEAT] [--issue REPO#N] [RELAY]
       hgl-ai thread close ID [RELAY]
       hgl-ai thread decide ID --line TEXT [--issue REPO#N] [--replaces THREAD/DECISION] [--message MESSAGE] [RELAY]
       hgl-ai thread correct ID DECISION [--line TEXT] [--issue REPO#N] [RELAY]
       hgl-ai thread strike ID DECISION [RELAY]
       hgl-ai thread record --of owner|operator --body-file FILE [--day YYYY-MM-DD] [--left-out] [RELAY]
       hgl-ai thread override [WAY ITEM --reason REASON ...]
       hgl-ai thread serve | health
The operator relays the owner's words with answer, say, start, close, decide,
correct and strike. `show` has the ids of decisions, and with --json those of messages.
`record` keeps words of the operator's terminal in the thread of their day, and tells no seat.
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
        let (mut words, mut values) = (Vec::new(), Vec::<(&str, &str)>::new());
        let mut args = args.iter();
        while let Some(&arg) = args.next() {
            if !arg.starts_with("--") {
                words.push(arg);
                continue;
            }
            if !known.contains(&arg) {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            if values.iter().any(|(name, _)| *name == arg) {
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

    /// `--body`, or the text of `--body-file`, `-` for standard input.
    fn body(&self) -> Result<Option<String>> {
        let file = match (self.get("--body"), self.get("--body-file")) {
            (Some(_), Some(_)) => return Err(usage("--body and --body-file are two bodies")),
            (Some(text), None) => return Ok(Some(text.to_owned())),
            (None, None) => return Ok(None),
            (None, Some(file)) => file,
        };
        let reader: Box<dyn std::io::Read> = match file {
            "-" => Box::new(std::io::stdin()),
            path => Box::new(std::fs::File::open(path).with_context(|| path.to_owned())?),
        };
        let mut text = String::new();
        reader
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .with_context(|| file.to_owned())?;
        anyhow::ensure!(
            text.len() <= MAX_REQUEST_BYTES,
            "{file} is over {MAX_REQUEST_BYTES} bytes"
        );
        Ok(Some(text))
    }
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
            verb @ ("answer" | "say" | "start" | "close" | "decide" | "correct" | "strike"),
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
        _ => &[],
    };
    let known = [&["--user", "--handle", "--id"], own].concat();
    let flags = Flags::read(args, &known)?;
    let text = flags.body()?;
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
    if !schema::accepts("req.owner.answer.v1", &body) {
        return Err(usage(format!("{what} does not match req.owner.answer.v1")));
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

/// `list` and `show`.
pub async fn read(hub: &dyn Hub, cmd: &Cmd) -> Result<Done> {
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
            let text: String = rows.iter().map(|t| store::line(t) + "\n").collect();
            let value = json!({ "threads": rows, "unreadable": bad });
            if bad.is_empty() {
                return Ok(Done::new(value, text));
            }
            let why = anyhow!("not every thread can be read: {}", bad.join("; "));
            Err(WithValue::new(why, value).text(text).into())
        }
        Cmd::Show(id) => match store::show_full(hub, id).await? {
            Some(t) => Ok(Done::new(serde_json::to_value(&t)?, t.render())),
            None => Err(WithValue::new(anyhow!("no thread {id}"), Value::Null).into()),
        },
        _ => Err(anyhow!("not a read")),
    }
}
