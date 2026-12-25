//! v2 hgl-ai/cmd/state.rs Get, hosts and bridge_status. Fleet and task
//! views read the published documents, so they agree with other readers.
use super::*;
use crate::redact::{escape_json, single_line};
use crate::tasks::HELD_ASSIGN;
use anyhow::bail;
use hgl_ai_kit::{
    Answer, Draft, Reply, State,
    clock::parse_stamp,
    command::{Done, Usage, WithValue},
    redact::redact,
    way::{SKIP, UNSKIP},
};

/// State's own ways. The kit adds its two to every service.
pub(crate) const WAYS: &[&str] = &["rebuild"];
/// The kinds of published documents. Any other `doc.state.*` is state's own.
const KINDS: &[&str] = &[
    "host", "seat", "unit", "task", "pr", "timeline", "thread", "usual", "day",
];
/// The names of a task's state in `doc.state.task.v1`.
const STATES: [&str; 10] = [
    "QUEUED",
    "CODING",
    "FIXING",
    "REVIEWING",
    "DEBUGGING",
    "BUILDING",
    "TESTING",
    "LANDING",
    "WAITING",
    "DONE",
];
/// The names of a task's wait cause in `doc.state.task.v1`.
const WAITS: [&str; 13] = [
    "review",
    "signoff",
    "build",
    "test",
    "queue",
    "owner",
    "hold",
    "room",
    "allowance",
    "family",
    "push",
    "change",
    "turn",
];
const USAGE: &str = "status [--repo REPO] [--state STATE] [--for WAIT] [--limit N] | \
    status REPO#N | status day [YYYY-MM-DD] | status usual [REPO] | state health | \
    state get KEY | state list KIND [--prefix PREFIX] [--limit N | --count] | \
    state override [WAY ITEM --reason REASON [--thread ID] [--id ID]]";

pub async fn rules(hub: &dyn Hub, name: &str) -> Result<Option<Value>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    ensure!(
        schema::accepts("doc.rules.v2", &doc.value),
        "invalid rules document: `hgl-ai rules revert N --reason TEXT` takes a change back"
    );
    Ok(Some(doc.value))
}

/// How many seconds the rules keep a timeline after its task ends.
fn kept(rules: &Value) -> i64 {
    let s = text(&rules["timeline_kept"]).trim();
    let (n, scale) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        Some(b'd') => (&s[..s.len() - 1], 86400),
        _ => (s, 1),
    };
    if n.is_empty() {
        0
    } else {
        n.parse::<i64>().unwrap_or(i64::MAX).saturating_mul(scale)
    }
}

fn check_unit_part(first: &Value, part: &Value, n: u64) -> Result<()> {
    ensure!(
        first["withdrawn"] != true
            && part["withdrawn"] != true
            && part["part"] == n
            && part["unit"] == first["unit"]
            && part["folded"] == first["folded"]
            && first["set_id"].is_string()
            && part["set_id"] == first["set_id"],
        parts_differ(text(&first["unit"]))
    );
    Ok(())
}

// Also seen while state writes them. After a rebuild the next event folds all.
fn parts_differ(unit: &str) -> String {
    format!(
        "the parts of a unit's document do not fit together: read again, and if that stays, \
         `hgl-ai state override rebuild unit.{} --reason TEXT` has them folded again",
        token(unit)
    )
}

// `key` is what a rebuild can name: a part only of a unit's document.
fn part_missing(root: &str, key: &str) -> String {
    format!(
        "a part of {} is missing: read again, and if that stays, \
         `hgl-ai state override rebuild {} --reason TEXT` has it folded again",
        single_line(root, 256),
        single_line(key, 256)
    )
}

/// The first later part of `name` that is not withdrawn.
async fn later_part(hub: &dyn Hub, name: &str) -> Result<Option<String>> {
    for key in hub.doc_keys(&format!("doc.state.{name}.")).await? {
        if let Some(doc) = hub.doc_get(&key).await?
            && doc.value["withdrawn"] != true
        {
            return Ok(key.strip_prefix("doc.state.").map(str::to_owned));
        }
    }
    Ok(None)
}

/// Whether the rules no longer keep the timeline whose first part is `first`.
fn past_keeping(first: &Value, rules: &Value, now: hgl_ai_kit::Time) -> bool {
    parse_stamp(text(&first["done_at"]))
        .is_some_and(|done| (now - done).num_seconds() >= kept(rules))
}

/// Why an ended task's timeline is no longer shown, in words for a person.
/// `first` is the timeline's first part.
pub(crate) async fn expired(hub: &dyn Hub, first: &Value) -> Result<Option<String>> {
    if parse_stamp(text(&first["done_at"])).is_none() {
        return Ok(None);
    }
    let Some(rules) = rules(hub, "doc.rules.rules").await? else {
        return Ok(None);
    };
    if !past_keeping(first, &rules, hub.clock().now()) {
        return Ok(None);
    }
    let rule = match rules["timeline_kept"].as_str() {
        Some(s) => format!(
            "the rules keep it for {} after a task ends (timeline_kept)",
            single_line(s.trim(), 64)
        ),
        None => "the rules set no time to keep it after a task ends (timeline_kept)".into(),
    };
    Ok(Some(format!(
        "the timeline of {}#{} is no longer kept: the task ended at {} and {rule}; \
         `hgl-ai rules set timeline_kept VALUE --reason TEXT` changes that",
        single_line(text(&first["repo"]), 128),
        first["issue"],
        text(&first["done_at"]),
    )))
}

async fn get(hub: &dyn Hub, key: &str) -> Result<hgl_ai_kit::Doc> {
    let (doc, root) = read(hub, key).await?;
    if key
        .strip_prefix("doc.state.")
        .unwrap_or(key)
        .starts_with("timeline.")
        && let Some(why) = expired(hub, &root.as_ref().unwrap_or(&doc).value).await?
    {
        bail!(why)
    }
    Ok(doc)
}

/// Whether `name`, without `doc.state.`, is of a later part of a document.
fn is_later_part(name: &str) -> bool {
    let names = name.split('.').count();
    match name.split('.').next() {
        Some("unit") => names == 3,
        Some("timeline" | "thread") => names == 4,
        _ => false,
    }
}

/// The document, and the first part if the key names a later one.
async fn read(hub: &dyn Hub, key: &str) -> Result<(hgl_ai_kit::Doc, Option<hgl_ai_kit::Doc>)> {
    let name = key.strip_prefix("doc.state.").unwrap_or(key);
    ensure!(
        name.split('.')
            .next()
            .is_some_and(|kind| KINDS.contains(&kind)),
        "unknown state key"
    );
    let names = name.split('.').count();
    let of_unit = name.starts_with("unit.");
    let of_task = name.starts_with("timeline.") || name.starts_with("thread.");
    let unit_part = of_unit && is_later_part(name);
    let task_part = of_task && is_later_part(name);
    let count = |first: &Value| first["parts"].as_u64().unwrap_or(1);
    let stored = hub.doc_get(&format!("doc.state.{name}")).await?;
    let Some(doc) = stored.filter(|d| d.value["withdrawn"] != true) else {
        // Its other parts can tell that it should be there.
        if (unit_part || task_part)
            && let Some((root, n)) = name.rsplit_once('.')
            && let Ok(n) = n.parse::<u64>()
            && let Some(first) = hub.doc_get(&format!("doc.state.{root}")).await?
            && first.value["withdrawn"] != true
        {
            let key = if of_unit { name } else { root };
            ensure!(
                !(2..=count(&first.value)).contains(&n),
                part_missing(root, key)
            );
        } else if ((of_unit && names == 2) || (of_task && names == 3))
            && let Some(later) = later_part(hub, name).await?
        {
            bail!(part_missing(name, if of_unit { &later } else { name }));
        }
        bail!("no such document")
    };
    let root = if unit_part || task_part {
        let (root, n) = name.rsplit_once('.').unwrap();
        let first = hub
            .doc_get(&format!("doc.state.{root}"))
            .await?
            .filter(|first| first.value["withdrawn"] != true)
            .with_context(|| part_missing(root, if of_unit { name } else { root }))?;
        let n = n.parse::<u64>()?;
        ensure!((2..=count(&first.value)).contains(&n), "no such part");
        if unit_part {
            check_unit_part(&first.value, &doc.value, n)?;
        }
        Some(first)
    } else {
        None
    };
    Ok((doc, root))
}
// doc.rules.v2 supplies queue_priority but not v2's github.repos list.
// Use repository name for otherwise equal, unranked creation instants.
fn prioritise(tasks: &mut [Value], first: &[Value]) {
    let rank = |repo: &Value| first.iter().position(|f| f == repo).unwrap_or(first.len());
    tasks.sort_by_key(|v| {
        (
            !v["queue"].is_object(),
            !v["priority"].as_bool().unwrap_or(false),
            rank(&v["repo"]),
            chrono::DateTime::parse_from_rfc3339(text(&v["queue"]["created_at"])).ok(),
            text(&v["repo"]).to_owned(),
            v["issue"].as_u64(),
        )
    });
}
async fn all(hub: &dyn Hub, kind: &str) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    for name in hub.doc_keys(&format!("doc.state.{kind}.")).await? {
        if kind == "unit" && name.split('.').count() != 4 {
            continue;
        }
        if let Some(doc) = hub.doc_get(&name).await?
            && doc.value["withdrawn"] != true
        {
            let index = values.len();
            values.push(doc.value);
            if kind == "unit" {
                for n in 2..=values[index]["parts"].as_u64().unwrap_or(1) {
                    let part = hub
                        .doc_get(&format!("{name}.{n}"))
                        .await?
                        .with_context(|| parts_differ(text(&values[index]["unit"])))?
                        .value;
                    check_unit_part(&values[index], &part, n)?;
                    values.push(part);
                }
            }
        }
    }
    Ok(values)
}

/// What `state list` was asked for.
struct ListRequest<'a> {
    kind: &'a str,
    prefix: Option<&'a str>,
    limit: Option<usize>,
    count: bool,
}

/// A count of one or more, in digits alone.
fn positive(value: &str) -> Option<usize> {
    value
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| value.parse().ok())
        .flatten()
        .filter(|&n| n > 0)
}

fn list_request<'a>(args: &[&'a str]) -> Result<ListRequest<'a>, Usage> {
    let usage = |why: String| {
        let kinds = KINDS.join(", ");
        Usage(format!(
            "{why}: state list KIND [--prefix PREFIX] [--limit N | --count], \
             where KIND is one of {kinds}"
        ))
    };
    let Some((&kind, options)) = args.split_first() else {
        return Err(usage("no kind".into()));
    };
    if !KINDS.contains(&kind) {
        return Err(usage(format!("unknown kind {kind:?}")));
    }
    let mut request = ListRequest {
        kind,
        prefix: None,
        limit: None,
        count: false,
    };
    let mut options = options.iter().copied();
    while let Some(option) = options.next() {
        match option {
            "--prefix" if request.prefix.is_none() => {
                let value = options.next().filter(|value| !value.starts_with("--"));
                let Some(value) = value else {
                    return Err(usage("--prefix needs a value".into()));
                };
                request.prefix = Some(value);
            }
            "--limit" if request.limit.is_none() => {
                let Some(value) = options.next() else {
                    return Err(usage("--limit needs a value".into()));
                };
                let Some(n) = positive(value) else {
                    let shown = single_line(value, 128);
                    return Err(usage(format!("\"{shown}\" is no positive integer")));
                };
                request.limit = Some(n);
            }
            "--count" if !request.count => request.count = true,
            other => return Err(usage(format!("unexpected argument {other:?}"))),
        }
    }
    if request.count && request.limit.is_some() {
        return Err(usage("--count and --limit do not go together".into()));
    }
    Ok(request)
}

/// The documents of one kind that `state get` shows, one entry each: a later part
/// is counted in the `parts` of its first. With `--count` only how many there are.
async fn list(hub: &dyn Hub, args: &[&str]) -> Result<Done> {
    let ListRequest {
        kind,
        prefix,
        limit,
        count,
    } = list_request(args)?;
    let prefix = prefix.unwrap_or_default();
    let rules = if kind == "timeline" {
        rules(hub, "doc.rules.rules").await?
    } else {
        None
    };
    let under = format!("doc.state.{kind}.");
    let mut listed = Vec::new();
    let mut lines = String::new();
    let mut matching = 0_usize;
    for name in hub.doc_keys(&under).await? {
        if limit.is_some_and(|limit| matching >= limit) {
            break;
        }
        let key = name.strip_prefix("doc.state.").unwrap_or(&name);
        if !name[under.len()..].starts_with(prefix) || is_later_part(key) {
            continue;
        }
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        if doc.value["withdrawn"] == true
            || rules
                .as_ref()
                .is_some_and(|rules| past_keeping(&doc.value, rules, hub.clock().now()))
        {
            continue;
        }
        matching += 1;
        if count {
            continue;
        }
        writeln!(lines, "{}", single_line(key, 512))?;
        let mut entry = json!({"key":key,"revision":doc.revision,"value":doc.value});
        mask(&mut entry);
        listed.push(entry);
    }
    if count {
        let mut value = json!({"kind":kind,"prefix":prefix,"count":matching});
        mask(&mut value);
        return Ok(Done::new(value, format!("{matching}\n")));
    }
    Ok(Done::new(Value::Array(listed), lines))
}

/// `state override` alone lists the ways.
pub fn ways(args: &[String]) -> Option<Done> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    matches!(args.as_slice(), ["state", "override"] | ["override"]).then(|| {
        let ways = [WAYS, &[SKIP, UNSKIP]].concat();
        Done::new(json!(ways), ways.join("\n"))
    })
}

// A way names one document by its key or one message by its id. The key may
// omit `doc.state.`, as for `state get`.
fn override_request(args: &[&str]) -> Result<Draft> {
    let usage = || Usage(USAGE.into());
    let [way, item, options @ ..] = args else {
        return Err(usage().into());
    };
    if !WAYS.contains(way) && ![SKIP, UNSKIP].contains(way) {
        return Err(Usage(format!("no way {way:?}; `state override` lists them")).into());
    }
    let id = match *way {
        "rebuild" if !item.starts_with("doc.") => format!("doc.state.{item}"),
        _ => (*item).to_owned(),
    };
    let mut body = json!({"way":way,"item":{"id":id}});
    let mut request = None;
    let (options, rest) = options.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(usage().into());
    }
    for [option, value] in options {
        let field = match *option {
            "--reason" => "reason",
            "--thread" => "thread",
            "--id" if request.is_none() && hgl_ai_kit::hub::is_id(value) => {
                request = Some(*value);
                continue;
            }
            _ => return Err(usage().into()),
        };
        if body.get(field).is_some() {
            return Err(usage().into());
        }
        body[field] = json!(value);
    }
    if text(&body["reason"]).trim().is_empty() {
        return Err(Usage("an override needs --reason REASON".into()).into());
    }
    let ov: Override = serde_json::from_value(body.clone())?;
    ov.check().map_err(anyhow::Error::msg)?;
    // The first version that has the target, so that an older service reads what
    // it can. The kit's own ways are of every version.
    let version = [1, 2]
        .into_iter()
        .find(|v| schema::accepts(&format!("override.state.v{v}"), &body));
    // The request has no such key yet, but any rebuild makes the next read a full one.
    let other = if id.starts_with("doc.state.usual.") || id.starts_with("doc.state.day.") {
        " by its key: `hgl-ai state override rebuild` of another document, such as a task's, \
         has the next event fold this one again too, if events give it, but no day that began \
         more than 14 days ago. One that no event gives stays (hgl-ai#4777)"
    } else {
        ""
    };
    ensure!(
        !WAYS.contains(way) || version.is_some(),
        "{} is no document that state can rebuild{other}",
        single_line(&id, 256)
    );
    let draft = Draft::new("req.state.override", body).v(version.unwrap_or(1));
    Ok(match request {
        Some(id) => draft.id(id),
        None => draft,
    })
}

// The hub takes this request from the operator's identity alone.
async fn send_override(hub: &dyn Hub, args: &[&str]) -> Result<Done> {
    let until = hub.clock().now() + chrono::Duration::minutes(5);
    let reply = match hub.request(override_request(args)?, until).await? {
        Answer::Reply(m) => m.body,
        // State may still act. Only the same id asks about the same request.
        Answer::NoAnswer { id } => {
            return Err(WithValue::new(
                anyhow::anyhow!("no answer, so the outcome is unknown; ask again with --id {id}"),
                json!({"id":id}),
            )
            .into());
        }
    };
    let (id, answer) = Reply::of(&reply).context("invalid reply")?;
    if answer.state == State::Refused {
        let reason = answer.with_reason().reason.unwrap_or_default();
        let why = format!("refused {id}: {}", single_line(&reason, 1024));
        return Err(WithValue::new(anyhow::Error::msg(why), reply).into());
    }
    let again = if answer.repeated { " before" } else { "" };
    Ok(Done::new(reply, format!("done{again} {id}")))
}

/// Which tasks `status` lists. Hosts, seats and units are always all shown.
#[derive(Default)]
struct Filter {
    repo: Option<String>,
    state: Option<String>,
    wait: Option<String>,
    limit: Option<usize>,
}

impl Filter {
    fn read(options: &[&str]) -> Result<Self, Usage> {
        let mut filter = Self::default();
        let (options, rest) = options.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(Usage(USAGE.into()));
        }
        for [option, value] in options {
            match *option {
                "--repo" if filter.repo.is_none() => {
                    // The contract lets a name start with `-`. Here `--` is the next flag.
                    if value.starts_with("--")
                        || !schema::field("doc.state.task.v1", "repo", &json!(value))
                    {
                        return Err(Usage(format!("{value:?} is no repository name; {USAGE}")));
                    }
                    filter.repo = Some((*value).to_owned());
                }
                "--state" if filter.state.is_none() => {
                    let name = value.to_ascii_uppercase();
                    if !STATES.contains(&name.as_str()) {
                        let states = STATES.join(", ");
                        return Err(Usage(format!(
                            "{value:?} is no state; the states: {states}"
                        )));
                    }
                    filter.state = Some(name);
                }
                "--for" if filter.wait.is_none() => {
                    let name = value.to_ascii_lowercase();
                    if !WAITS.contains(&name.as_str()) {
                        let waits = WAITS.join(", ");
                        let shown = single_line(value, 128);
                        return Err(Usage(format!(
                            "\"{shown}\" is no wait cause; the wait causes: {waits}"
                        )));
                    }
                    filter.wait = Some(name);
                }
                "--limit" if filter.limit.is_none() => {
                    let Some(n) = positive(value) else {
                        let shown = single_line(value, 128);
                        let msg = format!("\"{shown}\" is no positive integer; {USAGE}");
                        return Err(Usage(msg));
                    };
                    filter.limit = Some(n);
                }
                _ => return Err(Usage(USAGE.into())),
            }
        }
        Ok(filter)
    }

    fn takes(&self, task: &Value) -> bool {
        let is = |wanted: &Option<String>, found: &Value| {
            wanted.as_deref().is_none_or(|w| found.as_str() == Some(w))
        };
        is(&self.repo, &task["repo"])
            && is(&self.state, &task["state"]["name"])
            && is(&self.wait, &task["state"]["for"])
    }
}

/// Whether `s` is a valid `YYYY-MM-DD` calendar date.
fn is_day(s: &str) -> bool {
    schema::field("doc.state.day.v1", "day", &json!(s))
        && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// Read `doc.state.day.<date>` and render its summary lines.
async fn status_day(hub: &dyn Hub, args: &[&str]) -> Result<Done> {
    let date = match args {
        [] => hub.clock().now().format("%Y-%m-%d").to_string(),
        [date] if is_day(date) => (*date).to_owned(),
        [date] => {
            let shown = single_line(date, 128);
            let msg = format!("\"{shown}\" is no YYYY-MM-DD date; {USAGE}");
            return Err(Usage(msg).into());
        }
        _ => return Err(Usage(USAGE.into()).into()),
    };
    let mut doc = read(hub, &format!("day.{date}")).await?.0.value;
    mask(&mut doc);
    let shown_day = if text(&doc["day"]).is_empty() {
        date.as_str()
    } else {
        text(&doc["day"])
    };
    let shown_day = single_line(shown_day, 32);
    let items = rows(&doc["lines"]);
    let count = items.len();
    let word = if count == 1 { "line" } else { "lines" };
    let mut lines = String::new();
    match doc["cut"].as_u64() {
        Some(n) => writeln!(lines, "{shown_day} ({count} {word}, {n} cut)")?,
        None => writeln!(lines, "{shown_day} ({count} {word})")?,
    }
    for r in items {
        let mut detail = single_line(text(&r["text"]), 512);
        if r["kind"] == "landing"
            && let Some(repo) = r["repo"].as_str()
        {
            let target = if let Some(issue) = r["issue"].as_u64() {
                format!("{}#{issue}", single_line(repo, 128))
            } else if let Some(pr) = r["pr"].as_u64() {
                format!("{} PR #{pr}", single_line(repo, 128))
            } else {
                String::new()
            };
            if !target.is_empty() && !detail.starts_with(&target) {
                detail = format!("{target}: {detail}");
            }
        }
        writeln!(
            lines,
            "{} {} {}",
            single_line(text(&r["at"]), 32),
            single_line(text(&r["kind"]), 32),
            detail
        )?;
    }
    Ok(Done::new(doc, lines))
}

/// Format a whole-second duration cleanly for a person.
fn format_duration(mut seconds: u64) -> String {
    if seconds == 0 {
        return "0s".into();
    }
    let mut out = String::new();
    for (unit, size) in [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)] {
        let n = seconds / size;
        if n > 0 {
            write!(out, "{n}{unit}").unwrap();
            seconds %= size;
        }
    }
    out
}

/// Render one or more `doc.state.usual.<repo>` documents as a table.
fn render_usual(docs: &[Value]) -> Result<String> {
    let mut lines = String::from("REPO STEP UNIT USUAL COUNT\n");
    for doc in docs {
        let repo = single_line(text(&doc["repo"]), 128);
        for r in rows(&doc["rows"]) {
            let state = single_line(text(&r["state"]), 32);
            let step = match r["for"].as_str() {
                Some(on) if !on.is_empty() => format!("{state}:{}", single_line(on, 32)),
                _ => state,
            };
            let unit = match r["unit"].as_str() {
                Some(u) if !u.is_empty() => single_line(u, 64),
                _ => "(all)".into(),
            };
            let usual = format_duration(r["usual_s"].as_u64().unwrap_or(0));
            let count = r["count"].as_u64().unwrap_or(0);
            writeln!(lines, "{repo} {step} {unit} {usual} {count}")?;
        }
    }
    Ok(lines)
}

/// Read `doc.state.usual.<repo>`, or every `doc.state.usual.*` when `REPO` is omitted.
async fn status_usual(hub: &dyn Hub, args: &[&str]) -> Result<Done> {
    match args {
        [] => {
            let mut docs = all(hub, "usual").await?;
            docs.sort_by(|a, b| text(&a["repo"]).cmp(text(&b["repo"])));
            for doc in &mut docs {
                mask(doc);
            }
            let lines = render_usual(&docs)?;
            Ok(Done::new(Value::Array(docs), lines))
        }
        [repo] => {
            if repo.starts_with("--") || !schema::field("doc.state.usual.v1", "repo", &json!(repo))
            {
                let shown = single_line(repo, 128);
                let msg = format!("\"{shown}\" is no repository name; {USAGE}");
                return Err(Usage(msg).into());
            }
            let key = format!("usual.{}", token(repo));
            let mut doc = read(hub, &key).await?.0.value;
            mask(&mut doc);
            let lines = render_usual(std::slice::from_ref(&doc))?;
            Ok(Done::new(doc, lines))
        }
        _ => Err(Usage(USAGE.into()).into()),
    }
}

/// What usage stated for the task (`figure.v1`). State counts nothing.
fn cost_text(figure: &Value) -> Option<String> {
    let tokens = format!(
        "{} tokens in, {} out",
        figure["input_tokens"].as_u64()?,
        figure["output_tokens"].as_u64()?
    );
    let Some(cost) = figure["cost"].as_f64() else {
        return Some(tokens);
    };
    let cost = if cost > 0.0 && cost < 0.01 {
        "<0.01".to_owned()
    } else {
        format!("{cost:.2}")
    };
    Some(format!("{cost} {}, {tokens}", text(&figure["currency"])))
}

/// One line on the task from its own document.
fn summary(task: &Value) -> String {
    let mut line = format!("{}#{}", text(&task["repo"]), task["issue"]);
    for field in ["name", "since"] {
        if let Some(s) = task["state"][field].as_str() {
            line += &format!(" {s}");
        }
    }
    if let Some(pr) = task["pr"]["number"].as_u64() {
        line += &format!(" PR #{pr}");
    }
    if let Some(place) = task["landed"]["place"].as_u64() {
        line += &format!(" landed at EVT/{place}");
    }
    if let Some(cost) = cost_text(&task["cost"]) {
        line += &format!(" cost {cost}");
    }
    single_line(&line, 512)
}

pub async fn run(hub: &dyn Hub, args: &[String]) -> Result<Done> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["state", "get", key] | ["get", key] => {
            let d = get(hub, key).await?;
            let mut shown = d.value.clone();
            mask(&mut shown);
            let text = escape_json(&serde_json::to_string_pretty(&shown)?);
            Ok(Done::new(
                json!({"key":key,"revision":d.revision,"value":shown}),
                text,
            ))
        }
        ["state", "list", rest @ ..] | ["list", rest @ ..] => list(hub, rest).await,
        ["state", "override", rest @ ..] | ["override", rest @ ..] => {
            send_override(hub, rest).await
        }
        ["status", "day", rest @ ..] => status_day(hub, rest).await,
        ["status", "usual", rest @ ..] => status_usual(hub, rest).await,
        ["status", task] if !task.starts_with("--") => {
            let (repo, issue) = task.rsplit_once('#').context("expected REPO#N")?;
            let key = format!("timeline.{}.{}", token(repo), issue.parse::<u64>()?);
            let first = read(hub, &key).await?.0.value;
            // The timeline is no record, but the task's own document stays.
            if let Some(why) = expired(hub, &first).await? {
                let mut task = read(hub, &key.replacen("timeline", "task", 1))
                    .await?
                    .0
                    .value;
                mask(&mut task);
                let line = summary(&task);
                return Ok(Done::new(
                    json!({"task":task,"timeline":null,"why":why}),
                    format!("{line}\n{why}\n"),
                ));
            }
            let mut history = rows(&first["rows"]).to_vec();
            for p in 2..=first["parts"].as_u64().unwrap_or(1) {
                history.extend_from_slice(rows(
                    &read(hub, &format!("{key}.{p}")).await?.0.value["rows"],
                ));
            }
            // Only the text has the summary: with `--json` the rows stay a list.
            let mut lines = String::new();
            let own = format!("doc.state.{}", key.replacen("timeline", "task", 1));
            if let Some(task) = hub.doc_get(&own).await?
                && task.value["withdrawn"] != true
            {
                writeln!(lines, "{}", summary(&task.value))?;
            }
            for r in &history {
                writeln!(
                    lines,
                    "{} {} {} {} {}",
                    r["place"],
                    text(&r["at"]),
                    text(&r["state"]),
                    text(&r["kind"]),
                    text(&r["summary"])
                )?;
            }
            Ok(Done::new(json!(history), lines))
        }
        ["status", options @ ..] => {
            let filter = Filter::read(options)?;
            let mut tasks = all(hub, "task").await?;
            tasks.retain(|t| filter.takes(t));
            let rules = hub.doc_get("doc.rules.rules").await?;
            let first = rules
                .as_ref()
                .map(|d| rows(&d.value["queue_priority"]))
                .unwrap_or_default();
            prioritise(&mut tasks, first);
            if let Some(limit) = filter.limit {
                tasks.truncate(limit);
            }
            let hosts = all(hub, "host").await?;
            let seats = all(hub, "seat").await?;
            let mut lines = String::from("TASK STATE SINCE WAIT WORKERS\n");
            for t in &tasks {
                let workers = rows(&t["workers"])
                    .iter()
                    .map(|w| {
                        if w["worker"]["role"] == "pin" {
                            return format!("pin ({})", text(&w["host"]));
                        }
                        format!(
                            "{} {}@{} ({})",
                            text(&w["worker"]["role"]),
                            text(&w["model"]),
                            text(&w["account"]),
                            text(&w["host"])
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let workers = if workers.is_empty() {
                    current_implementor(rows(&t["trees"]))
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    workers
                };
                let held = t["waits"]["detail"] == HELD_ASSIGN;
                writeln!(
                    lines,
                    "{}#{} {} {} {}{} {}",
                    text(&t["repo"]),
                    t["issue"],
                    text(&t["state"]["name"]),
                    text(&t["state"]["since"]),
                    text(&t["state"]["for"]),
                    if held { " (assign waits)" } else { "" },
                    single_line(&workers, 1024)
                )?;
            }
            for h in &hosts {
                writeln!(lines, "{}", host_line(h, &seats))?;
            }
            // The full wire stays in the unit document. Status lists
            // identifiers and positions only, never a note or event body.
            let mut aside = Vec::new();
            let mut overrides = Vec::new();
            for unit in all(hub, "unit").await? {
                for record in rows(&unit["overrides"]) {
                    let mut summary = pick(
                        record,
                        &["request", "way", "by", "outcome", "time", "place"],
                    );
                    summary["unit"] = unit["unit"].clone();
                    summary["item"] = pick(&record["item"], &["id", "repo", "pr", "head", "at"]);
                    let reason = redact(text(&record["reason"]));
                    summary["reason"] = json!(reason.chars().take(200).collect::<String>());
                    mask(&mut summary);
                    overrides.push(summary);
                }
                for item in rows(&unit["aside"]) {
                    let id = &item["message"]["env"]["id"];
                    let place = &item["place"];
                    writeln!(
                        lines,
                        "{} set aside {} at {}/{}",
                        single_line(text(&unit["unit"]), 128),
                        single_line(text(id), 256),
                        single_line(text(&place["stream"]), 48),
                        place["seq"]
                    )?;
                    let mut shown = pick(item, &["place", "since", "skip"]);
                    shown["unit"] = unit["unit"].clone();
                    shown["id"] = id.clone();
                    aside.push(shown);
                }
            }
            let mut result = json!({"tasks":tasks,"hosts":hosts,"seats":seats,"aside":aside});
            mask(&mut result);
            overrides.sort_by_key(|v| v["place"]["seq"].as_u64());
            for r in &overrides {
                let show = |field: &str| single_line(text(&r[field]), 200);
                writeln!(
                    lines,
                    "{} override {} {} {} by {} at EVT/{} {}",
                    show("unit"),
                    show("request"),
                    show("way"),
                    show("outcome"),
                    show("by"),
                    r["place"]["seq"],
                    show("reason")
                )?;
            }
            result["overrides"] = Value::Array(overrides);
            Ok(Done::new(result, lines))
        }
        _ => Err(Usage(USAGE.into()).into()),
    }
}
// gh/state.rs current_trees and current_implementor. The row already
// restricts the join to this repository and issue. A tie must agree.
fn current_implementor(trees: &[Value]) -> Option<&str> {
    let mine = || trees.iter().filter(|tree| tree["review"] != true);
    let handoff = |tree: &Value| tree["handoff"]["seq"].as_u64();
    let newest = mine().map(handoff).max()?;
    let mut current = mine().filter(|tree| handoff(tree) == newest);
    let first = current.next()?["seat"].as_str()?;
    (!matches!(first, "all" | "owner" | "console" | "screen" | "precheck")
        && current.all(|tree| tree["seat"] == first))
    .then_some(first)
}
// Structured output keeps each value whole. Only secrets are masked, and
// JSON has its own escapes. The text for a person goes through single_line.
fn mask(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for field in m.values_mut() {
                mask(field)
            }
        }
        Value::Array(a) => {
            for field in a {
                mask(field)
            }
        }
        Value::String(s) => *s = redact(s),
        _ => {}
    }
}
fn host_line(h: &Value, seats: &[Value]) -> String {
    let joined = seats
        .iter()
        .filter(|s| s["host"] == h["host"])
        .chain(rows(&h["seats"]));
    let turns = joined.clone().filter(|s| s.get("turn").is_some()).count();
    let names: Vec<_> = joined
        .map(|s| {
            let mut runtime = text(&s["runtime"]).to_owned();
            if let Some(profile) = s["profile"].as_str() {
                runtime.push('@');
                runtime.push_str(profile);
            }
            let mut line = format!(
                "{} {}/{}/{}",
                s["seat"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| fleet::address(&s["parts"])),
                text(&s["role"]),
                runtime,
                text(&s["model"])
            );
            if let Some(e) = s["effort"].as_str() {
                line += &format!(" effort {e}");
            }
            if let Some(turn) = s.get("turn") {
                line += &match Task::read(&turn["task"]) {
                    None => " (in a turn: inbox)".into(),
                    Some(k) => format!(
                        " (in a turn: {}#{}{})",
                        k.repo,
                        k.issue,
                        if turn["review"] == true {
                            " review"
                        } else {
                            ""
                        }
                    ),
                };
            }
            if let Some(held) = s.get("held") {
                let id = held.get("id").map(|n| format!(" #{n}")).unwrap_or_default();
                line += &format!(
                    " (held{id}, {} queued: {})",
                    held["queued"],
                    text(&held["reason"])
                );
            }
            single_line(&line, 512)
        })
        .collect();
    let seats = if names.is_empty() {
        "no seats".into()
    } else {
        names.join(", ")
    };
    let mut bridge = String::new();
    if let Some(b) = h.get("bridge") {
        bridge = format!(" bridge {}", b["pid"]);
        if b["upgrading"] == true {
            bridge += &format!(" (upgrading: {turns} turns left)");
        }
    }
    for k in ["main_node", "can_sleep", "portable"] {
        if h[k] == true {
            bridge += &format!(" {}", k.replace('_', "-"));
        }
    }
    if let Some(power) = h["power"]["state"].as_str().filter(|s| *s != "awake") {
        bridge += &format!(" {power}");
    }
    format!(
        "{}{bridge} at {} memcap {}G free {} GB: {seats}",
        text(&h["host"]),
        text(&h["updated_at"]),
        h["memcap_gb"],
        h["work_root_free_gb"]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_verdict_follows_the_newest_handoff_into_a_reused_tree() {
        let mut trees = [
            json!({"seat":"w1","handoff":{"seq":3}}),
            json!({"seat":"w2","handoff":{"seq":4}}),
            json!({"seat":"r1","review":true,"handoff":{"seq":9}}),
        ];
        assert_eq!(current_implementor(&trees), Some("w2"));
        trees[0]["handoff"]["seq"] = json!(4);
        assert_eq!(current_implementor(&trees), None);
        trees[0]["handoff"]["seq"] = json!(5);
        assert_eq!(current_implementor(&trees), Some("w1"));
    }
    #[test]
    fn the_states_of_the_filter_are_those_of_the_contract() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../contracts/state/doc.state.task.v1.schema.json"
        ))
        .unwrap();
        assert_eq!(
            schema["properties"]["state"]["properties"]["name"]["enum"],
            json!(STATES)
        );
        assert_eq!(
            schema["properties"]["state"]["properties"]["for"]["enum"],
            json!(WAITS)
        );
    }
    #[test]
    fn duration_and_day_helpers_validate_and_format() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(90), "1m30s");
        assert_eq!(format_duration(2_400), "40m");
        assert_eq!(format_duration(3_600), "1h");
        assert_eq!(format_duration(3_665), "1h1m5s");
        assert_eq!(format_duration(86_400), "1d");
        assert_eq!(format_duration(90_061), "1d1h1m1s");
        assert!(is_day("2026-12-22"));
        assert!(is_day("2024-02-29"));
        for bad in [
            "2026-2-5",
            "2026-13-01",
            "2026-02-30",
            "20261222",
            "",
            "--json",
        ] {
            assert!(!is_day(bad), "{bad}");
        }
    }
    #[test]
    fn a_task_line_has_the_cost_that_usage_stated() {
        let mut task = json!({"repo":"demo","issue":7,"pr":{"number":9},
            "state":{"name":"CODING","since":"20261219T150000Z"}});
        let line = "demo#7 CODING 20261219T150000Z PR #9";
        assert_eq!(summary(&task), line);
        task["cost"] = json!({"input_tokens":1200,"output_tokens":310});
        assert_eq!(
            summary(&task),
            format!("{line} cost 1200 tokens in, 310 out")
        );
        for (cost, shown) in [(4.8, "4.80"), (0.004, "<0.01"), (0.0, "0.00")] {
            task["cost"]["cost"] = json!(cost);
            task["cost"]["currency"] = json!("USD");
            assert_eq!(
                summary(&task),
                format!("{line} cost {shown} USD, 1200 tokens in, 310 out")
            );
        }
    }
    #[test]
    fn the_queue_by_repository_priority() {
        let mut queue=[("alpha",105,true,1),("beta",8,true,2),("alpha",101,false,3),
            ("beta",3,false,3),("gamma",21,false,4),("alpha",107,false,5)]
            .map(|(repo,issue,priority,age)|json!({"repo":repo,"issue":issue,"priority":priority,"queue":{"created_at":format!("2026-01-01T00:00:{age:02}Z")}}));
        let numbers = |q: &[Value]| {
            q.iter()
                .map(|v| v["issue"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        let original = queue.clone();
        prioritise(&mut queue, &[json!("gamma"), json!("beta")]);
        assert_eq!(numbers(&queue), [8, 105, 21, 3, 101, 107]);
        queue = original;
        prioritise(&mut queue, &[]);
        assert_eq!(numbers(&queue), [105, 8, 101, 3, 21, 107]);
    }
    #[test]
    fn joined_seats_count_for_upgrade_and_reserved_seats_never_implement() {
        for name in ["owner", "all", "console", "screen", "precheck"] {
            assert_eq!(current_implementor(&[json!({"seat":name})]), None);
        }
        let h = json!({"host":"lab","bridge":{"pid":23,"upgrading":true}});
        let line = host_line(
            &h,
            &[
                json!({"seat":"impl","host":"lab","role":"implementor","runtime":"codex","profile":"work","model":"sample","turn":{}}),
                json!({"host":"other","turn":{}}),
            ],
        );
        assert!(
            line.contains("1 turns left") && line.contains("codex@work/sample"),
            "{line}"
        );
    }
    #[test]
    fn host_lines() {
        let mut h = json!({"host":"build-1","seats":[{"seat":"w3","role":"implementor","runtime":"codex","model":"gpt-6.1-sol"}],
            "memcap_gb":64,"work_root_free_gb":812,"updated_at":"20261127T083000Z"});
        assert_eq!(
            host_line(&h, &[]),
            "build-1 at 20261127T083000Z memcap 64G free 812 GB: w3 implementor/codex/gpt-6.1-sol"
        );
        h["seats"][0]["effort"] = json!("high");
        assert!(host_line(&h, &[]).ends_with("gpt-6.1-sol effort high"));
        remove(&mut h["seats"][0], &["effort"]);
        h["seats"][0]["turn"] = json!({"task":{"repo":"alpha","issue":7}});
        assert!(host_line(&h, &[]).ends_with("gpt-6.1-sol (in a turn: alpha#7)"));
        h["seats"][0]["held"] = json!({"id":3,"reason":"cutover","queued":2});
        assert!(host_line(&h, &[]).ends_with("(in a turn: alpha#7) (held #3, 2 queued: cutover)"));
        h["seats"] = json!([]);
        assert!(host_line(&h, &[]).ends_with(": no seats"));
    }
}
