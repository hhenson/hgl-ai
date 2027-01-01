//! The architect's turn for `note.distil` notes (hgl-ai#3433, hgl-ai#5110; workflow 13):
//! the lines that workers' handoffs held for context layers. The notes name no task, so the
//! turn has no topic, no tree and no round end. It opens at most one task per layer, or adds
//! a comment to the layer's open task.
use crate::{
    Env,
    bare::{Bare, stopped},
    base,
    distil::MARKER,
    job::{Job, id, matches},
    limits::Limits,
    prepared::Bridge,
    prompt,
    redact::single_line,
    relay::{self, FIND, WRITE},
    soft_limit::Control,
};
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::{Reply, State, hub::key_token};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::Write,
};

const NOTE: &str = "note.distil";
/// The most `distil` notes that one turn takes (hgl-ai#5110).
pub const MAX_NOTES: usize = 50;
pub const REPO: &str = r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$";
const ROLE: &str = r"^[a-z][a-z-]{0,31}$";

/// Why `note send` and `ask` are refused: the turn has no task that they could be about.
pub const NOTHING_SENT: &str = "a turn for a layer's lines sends no note and no question. Open a \
     task with `hgl-ai issue new`, or end with why there is none";

/// Where a layer is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub repo: String,
    /// None for a project's layer, which no row of the rules places.
    pub path: Option<String>,
}

/// One context layer named by notes of the turn.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Core,
    Project(String),
    Role(String),
}

impl Layer {
    pub fn from_note(body: &Value) -> Option<Self> {
        match body["layer"].as_str()? {
            "core" => Some(Self::Core),
            "project" => body["repo"].as_str().map(|s| Self::Project(s.into())),
            "role" => body["role"].as_str().map(|s| Self::Role(s.into())),
            _ => None,
        }
    }

    /// As `--layer` on `hgl-ai issue new` names it.
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        if s == "core" {
            return Ok(Self::Core);
        }
        if let Some(repo) = s.strip_prefix("project:")
            && matches(repo, REPO)
        {
            return Ok(Self::Project(repo.into()));
        }
        if let Some(role) = s.strip_prefix("role:")
            && matches(role, ROLE)
        {
            return Ok(Self::Role(role.into()));
        }
        Err("expected --layer core, project:REPO or role:ROLE".into())
    }

    /// Its `--layer` spelling.
    pub fn flag(&self) -> String {
        match self {
            Self::Core => "core".into(),
            Self::Project(repo) => format!("project:{repo}"),
            Self::Role(role) => format!("role:{role}"),
        }
    }

    /// The layer in words.
    pub fn in_words(&self) -> String {
        match self {
            Self::Core => "the core layer".into(),
            Self::Project(repo) => format!("the project layer of {repo}"),
            Self::Role(role) => format!("the layer of the role {role}"),
        }
    }

    /// The standalone line in a layer-change task's own text, used to find open tasks.
    pub fn marker_line(&self) -> String {
        match self {
            Self::Core => "Layer: core".into(),
            Self::Project(repo) => format!("Layer: project {repo}"),
            Self::Role(role) => format!("Layer: role {role}"),
        }
    }

    /// How the title of a layer-change task starts, matching `distil::title`.
    pub fn title_prefix(&self) -> String {
        match self {
            Self::Core => "Core layer: ".into(),
            Self::Project(repo) => format!("Project layer of {repo}: "),
            Self::Role(role) => format!("Layer of the role {role}: "),
        }
    }
}

/// Whether an open task for the layer was found before the run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Open {
    /// The lowest-numbered open task for this layer.
    Task { number: u64, title: String },
    /// The search succeeded and found none.
    None,
    /// The search gave no answer; the turn goes on.
    Unknown(String),
}

#[derive(Default)]
struct Claim {
    /// The write claimed for this layer: `(key, body)`.
    write: Option<(String, Value)>,
    /// Identical attempts currently in flight for `write`.
    in_flight: usize,
    /// Set once any attempt ends (or is cancelled) without proving nothing was sent.
    maybe_sent: bool,
}

/// Active attempt against a layer's single-write claim. Dropping it releases the claim only
/// when no attempt remains in flight and every attempt proved nothing was sent.
struct Attempt<'a> {
    usable: &'a Usable,
    unsent: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let mut claim = self.usable.written.borrow_mut();
        claim.in_flight -= 1;
        if !self.unsent {
            claim.maybe_sent = true;
        }
        if claim.in_flight == 0 && !claim.maybe_sent {
            claim.write = None;
        }
    }
}

/// What a usable layer needs during the run.
pub struct Usable {
    pub place: Place,
    pub open: Open,
    written: RefCell<Claim>,
}

impl Usable {
    pub fn new(place: Place, open: Open) -> Self {
        Self {
            place,
            open,
            written: RefCell::new(Claim::default()),
        }
    }
}

/// One layer named by notes of the turn, with its notes in delivery order.
pub struct Group {
    pub layer: Layer,
    /// Indices into [`Job::items`].
    pub notes: Vec<usize>,
    pub state: std::result::Result<Usable, String>,
}

/// What [`prepare`] settled for each layer before the run.
pub struct Plan {
    /// Sorted by [`Layer`]: core, projects, roles.
    pub groups: Vec<Group>,
}

impl Plan {
    /// The layer map for `hgl-ai issue new` (`HGL_AI_TURN_LAYERS`).
    pub fn env_json(&self) -> String {
        let map: BTreeMap<String, Option<&str>> = self
            .groups
            .iter()
            .map(|g| {
                let repo = g.state.as_ref().ok().map(|u| u.place.repo.as_str());
                (g.layer.flag(), repo)
            })
            .collect();
        serde_json::to_string(&map).expect("layer map JSON")
    }

    fn group(&self, layer: &Layer) -> Option<&Group> {
        self.groups.iter().find(|g| g.layer == *layer)
    }
}

/// Whether the request is this module's.
pub fn is(v: &Value) -> bool {
    let distil = |i: &Value| i["note"]["env"]["kind"] == NOTE;
    v["role"] == "architect" && v["notes"].as_array().is_some_and(|a| a.iter().any(distil))
}

/// The notes of the turn (1 to 50 `distil` notes). [`Job::parse`] has checked the seat and
/// the binding.
pub fn check(j: &Job) -> Result<()> {
    let items = j.items();
    ensure!(
        (1..=MAX_NOTES).contains(&items.len()),
        "expected 1 to {MAX_NOTES} distil notes"
    );
    ensure!(
        j.create.is_none() && j.owed.is_none() && j.life.is_none() && j.resume().is_none(),
        "expected a bridge's distil note to this seat, which names no task"
    );
    let text = |v: &Value, pattern: &str| v.as_str().is_some_and(|s| matches(s, pattern));
    let line = |l: &Value| {
        l["line"]
            .as_str()
            .is_some_and(|s| (1..=400).contains(&s.chars().count()))
            && l["rests_on"].as_str().is_some_and(|s| !s.is_empty())
    };
    for item in items {
        let (env, body) = (&item.note["env"], &item.note["body"]);
        ensure!(
            env["kind"] == NOTE
                && item.delivery > 0
                && item.seq > 0
                && env["id"].as_str().is_some_and(id)
                && env["v"] == 1
                && text(&env["sender"], r"^bridge\.[a-z0-9][a-z0-9-]{0,31}$")
                && env["to"] == j.seat["name"]
                && env.get("to_parts").is_none()
                && env["about"].get("issue").is_none(),
            "expected a bridge's distil note to this seat, which names no task"
        );
        ensure!(
            match body["layer"].as_str() {
                Some("core") => true,
                Some("project") => text(&body["repo"], REPO),
                Some("role") => text(&body["role"], ROLE),
                _ => false,
            } && body["lines"]
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(line)),
            "a distil note has a layer and at least one line with its record"
        );
    }
    Ok(())
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    let prepared = prepare(env, j, control).await;
    if let Some(result) = stopped(j, control, prepared.err().map(|e| e.to_string())) {
        return Ok(bare.finish(j, result, None));
    }
    let prompt = prompt::lines(j, &Limits::read(env));
    let (mut result, run) = bare.run(env, j, prompt, idle, out, control).await;
    if let Some(base) = j.base.get() {
        base.state(env, j, &mut result, &run);
    }
    Ok(bare.finish(j, result, Some(&run)))
}

/// Find each layer's place and any open task for it before the run, and read the base layers
/// plus the usable layers named by the notes. A layer that cannot be used is named in the
/// prompt with its reason; only where none can be used does preparation fail.
async fn prepare(env: &Env, j: &Job, control: &mut Control<'_>) -> Result<()> {
    let bridge = control
        .bridge
        .clone()
        .context("this turn has no bridge, and could open no task")?;
    let mut grouped: BTreeMap<Layer, Vec<usize>> = BTreeMap::new();
    for (i, item) in j.items().iter().enumerate() {
        let layer = Layer::from_note(&item.note["body"]).context("a distil note has no layer")?;
        grouped.entry(layer).or_default().push(i);
    }
    let rules = rules(control).await.map_err(|e| e.to_string());
    if control.ended().is_some() {
        return Ok(());
    }
    let mut placed: Vec<(Layer, Vec<usize>, std::result::Result<Place, String>)> = grouped
        .into_iter()
        .map(|(layer, notes)| {
            let state = place_of(&layer, &rules);
            (layer, notes, state)
        })
        .collect();
    if placed.iter().all(|(_, _, state)| state.is_err()) {
        if placed.len() == 1 {
            anyhow::bail!("{}", placed.pop().unwrap().2.unwrap_err());
        }
        let reasons: Vec<_> = placed
            .into_iter()
            .filter_map(|(_, _, state)| state.err())
            .collect();
        anyhow::bail!("no layer in this turn can be used: {}", reasons.join("; "));
    }
    let mut groups = Vec::with_capacity(placed.len());
    let mut extra = Vec::new();
    for (layer, notes, state) in placed {
        let state = match state {
            Ok(place) => {
                let open = if control.ended().is_some() {
                    Open::Unknown("the turn ended".into())
                } else {
                    find_open(&bridge, &layer, &place, control).await
                };
                extra.push((layer.in_words(), place.clone()));
                Ok(Usable::new(place, open))
            }
            Err(why) => Err(why),
        };
        groups.push(Group {
            layer,
            notes,
            state,
        });
    }
    // The turn runs once, so nothing was set before.
    let _ = j.lines.set(Plan { groups });
    crate::groups::read(env, j, control).await;
    let base = base::load(env, j, rules, &extra, control).await;
    let _ = j.base.set(base);
    Ok(())
}

/// The rules document, as the role itself reads it: a worker's run may not.
pub async fn rules(control: &mut Control<'_>) -> Result<Value> {
    let bridge = control.bridge.clone();
    let bridge = bridge.context("this turn has no bridge")?;
    let asked = json!({"doc":"doc.rules"});
    let read = relay::own(&bridge, "read", &asked);
    let (rules, revision) = document_reply(control.step(read).await.map_err(anyhow::Error::msg)?)?;
    if let Some(revision) = revision {
        crate::limits::live::received(&control.stop.env, revision, &rules);
    }
    Ok(rules)
}

/// The rules in the bridge's answer to a read.
pub fn document(line: Option<Vec<u8>>) -> Result<Value> {
    Ok(document_reply(line)?.0)
}

fn document_reply(line: Option<Vec<u8>>) -> Result<(Value, Option<u64>)> {
    let line = line.context("the bridge gave no rules")?;
    let mut reply: Value = serde_json::from_slice(&line).context("bad rules")?;
    if let Some(why) = reply["error"].as_str() {
        anyhow::bail!("the rules were not read: {why}");
    }
    let Some(ok) = reply.get_mut("ok") else {
        return Ok((Value::Null, None));
    };
    let revision = ok["revision"].as_u64().filter(|revision| *revision > 0);
    let value = ok.get_mut("value").map(Value::take).unwrap_or_default();
    Ok((value, revision))
}

/// The place that a row of the rules' `context` names.
pub fn row(row: &Value) -> Option<Place> {
    let part = |key: &str| row[key].as_str().filter(|s| !s.is_empty());
    Some(Place {
        repo: part("repo").filter(|s| matches(s, REPO))?.into(),
        path: Some(part("path")?.into()),
    })
}

fn place_of(
    layer: &Layer,
    rules: &std::result::Result<Value, String>,
) -> std::result::Result<Place, String> {
    if let Layer::Project(repo) = layer {
        return Ok(Place {
            repo: repo.clone(),
            path: None,
        });
    }
    let rules = rules.as_ref().map_err(Clone::clone)?;
    let context = &rules["context"];
    let (found, key) = match layer {
        Layer::Core => (&context["core"], "context.core".to_owned()),
        Layer::Role(role) => (&context["layers"][role], format!("context.layers.{role}")),
        Layer::Project(_) => unreachable!(),
    };
    row(found).ok_or_else(|| {
        format!(
            "no task can be opened for {}: the rules document has no place for it in `{key}`",
            layer.in_words()
        )
    })
}

/// Look for open tasks for `layer` in `place.repo`, following `next` pages and confirming
/// the actual line boundary in `doc.state.thread`. An incomplete search or unreadable
/// candidate text returns `Open::Unknown`.
async fn find_open(
    bridge: &Bridge,
    layer: &Layer,
    place: &Place,
    control: &mut Control<'_>,
) -> Open {
    let words = format!("\"{}\"", layer.marker_line());
    let mut after: Option<String> = None;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut candidates: BTreeMap<u64, String> = BTreeMap::new();
    loop {
        if control.ended().is_some() {
            return Open::Unknown("the turn ended".into());
        }
        let mut body = json!({
            "words": words,
            "repos": [place.repo],
            "state": "open"
        });
        if let Some(cursor) = &after {
            body["after"] = json!(cursor);
        }
        let asked = json!({"kind": FIND, "body": body});
        let line = match control.step(relay::own(bridge, "send", &asked)).await {
            Ok(Some(line)) => line,
            Ok(None) => return Open::Unknown("no answer came".into()),
            Err(why) => return Open::Unknown(single_line(&why, 300)),
        };
        let found = match parse_find_page(&line, layer, &place.repo) {
            Ok(page) => page,
            Err(why) => return Open::Unknown(why),
        };
        for (number, title) in found.issues {
            candidates.entry(number).or_insert(title);
        }
        match found.next {
            None => break,
            Some(cursor) => {
                if !seen.insert(cursor.clone()) {
                    return Open::Unknown("the search repeated a page".into());
                }
                after = Some(cursor);
            }
        }
    }
    // Check candidates from lowest issue number upward against `doc.state.thread` so
    // sentence splits after punctuation (e.g. "An example follows. Layer: ...") do not count
    // as a standalone line.
    for (number, title) in candidates {
        if control.ended().is_some() {
            return Open::Unknown("the turn ended".into());
        }
        match verify_layer_issue(bridge, &place.repo, number, layer, control).await {
            Ok(true) => return Open::Task { number, title },
            Ok(false) => continue,
            Err(why) => return Open::Unknown(why),
        }
    }
    Open::None
}

#[derive(Debug, PartialEq, Eq)]
struct FindPage {
    issues: Vec<(u64, String)>,
    next: Option<String>,
}

/// Parse one page of a `req.forge.find` reply into candidate `(issue, title)` pairs and its
/// optional `next` cursor.
fn parse_find_page(
    line: &[u8],
    layer: &Layer,
    repo: &str,
) -> std::result::Result<FindPage, String> {
    let reply: Value =
        serde_json::from_slice(line).map_err(|_| "the answer is no JSON".to_owned())?;
    if let Some(why) = reply["error"].as_str() {
        return Err(single_line(why, 300));
    }
    let Some((_, reply)) = Reply::of(&reply["ok"]) else {
        return Err("the answer is no reply".into());
    };
    if reply.state == State::Refused {
        let why = reply.with_reason().reason.unwrap_or_default();
        return Err(single_line(&why, 300));
    }
    if reply.state != State::Done {
        return Err("the search did not finish".into());
    }
    let value = reply.value.as_ref();
    let Some(issues) = value.and_then(|v| v["issues"].as_array()) else {
        return Err("the search gave no issues".into());
    };
    let next = value
        .and_then(|v| v["next"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let (prefix, marker) = (layer.title_prefix(), layer.marker_line());
    let names = |hit: &Value| {
        let empty = |key: &str| hit[key].as_str().is_none_or(str::is_empty);
        hit["comment"].is_null() && hit["hit"] == marker && empty("before") && empty("after")
    };
    let issues = issues
        .iter()
        .filter(|i| {
            i["repo"] == repo
                && i["state"] == "open"
                && i["title"].as_str().is_some_and(|t| t.starts_with(&prefix))
                && i["hits"].as_array().is_some_and(|h| h.iter().any(names))
        })
        .filter_map(|i| {
            let number = i["issue"].as_u64().filter(|n| *n > 0)?;
            let title = i["title"].as_str()?.to_owned();
            Some((number, title))
        })
        .collect();
    Ok(FindPage { issues, next })
}

/// Read `doc.state.thread.<repo>.<number>` and confirm the `Layer:` line appears on its own line.
async fn verify_layer_issue(
    bridge: &Bridge,
    repo: &str,
    number: u64,
    layer: &Layer,
    control: &mut Control<'_>,
) -> std::result::Result<bool, String> {
    let token = key_token(repo).map_err(|e| single_line(&e.to_string(), 300))?;
    let doc = format!("doc.state.thread.{token}.{number}");
    let asked = json!({"doc": doc});
    let line = control
        .step(relay::own(bridge, "read", &asked))
        .await
        .map_err(|why| single_line(&why, 300))?
        .ok_or_else(|| format!("{repo}#{number}: no answer came"))?;
    thread_matches_layer(&line, repo, number, layer)
}

fn thread_matches_layer(
    line: &[u8],
    repo: &str,
    number: u64,
    layer: &Layer,
) -> std::result::Result<bool, String> {
    let reply: Value =
        serde_json::from_slice(line).map_err(|_| format!("{repo}#{number}: bad thread reply"))?;
    if let Some(why) = reply["error"].as_str() {
        return Err(single_line(&format!("{repo}#{number}: {why}"), 300));
    }
    let ok = &reply["ok"];
    if ok["missing"] == true || !ok["value"].is_object() {
        return Err(format!("the text of {repo}#{number} is not at hand"));
    }
    let issue = &ok["value"]["issue_text"];
    if issue.get("wire_cut").is_some() {
        return Err(format!("the text of {repo}#{number} is too large to check"));
    }
    let Some(body) = issue["body"].as_str() else {
        return Err(format!("the text of {repo}#{number} is not at hand"));
    };
    let marker = layer.marker_line();
    let has_line = body
        .lines()
        .any(|line| line.trim_end_matches('\r') == marker);
    if has_line {
        return Ok(true);
    }
    if issue.get("cut").is_some() {
        return Err(format!("the text of {repo}#{number} is cut"));
    }
    Ok(false)
}

enum PreparedWrite {
    Issue {
        write: Value,
    },
    Comment {
        write: Value,
        repo: String,
        number: u64,
    },
}

impl PreparedWrite {
    fn write(&self) -> &Value {
        match self {
            Self::Issue { write } | Self::Comment { write, .. } => write,
        }
    }
}

/// Build the forge write for a run's proposal: either `create_issue` (with layer title prefix,
/// marker, `Layer:` line and origin) or `post_comment` on the open task settled before the run.
fn prepare_write<'a>(
    j: &'a Job,
    send: &Value,
) -> std::result::Result<(&'a Group, &'a Usable, String, PreparedWrite), String> {
    let plan = j.lines.get().ok_or("the layers' places are not known")?;
    let body = &send["body"];
    if body["op"] != "create_issue" {
        return Err("this turn may ask the forge for a new issue only (create_issue)".into());
    }
    let layer = match send.get("layer").filter(|v| !v.is_null()) {
        Some(raw) => {
            let raw = raw
                .as_str()
                .ok_or("expected --layer core, project:REPO or role:ROLE")?;
            Layer::parse(raw)?
        }
        None if plan.groups.len() == 1 => plan.groups[0].layer.clone(),
        None => return Err("missing --layer: name which layer this proposal is for".into()),
    };
    let group = plan
        .group(&layer)
        .ok_or_else(|| format!("this turn has no note for `{}`", layer.flag()))?;
    let usable = group
        .state
        .as_ref()
        .map_err(|why| format!("no task can be opened for {}: {why}", layer.in_words()))?;
    if body
        .get("labels")
        .is_some_and(|l| l.as_array().is_none_or(|l| !l.is_empty()))
    {
        return Err("a task for a layer takes no label: leave out --unit".into());
    }
    let key = body["key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("the write has no key")?;
    let title = body["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("the new issue has no title")?;
    let text = body["body"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("the new issue has no text")?;
    let ids: Vec<_> = group
        .notes
        .iter()
        .map(|&i| j.items()[i].note["env"]["id"].as_str().unwrap_or_default())
        .collect();
    let origin = match ids.as_slice() {
        [one] => format!("the lines of a worker in the note `{one}`"),
        many => {
            let list = many
                .iter()
                .map(|id| format!("`{id}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("the lines of workers in the notes {list}")
        }
    };
    let at = match &usable.place.path {
        Some(path) => format!(" (`{path}`)"),
        None => String::new(),
    };
    let prepared = match &usable.open {
        Open::Task { number, .. } => {
            let comment = format!(
                "Proposed by the architect for {}{at}, from {origin}.\n\n**{title}**\n\n{text}",
                group.layer.in_words()
            );
            let write = json!({
                "op": "post_comment",
                "key": key,
                "repo": usable.place.repo,
                "number": number,
                "body": comment
            });
            PreparedWrite::Comment {
                write,
                repo: usable.place.repo.clone(),
                number: *number,
            }
        }
        Open::None | Open::Unknown(_) => {
            let prefix = group.layer.title_prefix();
            let full_title = if title
                .strip_prefix(&prefix)
                .is_some_and(|rest| !rest.trim().is_empty())
            {
                title.to_owned()
            } else {
                format!("{prefix}{title}")
            };
            let issue_body = format!(
                "{MARKER}\nProposed by the architect for {}{at}, from {origin}.\n\n{}\n\n{text}",
                group.layer.in_words(),
                group.layer.marker_line()
            );
            let mut write = json!({
                "op": "create_issue",
                "key": key,
                "repo": usable.place.repo,
                "title": full_title,
                "body": issue_body,
                "labels": []
            });
            if let Some(first) = body.get("first_attempt") {
                write["first_attempt"] = first.clone();
            }
            PreparedWrite::Issue { write }
        }
    };
    Ok((group, usable, key.to_owned(), prepared))
}

/// Hold at most one write per layer: the first call claims the slot, the exact same call again
/// passes, and any other call for that layer is refused. The returned [`Attempt`] keeps the
/// claim locked unless every attempt proves nothing was sent.
fn claim<'a>(
    group: &Group,
    usable: &'a Usable,
    key: &str,
    write: &Value,
) -> std::result::Result<Attempt<'a>, String> {
    let mut claim = usable.written.borrow_mut();
    match claim.write.as_ref() {
        None => {
            claim.write = Some((key.to_owned(), write.clone()));
            claim.in_flight = 1;
            claim.maybe_sent = false;
            Ok(Attempt {
                usable,
                unsent: false,
            })
        }
        Some((k, w)) if k == key && w == write => {
            claim.in_flight += 1;
            Ok(Attempt {
                usable,
                unsent: false,
            })
        }
        Some(_) => Err(format!(
            "this turn already has a proposal for {}: at most one task or comment is written per \
             layer. If the first command had no answer, run the exact same command again",
            group.layer.in_words()
        )),
    }
}

/// Transform a `post_comment` bridge reply into `cmd.roles.issue`'s shape: `posted` becomes
/// `{key, number, commented}` and `declined` becomes a refusal with the reason.
fn comment_reply(line: &[u8], key: &str, repo: &str, number: u64) -> Vec<u8> {
    let Ok(reply) = serde_json::from_slice::<Value>(line) else {
        return line.to_vec();
    };
    if reply.get("error").is_some() {
        return line.to_vec();
    }
    let Some((id, parsed)) = Reply::of(&reply["ok"]) else {
        return line.to_vec();
    };
    if parsed.state != State::Done {
        return line.to_vec();
    }
    let value = parsed.value.unwrap_or_default();
    if value["op"] != "post_comment" || value["key"] != key {
        return line.to_vec();
    }
    let out = match value["outcome"].as_str() {
        Some("posted") => json!({
            "ok": {
                "id": id,
                "state": "done",
                "value": {
                    "key": key,
                    "number": number,
                    "commented": number
                }
            }
        }),
        Some("declined") => json!({
            "ok": {
                "id": id,
                "state": "refused",
                "reason": format!("the forge declined the comment on {repo}#{number}")
            }
        }),
        _ => return line.to_vec(),
    };
    let mut bytes = serde_json::to_vec(&out).expect("reply JSON");
    bytes.push(b'\n');
    bytes
}

/// Pass one layer-change write through the bridge, holding at most one task or comment per
/// layer and translating `post_comment` replies back to `cmd.roles.issue`.
pub async fn send(
    bridge: Option<&Bridge>,
    j: &Job,
    value: &Value,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let (group, usable, key, prepared) = prepare_write(j, value)?;
    let bridge = bridge.ok_or("this turn has no bridge to pass it to")?;
    let mut attempt = claim(group, usable, &key, prepared.write())?;
    let asked = json!({"kind": WRITE, "body": prepared.write()});
    let reply = relay::own(bridge, "send", &asked).await;
    match reply {
        Err(why) => {
            attempt.unsent = true;
            Err(why)
        }
        Ok(None) => Ok(None),
        Ok(Some(line)) => {
            if let Ok(v) = serde_json::from_slice::<Value>(&line)
                && v["error"].is_string()
                && v.get("unknown").is_none()
            {
                attempt.unsent = true;
            }
            match prepared {
                PreparedWrite::Issue { .. } => Ok(Some(line)),
                PreparedWrite::Comment { repo, number, .. } => {
                    Ok(Some(comment_reply(&line, &key, &repo, number)))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rules_reply_tolerates_missing_and_non_object_fields() {
        for reply in ["null", "1", "[]", "{}", r#"{"ok":1}"#, r#"{"ok":[]}"#] {
            assert_eq!(
                document_reply(Some(reply.as_bytes().to_vec())).unwrap(),
                (Value::Null, None)
            );
        }
        let reply = br#"{"ok":{"value":{"roles":{}},"revision":12}}"#.to_vec();
        assert_eq!(
            document_reply(Some(reply)).unwrap(),
            (json!({"roles": {}}), Some(12))
        );
    }

    use super::*;
    use crate::job::{contract, example};

    /// As the bridge delivers the contract's example: with no topic and no number.
    fn distil(name: &str) -> Value {
        let mut v = example("control-seat-topic");
        v["turn_id"] = json!("20261219T111000Z-host-a-architect-1-1");
        v["role"] = json!("architect");
        v["seat"]["name"] = json!("architect");
        v["topics"] = json!([{"kind":"topic","name":"architect","repo":"hgl-ai","issue":2445}]);
        v.as_object_mut().unwrap().remove("topic");
        v["binding"].as_object_mut().unwrap().remove("number");
        v["notes"][0]["note"] = contract(&format!("roles/note.distil.v1.examples/ok/{name}.json"));
        v
    }

    fn note_item(seq: u64, id: &str, body: Value) -> Value {
        let mut item = distil("role")["notes"][0].clone();
        item["seq"] = json!(seq);
        item["note"]["env"]["id"] = json!(id);
        item["note"]["body"] = body;
        item
    }

    fn rules() -> Value {
        json!({"context":{"core":{"repo":"wrapper","path":"docs/core.md"},
            "layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}}})
    }

    #[test]
    fn the_architect_takes_1_to_50_distil_notes_without_a_topic_and_writes_nothing() {
        for name in ["project", "role"] {
            let j = Job::parse(&distil(name)).unwrap();
            assert!(j.has_lines() && j.control() && !j.writes() && !j.escalated());
            assert_eq!(j.serves(), "architect");
            assert_eq!(
                j.copy(),
                json!({"seat":{"kind":"control","name":"architect"},"number":115900})
            );
            assert!(j.resume().is_none());
        }
        // Each batch has a session directory of its own, from its first note's seq.
        let mut next = distil("role");
        next["notes"][0]["seq"] = json!(115901);
        assert_eq!(Job::parse(&next).unwrap().copy()["number"], 115901);

        // 50 notes pass; 51 and mixed kinds are refused.
        let mut fifty = distil("role");
        let base = fifty["notes"][0].clone();
        fifty["notes"] = json!(
            (0..MAX_NOTES)
                .map(|i| {
                    let mut n = base.clone();
                    n["seq"] = json!(115900 + i as u64);
                    n["note"]["env"]["id"] = json!(format!("note-{i}"));
                    n
                })
                .collect::<Vec<_>>()
        );
        assert!(Job::parse(&fifty).is_ok());
        fifty["notes"].as_array_mut().unwrap().push(base.clone());
        assert!(Job::parse(&fifty).is_err());

        let mut mixed = distil("role");
        let mut other = base.clone();
        other["note"]["env"]["kind"] = json!("note.said");
        mixed["notes"].as_array_mut().unwrap().push(other);
        assert!(Job::parse(&mixed).is_err());

        let v = distil("role");
        for (path, value) in [
            ("/role", json!("designer")),
            ("/role", json!("controller")),
            ("/role", json!("implementor")),
            ("/seat/name", json!("other")),
            ("/seat/kind", json!("worker")),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            (
                "/topic",
                json!({"seat":{"kind":"topic","name":"architect","repo":"demo","issue":12}}),
            ),
            ("/binding/number", json!(2)),
            ("/binding/session", json!("an-earlier-session")),
            ("/life", json!(118204)),
            ("/owed", json!({"turn":"evt-1"})),
            ("/notes", json!([])),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("coordinator")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/to_parts", v["seat"].clone()),
            ("/notes/0/note/env/about", json!({"repo":"demo","issue":12})),
            ("/notes/0/note/body/layer", json!("session")),
            ("/notes/0/note/body/role", Value::Null),
            ("/notes/0/note/body/lines", json!([])),
            ("/notes/0/note/body/lines", json!([{"line":"No record."}])),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        for name in [
            "project-without-repo",
            "layer-session",
            "line-without-record",
        ] {
            let mut bad = v.clone();
            bad["notes"][0]["note"]["body"] =
                contract(&format!("roles/note.distil.v1.examples/bad/{name}.json"))["body"].take();
            assert!(Job::parse(&bad).is_err(), "{name}");
        }
    }

    #[test]
    fn a_layer_is_where_the_note_or_the_rules_place_it() {
        let project = place_of(&Layer::Project("demo".into()), &Err("away".into())).unwrap();
        assert_eq!((project.repo.as_str(), project.path), ("demo", None));
        let role = place_of(&Layer::Role("reviewer".into()), &Ok(rules())).unwrap();
        assert_eq!(role.repo, "wrapper");
        assert_eq!(role.path.as_deref(), Some("roles/reviewer.md"));
        let core = place_of(&Layer::Core, &Ok(rules())).unwrap();
        assert_eq!(core.path.as_deref(), Some("docs/core.md"));
        let why = place_of(&Layer::Role("reviewer".into()), &Ok(json!({}))).unwrap_err();
        assert!(why.contains("`context.layers.reviewer`"), "{why}");
        let away = place_of(&Layer::Core, &Err("hub away".into())).unwrap_err();
        assert_eq!(away, "hub away");
    }

    #[test]
    fn an_open_task_is_matched_by_state_title_and_actual_line_boundary() {
        let layer = Layer::Role("reviewer".into());
        let row = |issue: u64, state: &str, title: &str, hit: Value| json!({"repo":"wrapper","issue":issue,"state":state,"title":title,"hits":[hit]});
        let page = |issues: Value, next: Option<&str>| {
            let mut value = json!({"as_of":"20261219T100000Z","issues":issues});
            if let Some(next) = next {
                value["next"] = json!(next);
            }
            let reply = json!({"ok":{"id":"req-1","state":"done","value":value}});
            parse_find_page(reply.to_string().as_bytes(), &layer, "wrapper")
        };
        let title = "Layer of the role reviewer: Existing";
        let line = json!({"hit":"Layer: role reviewer"});
        let open_80 = row(
            80,
            "open",
            "Layer of the role reviewer: Newer",
            line.clone(),
        );
        let open_42 = row(42, "open", title, line.clone());
        assert_eq!(
            page(json!([open_80, open_42]), Some("cursor-1")),
            Ok(FindPage {
                issues: vec![
                    (80, "Layer of the role reviewer: Newer".into()),
                    (42, title.into())
                ],
                next: Some("cursor-1".into()),
            })
        );
        // Closed task, comment quote, inline quote, longer line, wrong title or repo are ignored.
        let mut comment = line.clone();
        comment["comment"] = json!(901);
        let mut quoted = line.clone();
        quoted["before"] = json!("> ");
        let mut longer = line.clone();
        longer["after"] = json!("-extra");
        for other in [
            json!([]),
            json!([row(12, "closed", title, line.clone())]),
            json!([row(12, "open", title, comment)]),
            json!([row(12, "open", title, quoted)]),
            json!([row(12, "open", title, longer)]),
            json!([row(12, "open", "About that layer", line.clone())]),
            json!([row(
                12,
                "open",
                "Layer of the role designer: T",
                line.clone()
            )]),
            json!([json!({"repo":"other","issue":12,"state":"open","title":title,"hits":[line]})]),
        ] {
            assert_eq!(
                page(other.clone(), None),
                Ok(FindPage {
                    issues: vec![],
                    next: None,
                }),
                "{other}"
            );
        }
        // Unanswered / error / refused search returns Err -> Open::Unknown.
        for bad in [
            json!({"error":"no route"}),
            json!({"ok":{"id":"req-1","state":"refused","reason":"away"}}),
        ] {
            assert!(
                parse_find_page(bad.to_string().as_bytes(), &layer, "wrapper").is_err(),
                "{bad}"
            );
        }

        // Actual line boundary verification via doc.state.thread:
        let check_body = |body: &str| {
            let reply = json!({"ok":{"revision":1,"value":{"repo":"wrapper","issue":42,
                "issue_text":{"title":title,"author":"bot","body":body}}}});
            thread_matches_layer(reply.to_string().as_bytes(), "wrapper", 42, &layer)
        };
        assert_eq!(
            check_body("<!-- hgl-ai:layer-change -->\nIntro.\n\nLayer: role reviewer\n\nBody."),
            Ok(true)
        );
        assert_eq!(
            check_body("<!-- hgl-ai:layer-change -->\r\nLayer: role reviewer\r\nBody."),
            Ok(true)
        );
        // Sentence split after punctuation on one line does NOT pass as a standalone line.
        assert_eq!(
            check_body("<!-- hgl-ai:layer-change -->\nAn example follows. Layer: role reviewer"),
            Ok(false)
        );
        assert_eq!(
            check_body("An example follows. Layer: role reviewer"),
            Ok(false)
        );
        assert_eq!(
            check_body("<!-- hgl-ai:layer-change -->\n> Layer: role reviewer\n"),
            Ok(false)
        );
        // A matching issue need not start with the HTML comment mark; the standalone Layer: line suffices.
        assert_eq!(check_body("Layer: role reviewer"), Ok(true));
        assert_eq!(
            check_body("No marker at top.\n\nLayer: role reviewer\n"),
            Ok(true)
        );
        // Missing, error, wire_cut, or cut-without-marker cannot confirm -> Err (Open::Unknown).
        for unreadable in [
            json!({"ok":{"missing":true}}),
            json!({"error":"hub away"}),
            json!({"ok":{"revision":1,"value":{"repo":"wrapper","issue":42,
                "issue_text":{"title":title,"author":"bot","body":"cut","wire_cut":{"original_bytes":100}}}}}),
            json!({"ok":{"revision":1,"value":{"repo":"wrapper","issue":42,
                "issue_text":{"title":title,"author":"bot","body":"<!-- hgl-ai:layer-change -->\npartial","cut":300000}}}}),
        ] {
            assert!(
                thread_matches_layer(unreadable.to_string().as_bytes(), "wrapper", 42, &layer)
                    .is_err(),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn concurrent_retries_never_release_the_claim_after_a_possible_write() {
        let usable = Usable::new(
            place_of(&Layer::Role("reviewer".into()), &Ok(rules())).unwrap(),
            Open::None,
        );
        let group = Group {
            layer: Layer::Role("reviewer".into()),
            notes: vec![0],
            state: Ok(usable),
        };
        let usable = group.state.as_ref().ok().unwrap();
        let w1 = json!({"op":"create_issue","key":"k1"});
        let w2 = json!({"op":"create_issue","key":"k2"});

        // A1 starts, retry A2 starts and succeeds (unsent=false), A1 then fails unsent -> B is still refused.
        let mut a1 = claim(&group, usable, "k1", &w1).ok().unwrap();
        let a2 = claim(&group, usable, "k1", &w1).ok().unwrap();
        drop(a2);
        a1.unsent = true;
        drop(a1);
        assert!(claim(&group, usable, "k2", &w2).is_err());

        // Separate slot: A1 fails unsent while A2 is still in flight -> B refused until A2 also proves unsent.
        let fresh = Usable::new(
            place_of(&Layer::Role("reviewer".into()), &Ok(rules())).unwrap(),
            Open::None,
        );
        let mut first = claim(&group, &fresh, "k1", &w1).ok().unwrap();
        let mut second = claim(&group, &fresh, "k1", &w1).ok().unwrap();
        first.unsent = true;
        drop(first);
        assert!(claim(&group, &fresh, "k2", &w2).is_err());
        second.unsent = true;
        drop(second);
        assert!(claim(&group, &fresh, "k2", &w2).is_ok());
    }

    #[test]
    fn a_proposal_creates_an_issue_or_comments_and_holds_one_write_per_layer() {
        let mut v = distil("role");
        v["notes"] = json!([
            note_item(
                115900,
                "note-rev-1",
                json!({"layer":"role","role":"reviewer","lines":[{"line":"L1","rests_on":"R1"}]})
            ),
            note_item(
                115901,
                "note-core-1",
                json!({"layer":"core","lines":[{"line":"C1","rests_on":"R2"}]})
            ),
            note_item(
                115902,
                "note-rev-2",
                json!({"layer":"role","role":"reviewer","lines":[{"line":"L2","rests_on":"R3"}]})
            ),
        ]);
        let j = Job::parse(&v).unwrap();
        let body = json!({"op":"create_issue","key":"issue:1","repo":"wrapper","title":"A line",
            "body":"Read the changed tests first. (REV-3)","labels":[],
            "first_attempt":"2026-12-19T11:10:00Z"});
        let send = json!({"kind":WRITE,"body":body,"layer":"role:reviewer"});
        assert!(prepare_write(&j, &send).is_err(), "not prepared yet");

        let plan = Plan {
            groups: vec![
                Group {
                    layer: Layer::Core,
                    notes: vec![1],
                    state: Ok(Usable::new(
                        place_of(&Layer::Core, &Ok(rules())).unwrap(),
                        Open::Task {
                            number: 42,
                            title: "Core layer: Existing".into(),
                        },
                    )),
                },
                Group {
                    layer: Layer::Role("reviewer".into()),
                    notes: vec![0, 2],
                    state: Ok(Usable::new(
                        place_of(&Layer::Role("reviewer".into()), &Ok(rules())).unwrap(),
                        Open::None,
                    )),
                },
            ],
        };
        j.lines.set(plan).ok().unwrap();

        // Missing --layer is refused when multiple layers are in the turn.
        let no_layer = json!({"kind":WRITE,"body":body});
        assert!(
            prepare_write(&j, &no_layer)
                .err()
                .unwrap()
                .contains("missing --layer")
        );

        // New issue for role:reviewer names both reviewer notes, not core's, and adds title prefix + Layer: line.
        let (group, usable, key, prepared) = prepare_write(&j, &send).unwrap();
        assert_eq!(
            *prepared.write(),
            json!({
                "op": "create_issue",
                "key": "issue:1",
                "repo": "wrapper",
                "title": "Layer of the role reviewer: A line",
                "body": "<!-- hgl-ai:layer-change -->\nProposed by the architect for the layer of the role reviewer (`roles/reviewer.md`), from the lines of workers in the notes `note-rev-1`, `note-rev-2`.\n\nLayer: role reviewer\n\nRead the changed tests first. (REV-3)",
                "labels": [],
                "first_attempt": "2026-12-19T11:10:00Z"
            })
        );
        // First claim succeeds, identical repeat succeeds, different call is refused.
        let first_attempt = claim(group, usable, &key, prepared.write()).ok().unwrap();
        let repeat_attempt = claim(group, usable, &key, prepared.write()).ok().unwrap();
        drop(repeat_attempt);
        drop(first_attempt);
        let mut other = send.clone();
        other["body"]["key"] = json!("issue:2");
        other["body"]["title"] = json!("Another line");
        let (g2, u2, k2, p2) = prepare_write(&j, &other).unwrap();
        assert!(
            claim(g2, u2, &k2, p2.write())
                .err()
                .unwrap()
                .contains("at most one")
        );

        // Open task for core produces post_comment on #42, naming only note-core-1.
        let mut core_send = send.clone();
        core_send["layer"] = json!("core");
        core_send["body"]["key"] = json!("issue:core");
        let (_, _, _, core_prep) = prepare_write(&j, &core_send).unwrap();
        assert_eq!(
            *core_prep.write(),
            json!({
                "op": "post_comment",
                "key": "issue:core",
                "repo": "wrapper",
                "number": 42,
                "body": "Proposed by the architect for the core layer (`docs/core.md`), from the lines of a worker in the note `note-core-1`.\n\n**A line**\n\nRead the changed tests first. (REV-3)"
            })
        );

        // comment_reply maps posted -> {key, number, commented} and declined -> refused.
        let posted = json!({"ok":{"id":"r1","state":"done","value":{"op":"post_comment","key":"issue:core","outcome":"posted","created_at":"2026-12-19T11:10:00Z"}}});
        let got: Value = serde_json::from_slice(&comment_reply(
            posted.to_string().as_bytes(),
            "issue:core",
            "wrapper",
            42,
        ))
        .unwrap();
        assert_eq!(
            got,
            json!({"ok":{"id":"r1","state":"done","value":{"key":"issue:core","number":42,"commented":42}}})
        );
        let declined = json!({"ok":{"id":"r1","state":"done","value":{"op":"post_comment","key":"issue:core","outcome":"declined"}}});
        let got: Value = serde_json::from_slice(&comment_reply(
            declined.to_string().as_bytes(),
            "issue:core",
            "wrapper",
            42,
        ))
        .unwrap();
        assert_eq!(got["ok"]["state"], "refused");
        assert!(got["ok"]["reason"].as_str().unwrap().contains("wrapper#42"));

        // Unknown layer and bad fields are refused.
        let mut unknown = send.clone();
        unknown["layer"] = json!("project:demo");
        assert!(
            prepare_write(&j, &unknown)
                .err()
                .unwrap()
                .contains("no note")
        );
        for (field, value, why) in [
            ("op", json!("close_issue"), "create_issue"),
            ("labels", json!(["unit:roles"]), "--unit"),
            ("labels", json!("ready"), "--unit"),
            ("body", Value::Null, "no text"),
        ] {
            let mut bad = send.clone();
            bad["body"][field] = value;
            let got = prepare_write(&j, &bad).err().unwrap();
            assert!(got.contains(why), "{field}: {got}");
        }
    }

    #[test]
    fn the_prompt_has_the_layer_its_place_the_lines_and_the_command() {
        let j = Job::parse(&distil("role")).unwrap();
        let rev_place = place_of(&Layer::Role("reviewer".into()), &Ok(rules())).unwrap();
        j.lines
            .set(Plan {
                groups: vec![
                    Group {
                        layer: Layer::Role("designer".into()),
                        notes: vec![],
                        state: Err("no place in `context.layers.designer`".into()),
                    },
                    Group {
                        layer: Layer::Role("reviewer".into()),
                        notes: vec![0],
                        state: Ok(Usable::new(
                            rev_place.clone(),
                            Open::Task {
                                number: 42,
                                title: "Layer of the role reviewer: Open".into(),
                            },
                        )),
                    },
                ],
            })
            .ok()
            .unwrap();
        let layer = |key, name: &str, text| base::Layer {
            key,
            name: name.into(),
            place: rev_place.clone(),
            version: None,
            placed: false,
            read: text,
        };
        let sha = "a".repeat(40);
        let layers = vec![
            layer(
                Some("core"),
                "the core layer",
                Ok(base::Read::Whole {
                    commit: sha.clone(),
                    blob: "b".repeat(40),
                    text: "Core line.\n".into(),
                }),
            ),
            layer(
                None,
                "the layer of the role reviewer",
                Err("no answer".into()),
            ),
        ];
        let base = base::Base {
            layers,
            ..Default::default()
        };
        assert_eq!(base.versions(), json!({"core":sha}));
        assert!(j.base.set(base).is_ok());
        let s = prompt::lines(&j, &Limits::default());
        // The base comes first, so that its bytes are the same in every session.
        let at = |part: &str| s.find(part).unwrap_or_else(|| panic!("{part}: {s}"));
        assert!(at("Core line.") < at("You are seat") && at("You are seat") < at("REV-3"));
        assert!(at(r#""issue":2445"#) < at("You are seat"));
        for part in [
            "seat `architect` (architect)",
            "the layer of the role reviewer",
            "`roles/reviewer.md` in wrapper",
            "role:designer",
            "context.layers.designer",
            "Open task: wrapper#42",
            "hgl-ai issue new --layer LAYER",
            "hgl-ai issues find",
            "Read the changed tests first.",
            "REV-3",
            "note-0311-7c1e",
            "The text of the layer of the role reviewer is not at hand: no answer",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        assert!(
            !s.contains("Task thread") && !s.contains("rules set"),
            "{s}"
        );
    }
}
