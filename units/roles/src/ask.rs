//! `hgl-ai ask`, `ask reply` and `ask withdraw`: the words of an implementor (hgl-ai#3860)
//! or of a control seat (hgl-ai#3867) to the owner. They go the way of `note send`, to the turn's endpoint, and the bridge
//! publishes them after the turn. One that it refuses there fails the whole turn, so all
//! that can be known is checked here, where the asker still sees the reason.
use crate::{
    job::Job,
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

/// What the contract, the bridge and the owner unit ask of a question.
fn check_ask(body: &Value) -> Result<()> {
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
    let mut seen = BTreeSet::new();
    for o in options {
        let name = o["label"].as_str().unwrap_or_default();
        ensure!(
            label(name),
            "option label {name:?}: use [A-Za-z0-9_-], at most 16"
        );
        ensure!(seen.insert(name), "option {name} is given twice");
        ensure!(o["line"] != "", "option {name}: empty line");
        ensure!(o["consequence"] != "", "--consequence {name} is empty");
    }
    if let Some(suggested) = body["suggested"].as_str() {
        ensure!(
            seen.contains(suggested),
            "--suggest {suggested}: no such option"
        );
    }
    ensure!(
        body["reason"].is_null() || body["suggested"].is_string(),
        "--reason says why an option is suggested: give --suggest"
    );
    ensure!(body["example"] != "", "an empty example");
    Ok(())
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
        ensure!(
            j.review.is_none() || j.control(),
            "a review cannot ask the owner: its turn never gets the answer. Say it in your \
             verdict"
        );
        let Words { thread, mut body } = words;
        if j.deputy() {
            crate::deputy::stamp(j, &mut body);
        }
        let mut out = self.out.borrow_mut();
        let kind = body["type"].as_str().unwrap_or_default().to_owned();
        let id = match (kind.as_str(), thread) {
            ("ask", None) => {
                check_ask(&body)?;
                if body["issue"].is_null() && !j.inbox() {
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
                    let text = body["text"].as_str().unwrap_or_default();
                    ensure!(!text.trim().is_empty(), "an empty message");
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

    fn asked(more: &[&str]) -> Result<Value> {
        let body = words(&[&ASK, more].concat())?.body;
        check_ask(&body)?;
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
        assert!(asked(&[]).is_ok());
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
            scope: None,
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
        let mut body = asked(&[]).unwrap();
        body["title"] = json!(format!("{} token=a", "t".repeat(191)));
        assert!(check_ask(&body).is_ok());
        masked(&mut body);
        let why = check_ask(&body).unwrap_err().to_string();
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
            (&["--example", ""], "empty example"),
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
            let mut body = asked(&[]).unwrap();
            body[field] = json!(value);
            assert!(check_ask(&body).is_err(), "{field} {value:?}");
        }
        assert!(words(&["reply", "q-0123abcd"]).is_err());
        assert!(words(&["reply"]).is_err() && words(&["withdraw"]).is_err());
    }
}
