//! The acts that another unit does: build or test again, end a run, land and deploy. What is
//! asked of it, what the card shows, and what its events say came of it. The steps are the
//! gate's ([`crate::gate`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use hgl_ai_kit::{About, Hub, Message, hub::is_head};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    event::{Refused, refuse},
    model::{Act, ChangeKind, Proposal, decision_line},
    store::Result,
};

const BUILD: &str = "req.builder.again";
const TEST: &str = "req.tester.again";
const RUN: &str = "req.bridge.run";
const LAND: &str = "req.lander.land";
const ROLL: &str = "req.deploy.roll";

pub const LANDED: &str = "evt.lander.landed";
pub const NOT_LANDED: &str = "evt.lander.refused";
pub const ROLLED: &str = "evt.deploy.rolled";
pub const ROLLED_BACK: &str = "evt.deploy.rolled_back";

/// How the reason of a roll begins that was put back on a host.
pub(crate) const BACK: &str = "rolled back on ";

/// `<repo>.<n>`, the repository as [`token`] writes it.
const PULL: &str = "doc.state.pr.";
const TEXT: &str = "doc.state.thread.";
/// `<host>`
const HOST: &str = "doc.deploy.host.";

/// A request to another unit, and what is known of it so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Asked {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    pub body: Value,
    /// The change in one line, for when it is done.
    pub what: String,
    /// A roll: the hosts that do not have the version yet, and those that got it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    hosts: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    rolled: BTreeSet<String>,
    /// The version that each of the hosts had as the request was made.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub before: BTreeMap<String, String>,
    /// It was accepted, under this id: its own, or that of the earlier ask that it joined. Its
    /// end is an event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
    /// The asks for this head that were refused before the reply said which one is this one's,
    /// and why.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    heard: BTreeMap<String, String>,
}

/// What an event says of a request.
pub(crate) enum Heard {
    Nothing,
    /// Something to keep, and no end yet.
    Noted,
    /// The change in one line, or why it was not done.
    End(std::result::Result<String, String>),
}

/// The unit's own version of each request.
fn version(kind: &str) -> u32 {
    if kind == BUILD { 2 } else { 1 }
}

impl Asked {
    fn new(kind: &str, body: Value, what: String) -> Self {
        Self {
            kind: kind.into(),
            about: None,
            body,
            what,
            hosts: BTreeSet::new(),
            rolled: BTreeSet::new(),
            before: BTreeMap::new(),
            taken: None,
            heard: BTreeMap::new(),
        }
    }

    pub fn v(&self) -> u32 {
        version(&self.kind)
    }

    pub fn contract(&self) -> String {
        format!("{}.v{}", self.kind, self.v())
    }

    /// The unit that is asked.
    pub fn unit(&self) -> &str {
        self.kind.split('.').nth(1).unwrap_or_default()
    }

    pub fn change(&self) -> ChangeKind {
        match self.kind.as_str() {
            LAND => ChangeKind::Land,
            ROLL => ChangeKind::Deploy,
            RUN => ChangeKind::EndRun,
            _ => ChangeKind::Again,
        }
    }

    /// Whether an event says what came of it. The others are done with their reply.
    pub fn has_event(&self) -> bool {
        matches!(self.kind.as_str(), LAND | ROLL)
    }

    /// The reply's `value` to one that has no event: the change in one line.
    pub fn done(&self, value: &Value) -> String {
        match value["id"].as_str() {
            Some(id) if self.change() == ChangeKind::Again => format!("{} as {id}", self.what),
            _ => self.what.clone(),
        }
    }

    /// It was accepted under the id `taken`; why it was refused, where that came first.
    pub fn accepted(&mut self, taken: &str) -> Option<String> {
        self.taken = Some(taken.to_owned());
        self.heard.get(taken).cloned()
    }

    /// What `msg` says of it, whose body its contract accepts; `own` is the id of its request.
    pub fn hear(&mut self, own: &str, msg: &Message) -> Heard {
        let text = |field: &str| msg.body[field].as_str().unwrap_or_default();
        let kind = msg.env.kind.as_str();
        match (self.kind.as_str(), kind) {
            (LAND, LANDED | NOT_LANDED) => {
                let (Some(of), Some(about)) = (&self.about, &msg.env.about) else {
                    return Heard::Nothing;
                };
                if of.repo != about.repo || of.pr != about.pr {
                    return Heard::Nothing;
                }
                let same = of.head == about.head;
                if kind == LANDED {
                    return match &about.head {
                        Some(_) if same => Heard::End(Ok(self.what.clone())),
                        Some(head) => Heard::End(Err(format!("another head of it landed: {head}"))),
                        None => Heard::Nothing,
                    };
                }
                // With `retry` the lander tries the same ask again.
                if !same || msg.body["retry"] == true {
                    return Heard::Nothing;
                }
                let (request, why) = (text("request"), text("line").to_owned());
                match &self.taken {
                    _ if request == own => Heard::End(Err(why)),
                    Some(taken) if taken == request => Heard::End(Err(why)),
                    Some(_) => Heard::Nothing,
                    None => {
                        self.heard.insert(request.to_owned(), why);
                        Heard::Noted
                    }
                }
            }
            (ROLL, ROLLED | ROLLED_BACK) => {
                let host = text("host");
                if self.body["unit"] != msg.body["unit"]
                    || self.body["version"] != msg.body["version"]
                    || !self.hosts.remove(host)
                {
                    return Heard::Nothing;
                }
                let on = |hosts: &BTreeSet<String>| {
                    let all: Vec<_> = hosts.iter().map(String::as_str).collect();
                    all.join(", ")
                };
                if kind == ROLLED_BACK {
                    let mut why = format!(
                        "{BACK}{host} to {}: {}",
                        short(text("prior")),
                        text("reason")
                    );
                    if !self.rolled.is_empty() {
                        let _ = write!(why, " (it was rolled on {})", on(&self.rolled));
                    }
                    return Heard::End(Err(why));
                }
                self.rolled.insert(host.to_owned());
                match self.hosts.is_empty() {
                    true => Heard::End(Ok(format!("{} on {}", self.what, on(&self.rolled)))),
                    false => Heard::Noted,
                }
            }
            _ => Heard::Nothing,
        }
    }
}

/// The first characters of a commit.
fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// A repository in a document's name, as unit state writes it.
pub(crate) fn token(repo: &str) -> String {
    let mut key = String::new();
    for b in repo.bytes() {
        match b {
            b'-' => key.push('-'),
            b if b.is_ascii_alphanumeric() => key.push(char::from(b)),
            b => {
                let _ = write!(key, "_{b:02x}");
            }
        }
    }
    key
}

// ---- What the unit reads itself ----

/// An open pull request.
struct Pull {
    head: String,
    /// The task that it is of, in its own repository.
    issue: Option<u64>,
    title: Option<String>,
}

async fn pull(hub: &dyn Hub, repo: &str, pr: u64) -> Result<Option<Pull>> {
    let repo_key = token(repo);
    let Some(doc) = hub.doc_get(&format!("{PULL}{repo_key}.{pr}")).await? else {
        return Ok(None);
    };
    let Some(head) = doc.value["head"].as_str() else {
        return Ok(None);
    };
    let task = &doc.value["task"];
    let issue = task["issue"].as_u64().filter(|_| task["repo"] == repo);
    // No document has the title of a pull request, so it is its task's.
    let text = match issue {
        Some(n) => hub.doc_get(&format!("{TEXT}{repo_key}.{n}")).await?,
        None => None,
    };
    let title = text.and_then(|d| d.value["issue_text"]["title"].as_str().map(str::to_owned));
    Ok(Some(Pull {
        head: head.to_owned(),
        issue,
        title,
    }))
}

/// The hosts that run `unit`, each with the version that it has.
async fn installed(hub: &dyn Hub, unit: &str) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for name in hub.doc_keys(HOST).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        if let Some(version) = doc.value["units"][unit]["installed"].as_str() {
            let host = name.strip_prefix(HOST).unwrap_or_default();
            all.insert(host.to_owned(), version.to_owned());
        }
    }
    Ok(all)
}

/// The pull request that `p` names, and its head.
fn target(p: &Proposal) -> std::result::Result<(&str, u64, &str), Refused> {
    let none = || refuse("it names no pull request with its head");
    let about = &p.request.as_ref().ok_or_else(none)?["about"];
    let head = about["head"].as_str().filter(|head| is_head(head));
    match (about["repo"].as_str(), about["pr"].as_u64(), head) {
        (Some(repo), Some(pr), Some(head)) => Ok((repo, pr, head)),
        _ => Err(none()),
    }
}

/// The head that the pull request of `p` has now, where that is another than the card's.
pub(crate) async fn moved(hub: &dyn Hub, p: &Proposal) -> Result<Option<String>> {
    if p.act != Act::Land {
        return Ok(None);
    }
    let (repo, pr, head) = target(p)?;
    let now = pull(hub, repo, pr).await?.map(|pull| pull.head);
    Ok(now.filter(|now| now != head))
}

/// What the card of a landing or of a roll shows.
pub(crate) async fn shows(hub: &dyn Hub, p: &Proposal) -> Result<Value> {
    if p.act == Act::Land {
        let Ok((repo, pr, head)) = target(p) else {
            return Ok(json!({}));
        };
        let mut shows = json!({ "repo": repo, "pr": pr, "head": head });
        if let Some(title) = pull(hub, repo, pr).await?.and_then(|pull| pull.title) {
            shows["title"] = json!(title);
        }
        return Ok(shows);
    }
    let body = p.request.as_ref().map_or(&Value::Null, |r| &r["body"]);
    let (Some(unit), Some(version)) = (body["unit"].as_str(), body["version"].as_str()) else {
        return Ok(json!({}));
    };
    let mut shows = json!({ "then": version });
    // A refused proposal is recorded with its card too, and the thread's contract takes no
    // empty unit.
    if !unit.is_empty() {
        shows["unit"] = json!(unit);
    }
    let there: BTreeSet<_> = installed(hub, unit).await?.into_values().collect();
    match there.len() {
        0 => {}
        1 => shows["now"] = json!(there.first()),
        // The hosts differ.
        _ => shows["now"] = json!(there),
    }
    Ok(shows)
}

// ---- What is asked ----

/// The request of `p`, a proposal in `thread`, as it would go out now. Only what the act needs
/// is taken from the proposal: a landing brings no evidence, and a run is only ended.
pub(crate) async fn asked(hub: &dyn Hub, thread: &str, p: &Proposal) -> Result<Asked> {
    let request = p.request.as_ref().unwrap_or(&Value::Null);
    let (kind, given) = (
        request["kind"].as_str().unwrap_or_default(),
        &request["body"],
    );
    let text = |field: &str| given[field].as_str().unwrap_or_default();
    match (p.act, kind) {
        (Act::Again, BUILD | TEST) => {
            let id = text("id");
            let what = if kind == BUILD { "Build" } else { "Test run" };
            let what = format!("{what} {id} runs again");
            Ok(Asked::new(kind, json!({ "id": id }), what))
        }
        (Act::EndRun, RUN) => {
            if given["decision"]["action"] != "end" {
                return Err(refuse("a run is only ended from a thread").into());
            }
            let mut body = json!({ "decision": { "action": "end" }, "reason": given["reason"] });
            for field in ["turn", "wait"] {
                if let Some(value) = given.get(field) {
                    body[field] = value.clone();
                }
            }
            let what = match given["wait"]["ask"].as_str() {
                Some(ask) => format!("Ended the wait on {ask}"),
                None => format!("Ended the run {}", text("turn")),
            };
            Ok(Asked::new(kind, body, what))
        }
        (Act::Land, LAND) => {
            let (repo, pr, head) = target(p)?;
            let Some(pull) = pull(hub, repo, pr).await? else {
                return Err(refuse(format!("no open pull request {repo}#{pr} is known")).into());
            };
            if pull.head != head {
                let now = pull.head;
                return Err(refuse(format!("the head of {repo}#{pr} is {now}, not {head}")).into());
            }
            let title = pull.title.map(|title| format!(": {title}"));
            let what = format!("Landed {repo}#{pr}{}", title.unwrap_or_default());
            // The owner's word is all that it brings: the builds that it could name are left out.
            let mut asked = Asked::new(kind, json!({ "thread": thread }), what);
            asked.about = Some(About {
                repo: Some(repo.to_owned()),
                pr: Some(pr),
                head: Some(head.to_owned()),
                issue: pull.issue,
                ..About::default()
            });
            Ok(asked)
        }
        (Act::Deploy, ROLL) => {
            if given.get("host").is_some() {
                return Err(refuse("an order to one host is unit deploy's alone").into());
            }
            let (unit, version) = (text("unit"), text("version"));
            let there = installed(hub, unit).await?;
            if there.is_empty() {
                return Err(refuse(format!("no host is known to run {unit}")).into());
            }
            let versions: BTreeSet<_> = there.values().collect();
            let mut body = json!({ "unit": unit, "version": version });
            // Unit deploy compares it with what is there. With several there is no one to name.
            if versions.len() == 1 {
                body["prior"] = json!(versions.first());
            }
            let mut before = there.clone();
            before.retain(|_, has| has != version);
            let hosts: BTreeSet<_> = before.keys().cloned().collect();
            if hosts.is_empty() {
                let why = format!("every host that runs {unit} has {} already", short(version));
                return Err(refuse(why).into());
            }
            let what = format!("Rolled {unit} to {}", short(version));
            Ok(Asked {
                hosts,
                before,
                ..Asked::new(kind, body, what)
            })
        }
        (act, _) => {
            let why = format!("{kind:?} is not the request of the act {}", act.as_str());
            Err(refuse(why).into())
        }
    }
}

/// What a plain button asks, in the unit's own words: the deputy has said nothing.
pub(crate) fn sentence(act: Act, request: &Value) -> String {
    let (body, about) = (&request["body"], &request["about"]);
    let text = |field: &str| body[field].as_str().unwrap_or_default();
    let place = |of: &Value, field: &str| {
        let n = of[field].as_u64().unwrap_or_default();
        format!("{}#{n}", of["repo"].as_str().unwrap_or_default())
    };
    let said = match act {
        Act::Land => format!("Land {}", place(about, "pr")),
        Act::Deploy => format!("Roll {} to {}", text("unit"), short(text("version"))),
        Act::Again if request["kind"] == TEST => format!("Run the tests {} again", text("id")),
        Act::Again => format!("Build {} again", text("id")),
        Act::EndRun => match body["wait"]["ask"].as_str() {
            Some(ask) => format!("End the wait on {ask}"),
            None => format!("End the run {}", text("turn")),
        },
        Act::Task if body["op"] == "create_issue" => format!("File a task: {}", text("title")),
        Act::Task => format!("Add a comment to {}", place(body, "number")),
        Act::Priority if body["op"] == "remove_label" => {
            format!("Take the priority off {}", place(body, "number"))
        }
        Act::Priority => format!("Put {} first", place(body, "number")),
        Act::Way => {
            let key = text("key");
            let value = &body["value"];
            match (key.strip_prefix("ways."), value["text"].as_str()) {
                (Some(_), Some(line)) => format!("Work this way: {line}"),
                (Some(id), _) if value.is_null() => format!("Take out the way of working {id}"),
                (None, _) if value.is_null() => format!("Take {key} out of the rules"),
                _ => format!("Set {key} to {value}"),
            }
        }
        Act::Rule if body["value"].is_null() => format!("Take {} out of the rules", text("key")),
        Act::Rule => format!("Set {} to {}", text("key"), body["value"]),
        other => format!("Do the act {}", other.as_str()),
    };
    decision_line(&said)
}
