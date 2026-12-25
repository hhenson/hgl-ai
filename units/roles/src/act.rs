//! `hgl-ai act` (hgl-ai#3975; design/v3/9-chat.md, "What it may do: one gate"): what the
//! deputy wants done. It goes to the turn's endpoint, as `ask` does, and out as
//! `evt.roles.proposed` after the turn. Nothing is done here: unit owner goes by the table of
//! powers. One that it would refuse is of no use to the owner, so the request is checked here
//! against its contract, where the deputy still sees the reason.
use crate::{
    ask::{Flags, check_size, masked, names_thread},
    check_head,
    job::{Job, id, matches},
    lines::REPO,
    note_send::{Outbox, TurnHandler, TurnSend},
    prepared::Bridge,
    relay,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use hgl_ai_kit::{
    command::{Done, WithValue},
    testing::schema::Schemas,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::BufRead, path::Path, sync::LazyLock};

const KIND: &str = "evt.roles.proposed";
const NOT_DEPUTY: &str = "hgl-ai act: only a turn of the deputy proposes an act";
const WOKEN: &str =
    "an event woke this turn, and only a turn for the owner's words proposes an act";
const ACTS: &str = "task, pass, decision, priority, rule, way, again, end-run, land or deploy";
/// Characters of a sentence and of a decision's line at most (`evt.roles.proposed.v1`).
const LINE_MAX: usize = 300;
const HOLDS: &str = "dispatch_hold";

/// The sections of the rules, as their contract has them.
static SECTIONS: LazyLock<Value> = LazyLock::new(|| {
    let text = include_str!("../../../contracts/rules/doc.rules.v2.schema.json");
    let mut schema: Value = serde_json::from_str(text).expect("a contract is JSON");
    schema["properties"].take()
});

/// One act as the command line has it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Act {
    thread: String,
    sentence: String,
    replaces: Option<String>,
    what: What,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum What {
    Task {
        repo: String,
        title: String,
        text: String,
    },
    /// The act `task` too: words for an issue that is there.
    Words {
        issue: String,
        text: String,
    },
    Pass {
        to: String,
        message: String,
    },
    Decision {
        line: String,
        message: String,
        issue: Option<String>,
        /// The thread and the id of the decision that it replaces.
        instead_of: Option<(String, String)>,
    },
    Priority {
        issue: String,
        off: bool,
    },
    /// A null value removes the key.
    Rule {
        key: String,
        value: Value,
        reason: String,
    },
    /// The line and its roles; none to remove it.
    Way {
        id: String,
        line: Option<(String, Vec<String>)>,
        reason: String,
    },
    Build {
        id: String,
    },
    Test {
        id: String,
    },
    /// `{"turn": ID}` or `{"wait": ...}`.
    EndRun {
        run: Value,
        reason: String,
    },
    Land {
        pr: String,
        head: String,
    },
    Deploy {
        unit: String,
        version: String,
    },
}

impl What {
    /// The act, as a row of the table of powers names it.
    fn act(&self) -> &'static str {
        match self {
            What::Task { .. } | What::Words { .. } => "task",
            What::Pass { .. } => "pass",
            What::Decision { .. } => "decision",
            What::Priority { .. } => "priority",
            What::Rule { .. } => "rule",
            What::Way { .. } => "way",
            What::Build { .. } | What::Test { .. } => "again",
            What::EndRun { .. } => "end_run",
            What::Land { .. } => "land",
            What::Deploy { .. } => "deploy",
        }
    }
}

impl Act {
    /// The texts of one line. They are checked as given and with their masks: a mask can be
    /// longer than what it hides, and can hide a line break.
    fn lines(&self) -> Result<()> {
        line("--sentence", &self.sentence)?;
        match &self.what {
            What::Decision { line: words, .. } => line("--line", words),
            What::Task { title, .. } => {
                let title = title.trim();
                ensure!(
                    !title.is_empty() && !title.contains(char::is_control),
                    "--title is one line of text"
                );
                Ok(())
            }
            // The contract counts characters, and unit rules bytes.
            What::Rule { reason, .. } | What::Way { reason, .. } => check_reason(reason, 200),
            What::EndRun { reason, .. } => check_reason(reason, 512),
            _ => Ok(()),
        }
    }
}

// ---- The command ----

fn not_the_deputy() -> anyhow::Error {
    let value = json!({"error":NOT_DEPUTY,"code":"not-the-deputy"});
    WithValue::new(anyhow!(NOT_DEPUTY), value).into()
}

pub async fn send_in_turn(
    env: &crate::Env,
    args: &[String],
    input: &mut dyn BufRead,
) -> Result<Done> {
    let turn = TurnSend::detect(env, "act").map_err(|_| not_the_deputy())?;
    let sent = turn.submit("act", &parse(args, input)?).await;
    let sent = sent.map_err(|e| match e.to_string() == NOT_DEPUTY {
        true => not_the_deputy(),
        false => e,
    })?;
    let text = told(&sent);
    Ok(Done::new(sent, text))
}

fn parse(args: &[String], input: &mut dyn BufRead) -> Result<Act> {
    let (act, rest) = args
        .split_first()
        .with_context(|| format!("name the act: {ACTS}"))?;
    let own: &[&str] = match act.as_str() {
        "task" => &["--repo", "--title", "--issue", "--body", "--body-file"],
        "pass" => &["--to", "--message"],
        "decision" => &["--line", "--message", "--issue", "--instead-of"],
        "priority" => &["--issue", "--off"],
        "rule" => &["--key", "--value", "--value-file", "--remove", "--reason"],
        "way" => &["--id", "--text", "--role", "--remove", "--reason"],
        "again" => &["--build", "--run"],
        "end-run" => &["--turn", "--wait", "--reason"],
        "land" => &["--pr", "--head"],
        "deploy" => &["--unit", "--version"],
        other => bail!("{other:?} is no act: name {ACTS}"),
    };
    let known = [&["--thread", "--sentence", "--replaces"][..], own].concat();
    let mut flags = Flags::read(rest, &known, &["--role"], input)?;
    let text = match act.as_str() {
        "task" => flags.text("--body", "--body-file")?,
        "rule" => flags.text("--value", "--value-file")?,
        _ => None,
    };
    let given = |name: &str| flags.get(name);
    let need = |name: &str| given(name).with_context(|| format!("act {act} needs {name}"));
    let remove = given("--remove").is_some();
    let what = match act.as_str() {
        "task" => {
            let text = text.context("give one of --body and --body-file")?;
            match (given("--repo"), given("--issue"), given("--title")) {
                (Some(repo), None, Some(title)) => What::Task { repo, title, text },
                (None, Some(issue), None) => What::Words { issue, text },
                _ => bail!(
                    "give --repo with --title to file a task, or --issue alone to add words to one"
                ),
            }
        }
        "pass" => What::Pass {
            to: need("--to")?,
            message: need("--message")?,
        },
        "decision" => What::Decision {
            line: need("--line")?,
            message: need("--message")?,
            issue: given("--issue"),
            instead_of: given("--instead-of").map(|s| instead_of(&s)).transpose()?,
        },
        "priority" => What::Priority {
            issue: need("--issue")?,
            off: given("--off").is_some(),
        },
        "rule" => What::Rule {
            key: need("--key")?,
            value: match (text, remove) {
                (Some(text), false) => serde_json::from_str(&text)
                    .context("the value is no JSON. A text has its quotes: '\"6h\"'")?,
                (None, true) => Value::Null,
                _ => bail!("give one of --value, --value-file and --remove"),
            },
            reason: need("--reason")?,
        },
        "way" => {
            let roles: Vec<_> = flags.all("--role").map(str::to_owned).collect();
            What::Way {
                id: need("--id")?,
                line: match (given("--text"), roles.is_empty(), remove) {
                    (Some(text), false, false) => Some((text, roles)),
                    (None, true, true) => None,
                    _ => bail!("give --text and at least one --role, or --remove alone"),
                },
                reason: need("--reason")?,
            }
        }
        "again" => match (given("--build"), given("--run")) {
            (Some(id), None) => What::Build { id },
            (None, Some(id)) => What::Test { id },
            _ => bail!("give one of --build and --run"),
        },
        "end-run" => What::EndRun {
            run: match (given("--turn"), given("--wait")) {
                (Some(turn), None) => json!({"turn":turn}),
                (None, Some(wait)) => {
                    let wait: Value = serde_json::from_str(&wait).context("--wait is no JSON")?;
                    json!({"wait":wait})
                }
                _ => bail!("give one of --turn and --wait"),
            },
            reason: need("--reason")?,
        },
        "land" => What::Land {
            pr: need("--pr")?,
            head: need("--head")?,
        },
        _ => What::Deploy {
            unit: need("--unit")?,
            version: need("--version")?,
        },
    };
    Ok(Act {
        thread: need("--thread")?,
        sentence: need("--sentence")?,
        replaces: given("--replaces"),
        what,
    })
}

/// A decision by its thread and its id.
fn instead_of(given: &str) -> Result<(String, String)> {
    let named = given.split_once(':');
    let named = named.filter(|(thread, decision)| names_thread(thread) && id(decision));
    let (thread, decision) =
        named.with_context(|| format!("--instead-of {given:?}: expected THREAD:ID"))?;
    Ok((thread.into(), decision.into()))
}

/// What the deputy reads of its proposal.
fn told(sent: &Value) -> String {
    let text = |field: &str| sent[field].as_str();
    let mut s = format!(
        "{}\nThis is a proposal, and nothing is done yet. It goes out when this turn ends, and \
         the table of powers then says whether it is done at once, waits for the owner's tap or \
         is refused. In your answer say \"proposed\", and never \"done\".",
        text("id").unwrap_or_default()
    );
    if let Some(old) = text("in_place_of") {
        s += &format!("\nIt takes the place of {old}, which does not go out.");
    }
    match sent["shows"].as_object() {
        Some(shows) => {
            s += "\nUnder your sentence the card shows this, from the request:";
            for (name, value) in shows {
                let value = value.as_str().map_or(value.to_string(), str::to_owned);
                s += &format!("\n  {name}: {value}");
            }
        }
        None => s += "\nThe request has nothing that the card shows under your sentence.",
    }
    let adds = match text("act").unwrap_or_default() {
        "priority" => Some("the issue's title and whether it has the priority now"),
        "land" => Some("the title of the pull request"),
        "deploy" => Some("the version that is installed now"),
        _ => None,
    };
    if let Some(adds) = adds {
        s += &format!("\nUnit owner adds {adds}, where it knows that.");
    }
    if let Some(why) = text("rules_unread") {
        s += &format!("\nThe rules could not be read, so they were not compared: {why}");
    }
    s +=
        "\nIf your sentence says anything else, propose the act again with --replaces and this id.";
    s
}

// ---- The request ----

/// A proposal without its id.
struct Made {
    body: Value,
    shows: Value,
    /// Why the rules were not read, where the act is of them.
    unread: Option<String>,
}

fn line(flag: &str, text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty()
            && text.chars().count() <= LINE_MAX
            && !text.contains(char::is_control),
        "{flag} is one plain sentence on one line, of at most {LINE_MAX} characters"
    );
    Ok(())
}

fn check_reason(reason: &str, max: usize) -> Result<()> {
    ensure!(
        !reason.trim().is_empty() && reason.len() <= max && !reason.contains(char::is_control),
        "--reason is one line of at most {max} bytes"
    );
    Ok(())
}

fn number<'a>(flag: &str, given: &'a str) -> Result<(&'a str, u64)> {
    let named = given.split_once('#').and_then(|(repo, n)| {
        let n = n.parse::<u64>().ok().filter(|n| *n > 0)?;
        matches(repo, REPO).then_some((repo, n))
    });
    named.with_context(|| format!("{flag} {given:?}: expected repo#n"))
}

/// Check `value` against the contract `id` of `unit`.
fn fits(unit: &str, id: &str, value: &Value) -> Result<()> {
    let file = format!("contracts/{unit}/{id}.schema.json");
    let faults = Schemas::built().validate(Path::new(&file), value);
    let said = plain(faults).join("; ");
    ensure!(said.is_empty(), "it does not fit {id}: {said}");
    Ok(())
}

/// A choice of forms says only that none fits, which helps where nothing else is said.
fn plain(mut faults: Vec<String>) -> Vec<String> {
    let choice = |fault: &String| fault.contains(" of oneOf,");
    if !faults.iter().all(choice) {
        faults.retain(|fault| !choice(fault));
    }
    faults
}

/// The contract of a request in the version that unit owner sends.
fn contract(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "req.forge.write" => ("forge", "req.forge.write.v2"),
        "req.rules.set" => ("rules", "req.rules.set.v1"),
        "req.builder.again" => ("builder", "req.builder.again.v2"),
        "req.tester.again" => ("tester", "req.tester.again.v1"),
        "req.bridge.run" => ("bridge", "req.bridge.run.v1"),
        "req.lander.land" => ("lander", "req.lander.land.v1"),
        _ => ("deploy", "req.deploy.roll.v1"),
    }
}

/// `body` as the proposal `id`. The key of a write is made from the id, as unit owner makes
/// its own.
fn named(body: &Value, id: &str) -> Value {
    let mut body = body.clone();
    body["id"] = json!(id);
    if body["request"]["kind"] == "req.forge.write" {
        body["request"]["body"]["key"] = json!(format!("deputy:{id}"));
    }
    body
}

/// Refused unless `message` is one of the owner's in the turn's thread. What the record
/// leaves out only unit owner can look up.
fn of_owner(j: &Job, message: &str) -> Result<()> {
    if j.items()[0].note["body"]["message"] == *message {
        return Ok(());
    }
    let Some(record) = j.owner_thread.as_ref().map(|t| &t.record) else {
        return Ok(());
    };
    let mut all = record["messages"].as_array().into_iter().flatten();
    match all.find(|m| m["id"] == *message) {
        Some(m) => ensure!(
            m["sender"] == "owner",
            "--message {message} is not the owner's: the act rests on the owner's own words"
        ),
        None => ensure!(
            record["older"].as_u64().is_some_and(|n| n > 0),
            "--message {message}: this thread has no such message"
        ),
    }
    Ok(())
}

/// Refused where the thread has no such proposal, or one that waits no more.
fn waits(j: &Job, old: &str) -> Result<()> {
    let Some(record) = j.owner_thread.as_ref().map(|t| &t.record) else {
        return Ok(());
    };
    let mut all = record["proposals"].as_array().into_iter().flatten();
    match all.find(|p| p["id"] == *old) {
        Some(p) => ensure!(
            p["state"] == "waiting",
            "--replaces {old}: it is {} already, and only one that waits can be replaced. \
             Propose without --replaces",
            p["state"].as_str().unwrap_or("over")
        ),
        // A record that is cut has dropped only what has ended.
        None => bail!("--replaces {old}: this thread has no such proposal that waits"),
    }
    Ok(())
}

/// A question goes to the architect or a designer alone.
fn takes_questions(rules: &Value, to: &str) -> Result<()> {
    let seats = rules["seat"].as_array().into_iter().flatten();
    let seats = seats.filter(|row| row["role"] == "architect" || row["role"] == "designer");
    let known: Vec<_> = seats.filter_map(|row| row["name"].as_str()).collect();
    ensure!(
        known.contains(&to),
        "--to {to}: a question is passed to the architect or a designer. Their seats are: {}",
        known.join(", ")
    );
    Ok(())
}

// ---- A rule ----

/// The parts of `key` as unit rules writes it: in a section that is a map all that follows is
/// one name. None: a section that this program does not know, which `rules` have.
fn place<'a>(key: &'a str, rules: Option<&Value>) -> Result<Option<Vec<&'a str>>> {
    let (section, rest) = match key.split_once('.') {
        Some((section, rest)) => (section, Some(rest)),
        None => (key, None),
    };
    let Some(shape) = SECTIONS.get(section) else {
        let there = rules.is_some_and(|rules| rules.get(section).is_some());
        ensure!(there, "--key {key}: the rules have no section {section:?}");
        return Ok(None);
    };
    let Some(rest) = rest else {
        return Ok(Some(vec![section]));
    };
    if section == HOLDS || shape.get("additionalProperties").is_some() {
        return Ok(Some(vec![section, rest]));
    }
    let map = |field: &str| {
        let field = &shape["properties"][field];
        field.get("additionalProperties").is_some()
    };
    match rest.split_once('.') {
        Some((field, name)) if map(field) => Ok(Some(vec![section, field, name])),
        _ => bail!(
            "--key {key} is no key: name the whole section `{section}`, or one entry of a map in \
             it as `{section}.FIELD.NAME`"
        ),
    }
}

/// Whether each entry of `section` says who made it.
fn signed(section: &str) -> bool {
    let shape = &SECTIONS[section];
    let entry = match section == HOLDS {
        true => &shape["properties"]["holds"]["items"],
        false => &shape["additionalProperties"],
    };
    entry["properties"].get("by").is_some()
}

/// The value at `place` in the rules, null where they have none.
fn now(rules: &Value, place: &[&str]) -> Value {
    if let [HOLDS, id] = place {
        let mut holds = rules[HOLDS]["holds"].as_array().into_iter().flatten();
        let is = |hold: &&Value| hold["id"].as_u64().is_some_and(|n| n.to_string() == *id);
        return holds.find(is).cloned().unwrap_or_default();
    }
    let at = place.iter().try_fold(rules, |at, part| at.get(part));
    at.cloned().unwrap_or_default()
}

/// The id that unit rules takes for a new hold. One is never used again.
fn next_hold(rules: &Value) -> u64 {
    let holds = rules[HOLDS]["holds"].as_array().into_iter().flatten();
    let after = holds.filter_map(|hold| Some(hold["id"].as_u64()? + 1));
    let next = rules[HOLDS]["next"].as_u64().unwrap_or(1);
    after.max().unwrap_or(1).max(next).max(1)
}

/// Check the new value of `key` against the contract of the rules. An entry that says who
/// made it says the seat `by`, as unit owner writes it.
fn change(key: &str, value: &mut Value, by: &str, rules: Option<&Value>) -> Result<Value> {
    let Some(place) = place(key, rules)? else {
        return Ok(rules.map_or(Value::Null, |rules| rules[key].clone()));
    };
    if let [HOLDS, id] = place[..] {
        let n = id.parse::<u64>().ok().filter(|n| n.to_string() == id);
        let n = n.with_context(|| format!("--key {key}: a hold is named by its number"))?;
        ensure!(
            value.is_null() || value["id"] == n,
            "--key {key}: the value's `id` is not the {n} of the key"
        );
    }
    let now = rules.map_or(Value::Null, |rules| now(rules, &place));
    if value.is_null() {
        return Ok(now);
    }
    if signed(place[0]) {
        ensure!(
            place.len() > 1,
            "--key {key}: each entry of it says who made it. Name one entry, as `{key}.NAME`"
        );
        if let Some(entry) = value.as_object_mut() {
            entry.insert("by".into(), json!(by));
        }
    }
    let (doc, at) = if let [HOLDS, id] = place[..] {
        if let Some(next) = rules.map(next_hold) {
            ensure!(
                id == next.to_string(),
                "--key {key}: a new hold takes the next id, and that is {next} now: use the key \
                 {HOLDS}.{next} and the `id` {next}"
            );
        }
        let doc = json!({ HOLDS: { "holds": [&*value] } });
        (doc, format!("/{HOLDS}/holds/0"))
    } else {
        let doc = place.iter().rev().fold(value.clone(), |inner, part| {
            Value::from_iter([((*part).to_owned(), inner)])
        });
        (doc, format!("/{}", place.join("/")))
    };
    let file = Path::new("contracts/rules/doc.rules.v2.schema.json");
    let faults = Schemas::built().validate(file, &doc);
    // The rest of a section is not there, and is not what is asked for.
    let own = faults.iter().filter_map(|fault| fault.strip_prefix(&at));
    let own = plain(own.map(|fault| format!("value{fault}")).collect());
    ensure!(
        own.is_empty(),
        "the rules take no such value for {key}: {}",
        own.join("; ")
    );
    Ok(now)
}

/// The proposal of `act` in the turn `j`. `rules` are for an act that rests on them, or say why
/// they were not read.
fn made(j: &Job, act: Act, rules: Result<Value, String>) -> Result<Made> {
    ensure!(!j.woken(), WOKEN);
    let own = crate::said::thread(j).context("this turn names no thread")?;
    ensure!(
        act.thread == own,
        "--thread {}: this turn proposes in {own} alone, whose words it was given",
        act.thread
    );
    act.lines()?;
    let seat = j.seat["name"].as_str().unwrap_or_default();
    let mut body = json!({"act":act.what.act(),"sentence":act.sentence.trim()});
    if let Some(old) = &act.replaces {
        body["replaces"] = json!(old);
    }
    let mut shows = Value::Null;
    let known = rules.as_ref().ok().filter(|rules| !rules.is_null());
    let of_rules = matches!(
        act.what,
        What::Rule { .. } | What::Way { .. } | What::Pass { .. }
    );
    let set = |key: &str, mut value: Value, reason: &str| -> Result<(Value, Value)> {
        let now = change(key, &mut value, seat, known)?;
        let mut shows = json!({"key":key,"then":value});
        if known.is_some() {
            shows["now"] = now;
        }
        let set = json!({"key":key,"value":value,"reason":reason,"by":seat,"thread":own});
        Ok((json!({"kind":"req.rules.set","body":set}), shows))
    };
    match act.what {
        What::Task { repo, title, text } => {
            ensure!(
                matches(&repo, REPO),
                "--repo {repo:?} is no repository's name"
            );
            let title = title.trim();
            ensure!(!text.trim().is_empty(), "an empty text");
            let first = crate::issue::started(&j.turn_id).context("the turn's ID has no time")?;
            body["request"] = json!({"kind":"req.forge.write","body":{"op":"create_issue",
                "repo":repo,"title":title,"body":text,"first_attempt":first}});
            shows = json!({"title":title,"text":text});
        }
        What::Words { issue, text } => {
            let (repo, n) = number("--issue", &issue)?;
            ensure!(!text.trim().is_empty(), "an empty text");
            body["request"] = json!({"kind":"req.forge.write","body":{"op":"post_comment",
                "repo":repo,"number":n,"body":text}});
            shows = json!({"text":text});
        }
        What::Pass { to, message } => {
            of_owner(j, &message)?;
            if let Some(rules) = known {
                takes_questions(rules, &to)?;
            }
            body["to"] = json!(to);
            body["message"] = json!(message);
        }
        What::Decision {
            line: words,
            message,
            issue,
            instead_of,
        } => {
            of_owner(j, &message)?;
            body["line"] = json!(words.trim());
            body["message"] = json!(message);
            if let Some(issue) = issue {
                number("--issue", &issue)?;
                body["issue"] = json!(issue);
            }
            if let Some((thread, id)) = instead_of {
                body["instead_of"] = json!({"thread":thread,"id":id});
            }
        }
        What::Priority { issue, off } => {
            let (repo, n) = number("--issue", &issue)?;
            let op = if off { "remove_label" } else { "add_label" };
            body["request"] = json!({"kind":"req.forge.write","body":{"op":op,"repo":repo,
                "number":n,"label":"priority"}});
        }
        What::Rule { key, value, reason } => {
            ensure!(
                key.split('.').next() != Some("ways"),
                "--key {key}: a way of working is an act of its own, `hgl-ai act way`"
            );
            (body["request"], shows) = set(&key, value, &reason)?;
        }
        What::Way { id, line, reason } => {
            let value = line.map_or(
                Value::Null,
                |(text, roles)| json!({"text":text.trim(),"roles":roles,"thread":own}),
            );
            (body["request"], shows) = set(&format!("ways.{id}"), value, &reason)?;
        }
        What::Build { id } => {
            body["request"] = json!({"kind":"req.builder.again","body":{"id":id}});
        }
        What::Test { id } => {
            body["request"] = json!({"kind":"req.tester.again","body":{"id":id}});
        }
        What::EndRun { mut run, reason } => {
            run["decision"] = json!({"action":"end"});
            run["reason"] = json!(reason);
            body["request"] = json!({"kind":"req.bridge.run","body":run});
        }
        What::Land { pr, head } => {
            let (repo, n) = number("--pr", &pr)?;
            ensure!(
                check_head(&head).is_ok(),
                "--head {head:?} is no whole commit ID"
            );
            let about = json!({"repo":repo,"pr":n,"head":head});
            body["request"] = json!({"kind":"req.lander.land","body":{"thread":own},"about":about});
            shows = about;
        }
        What::Deploy { unit, version } => {
            body["request"] =
                json!({"kind":"req.deploy.roll","body":{"unit":unit,"version":version}});
            shows = json!({"unit":unit,"then":version});
        }
    }
    let whole = named(&body, "prop-1");
    if let Some(request) = whole.get("request") {
        let (unit, id) = contract(request["kind"].as_str().unwrap_or_default());
        fits(unit, id, &request["body"])?;
    }
    fits("roles", "evt.roles.proposed.v1", &whole)?;
    let unread = rules.err().filter(|_| of_rules);
    Ok(Made {
        body,
        shows,
        unread,
    })
}

/// A command that was taken in this turn.
pub struct Taken {
    /// As it came, masked.
    given: Value,
    /// The proposal that was made of it, before it took the place of another.
    body: Value,
    /// The answer that it got.
    sent: Value,
}

impl TurnHandler<'_> {
    /// `gone` ends when the command that asked does: what it no longer waits for is not sent.
    pub async fn act(
        &self,
        mut given: Value,
        bridge: Option<&Bridge>,
        gone: impl Future<Output = ()>,
    ) -> Result<Value, String> {
        if !self.job.deputy() {
            return Err(NOT_DEPUTY.into());
        }
        if self.job.woken() {
            return Err(format!("nothing was proposed: {WOKEN}"));
        }
        let act = |given: &Value| Act::deserialize(given).map_err(|_| "not a turn request");
        let refused = |e: anyhow::Error| format!("nothing was proposed: {e:#}");
        act(&given)?.lines().map_err(refused)?;
        // Before all else, as `ask` does. A mask in a text is seen; in a value, or in a line
        // that every later turn reads, it would be set.
        let exact = ["/what/rule/value", "/what/way/line", "/what/end_run/run"];
        let before = exact.map(|at| given.pointer(at).cloned());
        masked(&mut given);
        if exact.map(|at| given.pointer(at).cloned()) != before {
            return Err(
                "nothing was proposed: what it would set has what looks like a secret or a \
                 private path, which no message may carry"
                    .into(),
            );
        }
        if let Some(sent) = again(&self.out.borrow(), |before| before.given == given) {
            return Ok(sent);
        }
        let act = act(&given)?;
        let rules = async {
            match &act.what {
                What::Rule { .. } | What::Way { .. } | What::Pass { .. } => rules(bridge).await,
                _ => Ok(Value::Null),
            }
        };
        let rules = tokio::select! {
            // One with nothing to fetch is over at once, and must not win from it.
            biased;
            () = gone => return Err("the command that asked is gone".into()),
            rules = rules => rules,
        };
        let sent = made(self.job, act, rules).and_then(|made| self.propose(given, made));
        sent.map_err(refused)
    }

    /// Queue what was `made` of the command `given`.
    fn propose(&self, given: Value, made: Made) -> Result<Value> {
        let j = self.job;
        let Made {
            mut body,
            shows,
            unread,
        } = made;
        let mut out = self.out.borrow_mut();
        // The same act in other words, as with a space more, or two that waited for the rules
        // together.
        if let Some(sent) = again(&out, |before| before.body == body) {
            return Ok(sent);
        }
        let first_body = body.clone();
        let mut in_place_of = None;
        let id = format!("prop-{}", uuid::Uuid::new_v4().simple());
        let mut at = None;
        if let Some(old) = body["replaces"].as_str().map(str::to_owned) {
            let of = |field: &str| {
                let mut all = out.messages.iter();
                all.position(|m| is_proposal(m) && m["body"][field] == *old)
            };
            if let Some(newer) = of("replaces") {
                let newer = &out.messages[newer]["body"]["id"];
                bail!("--replaces {old}: {newer} replaces it already. Replace that one");
            }
            at = of("id");
            match at {
                // It never went out. Beside the new one it could be done as well.
                Some(at) => {
                    let first = out.messages[at]["body"].get("replaces").cloned();
                    let fields = body.as_object_mut().context("no proposal")?;
                    fields.remove("replaces");
                    fields.extend(first.map(|first| ("replaces".to_owned(), first)));
                    in_place_of = Some(old);
                }
                None => {
                    ensure!(
                        out.acts.iter().all(|before| before.sent["id"] != *old),
                        "--replaces {old}: another of this turn has its place already. \
                         Replace that one"
                    );
                    waits(j, &old)?;
                }
            }
        }
        let about = json!({"ask":crate::said::thread(j)});
        let message = json!({"kind":KIND,"about":about,"body":named(&body, &id)});
        check_size(&message)?;
        match at {
            Some(at) => out.messages[at] = message,
            None => out.messages.push(message),
        }
        let mut sent = json!({"id":id,"act":body["act"],"state":"proposed"});
        for (field, value) in [
            ("shows", Some(shows).filter(|shows| !shows.is_null())),
            ("in_place_of", in_place_of.map(Value::from)),
            ("rules_unread", unread.map(Value::from)),
        ] {
            if let Some(value) = value {
                sent[field] = value;
            }
        }
        out.acts.push(Taken {
            given,
            body: first_body,
            sent: sent.clone(),
        });
        Ok(sent)
    }
}

/// The answer that the `same` command got in this turn: it is given again after a lost answer.
/// None once another has the place of its proposal.
fn again(out: &Outbox, same: impl Fn(&Taken) -> bool) -> Option<Value> {
    let live = |before: &&Taken| {
        let mut all = out.messages.iter();
        all.any(|m| is_proposal(m) && m["body"]["id"] == before.sent["id"])
    };
    let mut all = out.acts.iter().filter(|before| same(before));
    all.find(live).map(|before| before.sent.clone())
}

/// Whether `message` is a proposal.
pub fn is_proposal(message: &Value) -> bool {
    message["kind"] == KIND
}

/// The rules as they are now. The run is not given them, so it has not read them.
async fn rules(bridge: Option<&Bridge>) -> Result<Value, String> {
    let bridge = bridge.ok_or("this turn has no bridge")?;
    let line = relay::own(bridge, "read", &json!({"doc":"doc.rules"})).await?;
    let rules = crate::lines::document(line).map_err(|e| e.to_string())?;
    match rules.is_null() {
        true => Err("there is no `doc.rules`".into()),
        false => Ok(rules),
    }
}

#[cfg(test)]
#[path = "act/tests.rs"]
mod tests;
