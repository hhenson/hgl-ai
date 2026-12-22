//! Facts for admission. Unknown fields are ignored. Refuse an incomplete
//! writer stamp before it can change review eligibility.
use crate::{Complexity, Recommendation, Requirement, Task, Worker};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    About, Draft, Message,
    clock::parse_stamp,
    hub::{is_head, is_host, is_id, is_repo, is_seat, is_sender, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) enum Fact {
    Rules,
    // Where one ask stands, and `main` with it.
    Main(crate::refusal::Ask),
    Receipt(Task, Box<crate::proof::Seen>),
    Seat(Worker),
    Ready(Task),
    Pull(crate::pull::Observation),
    // The lander names the PR. Its task comes from the verified binding.
    Refusal(crate::refusal::Refusal),
    Labelled(Task, Option<Complexity>),
    Closed(Task),
    Turn(Task),
    WriterConflict(Task),
    // Whether either copy is an architect signoff, and each copy's PR and head.
    ReceiptConflict(Task, bool, Vec<(u64, String)>),
    // The task timeline caught up with a parked row (wake.rs).
    Wake(Task),
    Done(Worker, String),
    Other,
}

impl Fact {
    pub(crate) fn task(&self) -> Option<&Task> {
        match self {
            Self::Ready(t)
            | Self::Labelled(t, _)
            | Self::Closed(t)
            | Self::Turn(t)
            | Self::WriterConflict(t)
            | Self::ReceiptConflict(t, _, _)
            | Self::Wake(t) => Some(t),
            Self::Receipt(t, _) => Some(t),
            Self::Seat(w) | Self::Done(w, _) => Some(&w.task),
            Self::Rules | Self::Main(_) | Self::Other | Self::Pull(_) | Self::Refusal(_) => None,
        }
    }
}

pub(crate) fn timestamp(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(s).is_ok())
}

pub(crate) fn revision(v: &Value) -> bool {
    timestamp(&v["updated_at"])
        && v["fingerprint"].as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
}

pub(crate) fn commit(s: &str) -> bool {
    is_head(s) && s.bytes().any(|c| c != b'0')
}

fn seat(v: &Value) -> bool {
    if let Some(s) = v.as_str() {
        return is_seat(s);
    }
    let task =
        v["repo"].as_str().is_some_and(is_repo) && v["issue"].as_u64().is_some_and(|n| n > 0);
    match v["kind"].as_str() {
        Some("worker") => task && v["role"].is_string(),
        Some("control") => v["name"].as_str().is_some_and(is_seat),
        Some("topic") => task && v["name"].as_str().is_some_and(is_seat),
        _ => false,
    }
}

fn turn(b: &Value) -> Result<()> {
    let id = b["id"].as_str().context("missing turn id")?;
    let (stamp, suffix) = id.split_once('-').context("turn id")?;
    ensure!(
        parse_stamp(stamp).is_some()
            && is_id(suffix)
            && suffix.len() <= 143
            && seat(&b["seat"])
            && b["host"].is_string()
            && b.get("family")
                .is_some_and(|f| f.is_null() || f.is_string()),
        "turn identity"
    );
    if b["phase"] == "round-end-done" {
        ensure!(
            b["forge_has"] == true
                && b["from_turn"].as_str().is_some_and(is_id)
                && b["binding"].is_u64()
                && b["end_head"].is_string(),
            "incomplete round end"
        );
        return Ok(());
    }
    ensure!(
        b["can_write"].is_boolean() && b["started_at"].is_string(),
        "turn start"
    );
    for note in b["notes"].as_array().context("turn notes")? {
        ensure!(
            note["id"].as_str().is_some_and(is_id) && note.get("from").is_none_or(seat),
            "invalid note"
        );
    }
    for trigger in b["trigger"].as_array().into_iter().flatten() {
        ensure!(
            seat(&trigger["to"]) && seat(&trigger["from"]),
            "trigger seat"
        );
    }
    if b["phase"] == "started" {
        return Ok(());
    }
    ensure!(
        b["ended_at"].is_string() && b["outcome"].is_string(),
        "missing end"
    );
    match b["phase"].as_str() {
        Some("ended") => ensure!(b["duration_ms"].is_u64(), "missing duration"),
        Some("failed") => ensure!(
            b["ending"]["kind"].is_string()
                && (b["ending"]["kind"] != "limit" || b["ending"].get("limit").is_some()),
            "missing ending"
        ),
        _ => bail!("unknown phase"),
    }
    Ok(())
}

// As in v2 check_merge_sha, the all-zero head is not a landing. This
// evidence can free a place even while state's picture is behind.
fn landed(b: &Value, about: &About) -> Result<()> {
    let merge = &b["merge"];
    ensure!(
        about.head.as_deref().is_some_and(commit)
            && merge["merge_commit"].as_str().is_some_and(commit)
            && merge["resulting_main"].as_str().is_some_and(commit),
        "invalid merge"
    );
    if b["mark"] != "owner" || merge.get("previous_main").is_some() {
        ensure!(
            merge["previous_main"].as_str().is_some_and(commit),
            "invalid previous main"
        );
    }
    for unit in b["units"].as_array().context("missing units")? {
        ensure!(unit["unit"].is_string(), "invalid unit");
        for platform in unit["platforms"].as_array().context("missing platforms")? {
            ensure!(
                matches!(
                    platform.as_str().and_then(|s| s.split_once('-')),
                    Some(("linux" | "windows" | "macos", "arm64" | "x86_64"))
                ),
                "invalid platform"
            );
        }
    }
    match (b.get("mark").and_then(Value::as_str), b.get("override")) {
        (None | Some("rules" | "owner"), None) => (),
        (Some("override"), Some(record)) => {
            ensure!(
                record["request"].as_str().is_some_and(is_id)
                    && record["by"].as_str().is_some_and(is_sender)
                    && record["reason"].as_str().is_some_and(|s| !s.is_empty()),
                "invalid override"
            );
            for line in record["unmet"]
                .as_array()
                .context("missing prerequisites")?
            {
                ensure!(
                    matches!(line["status"].as_str(), Some("missing" | "fails")),
                    "invalid prerequisite"
                );
            }
        }
        _ => bail!("invalid landing mark"),
    }
    Ok(())
}

pub(crate) fn fact(m: &Message) -> Result<Fact> {
    let b = &m.body;
    let about = || m.env.about.as_ref().context("missing about");
    let task = |n: Option<u64>| -> Result<Task> {
        Ok(Task {
            repo: about()?
                .repo
                .clone()
                .filter(|r| is_repo(r))
                .context("missing repository")?,
            issue: n.filter(|n| *n > 0).context("missing issue")?,
        })
    };
    let bridge = m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
    match (m.env.kind.as_str(), m.env.v) {
        ("evt.rules.changed", 1) => {
            ensure!(
                crate::schema::accepts("evt.rules.changed.v1", b)
                    && m.env.sender == "rules"
                    && b["revision"].as_u64().is_some_and(|r| r > 0),
                "invalid rules event"
            );
            Ok(Fact::Rules)
        }
        ("evt.lander.status", 1) => {
            let a = about()?;
            ensure!(
                crate::schema::accepts("evt.lander.status.v1", b)
                    && m.env.sender == "lander"
                    && a.repo.as_deref() == b["repo"].as_str()
                    && a.repo.is_some()
                    && a.pr == b["pr"].as_u64()
                    && a.pr.is_some()
                    && a.head.as_deref() == b["head"].as_str(),
                "invalid lander status"
            );
            ensure!(
                b["main"].is_null() || b["main"].as_str().is_some_and(commit),
                "invalid main"
            );
            Ok(Fact::Main(crate::refusal::Ask {
                repo: a.repo.clone().context("missing repository")?,
                pr: a.pr.context("missing PR")?,
                request: b["request"].as_str().unwrap_or_default().into(),
                seq: m.place.seq,
            }))
        }
        ("evt.lander.refused", 1) => Ok(Fact::Refusal(crate::refusal::Refusal::read(m)?)),
        ("evt.roles.receipt" | "evt.roles.signoff", 2) => {
            let schema = if m.env.kind == "evt.roles.receipt" {
                "evt.roles.receipt.v2"
            } else {
                "evt.roles.signoff.v2"
            };
            ensure!(
                bridge && crate::schema::accepts(schema, b),
                "invalid bridge review event"
            );
            // A targeted bridge finding can set the cutoff even when
            // its reviewer stamp cannot prove a checkout or a round.
            let finding = m.env.kind == "evt.roles.receipt" && b["verdict"] == "findings";
            if about()?.issue.is_none()
                || b.get("batch").is_some()
                || (!finding && (!b["reviewer"].is_object() || m.env.from_seat().is_none()))
            {
                return Ok(Fact::Other);
            }
            let t = task(about()?.issue)?;
            let proof = crate::proof::Seen::read(m, &t)?;
            Ok(Fact::Receipt(t, Box::new(proof)))
        }
        ("evt.bridge.seat", 1) => {
            ensure!(
                bridge
                    && b["host"].as_str() == m.env.sender.strip_prefix("bridge.")
                    && crate::schema::accepts("evt.bridge.seat.v1", b),
                "invalid seat event"
            );
            if b["seat"]["kind"] != "worker" || b["role"] != "reviewer" {
                return Ok(Fact::Other);
            }
            let w: Worker = serde_json::from_value(b["seat"].clone())?;
            ensure!(
                b.get("task").is_none_or(|t| *t == json!(w.task)),
                "wrong seat task"
            );
            Ok(Fact::Seat(w))
        }
        ("evt.forge.pr", 1) => Ok(Fact::Pull(crate::pull::Observation::read(m)?)),
        ("evt.roles.ready", 1) => {
            let a = about()?;
            let t = task(a.issue)?;
            ensure!(
                bridge
                    && a.head.as_deref().is_some_and(commit)
                    && a.pr != Some(0)
                    && a.pr != a.issue
                    && b["text"].as_str().is_some_and(|s| !s.is_empty())
                    && b.get("override")
                        .is_none_or(|id| id.as_str().is_some_and(is_id)),
                "invalid Ready"
            );
            if let Some(parts) = &m.env.seat_parts {
                use hgl_ai_kit::Seat;
                let (repo, issue) = match &parts.seat {
                    Seat::Worker { repo, issue, role }
                        if role == "impl" && m.env.role.as_deref() == Some("implementor") =>
                    {
                        (repo, issue)
                    }
                    Seat::Topic { repo, issue, .. }
                        if matches!(
                            m.env.role.as_deref(),
                            Some("designer" | "controller" | "architect" | "triage")
                        ) =>
                    {
                        (repo, issue)
                    }
                    _ => bail!("not a writer"),
                };
                ensure!(
                    repo == &t.repo && *issue == t.issue,
                    "Ready for another task"
                );
            } else {
                ensure!(
                    m.env.role.as_deref() == Some("implementor"),
                    "not an implementor"
                );
            }
            // Validate legacy stamps for v1 compatibility. Never use their families.
            if let Some(old) = b.get("ready_authors") {
                ensure!(
                    serde_json::from_value::<Task>(old["task"].clone())? == t
                        && old["families"].as_array().is_some_and(|a| a
                            .iter()
                            .all(|v| v.as_str().is_some_and(crate::worker::valid_family))),
                    "invalid legacy authors"
                );
            }
            Ok(Fact::Ready(t))
        }
        ("evt.lander.landed", 1) => {
            let about = about()?;
            ensure!(m.env.sender == "lander", "invalid landing sender");
            landed(b, about)?;
            match about.issue {
                Some(issue) => Ok(Fact::Closed(task(Some(issue))?)),
                None => Ok(Fact::Other),
            }
        }
        ("evt.forge.issue", 1) => {
            ensure!(m.env.sender == "forge", "invalid issue sender");
            let t = task(b["number"].as_u64())?;
            match b["kind"].as_str() {
                Some("issue-labelled") => {
                    ensure!(
                        timestamp(&b["created_at"])
                            && timestamp(&b["updated_at"])
                            && b["labels"].is_array(),
                        "invalid labels"
                    );
                    let labels: Vec<String> = serde_json::from_value(b["names"].clone())?;
                    Ok(Fact::Labelled(
                        t,
                        Requirement::parse(&labels).map(|r| r.complexity),
                    ))
                }
                Some("issue-closed") if timestamp(&b["closed_at"]) => Ok(Fact::Closed(t)),
                Some("issue-opened") => {
                    if let Some(title) = b.get("title") {
                        ensure!(
                            title
                                .as_str()
                                .is_some_and(|s| (1..=1024).contains(&s.len())),
                            "invalid issue title"
                        );
                    }
                    Ok(Fact::Other)
                }
                Some("issue-edited") if revision(&b["revision"]) => Ok(Fact::Other),
                _ => bail!("invalid issue event"),
            }
        }
        ("evt.bridge.turn", 2) => {
            ensure!(bridge, "invalid turn sender");
            turn(b)?;
            match crate::cap::turn_task(b) {
                Ok(task) => {
                    if b["can_write"] == true || b["phase"] == "round-end-done" {
                        if let Some(a) = &m.env.about {
                            ensure!(
                                a.repo.as_ref().is_none_or(|r| r == &task.repo)
                                    && a.issue.is_none_or(|n| n == task.issue),
                                "turn task mismatch"
                            );
                        }
                        if matches!(b["seat"]["kind"].as_str(), Some("worker" | "topic")) {
                            ensure!(
                                b["seat"]["repo"] == task.repo && b["seat"]["issue"] == task.issue,
                                "foreign turn seat"
                            );
                        }
                    }
                    Ok(Fact::Turn(task))
                }
                Err(_) if b["can_write"] != true => Ok(Fact::Other),
                Err(e) => Err(e.into()),
            }
        }
        ("evt.roles.done", 2) => {
            ensure!(
                b["text"].as_str().is_some_and(|s| !s.is_empty()),
                "missing text"
            );
            if b.get("for").is_none() && b.get("ask").is_none() {
                return Ok(Fact::Other);
            }
            let about = about()?;
            let ask = b["ask"]
                .as_str()
                .filter(|id| is_id(id) && about.ask.as_deref() == Some(*id))
                .context("ask mismatch")?;
            let role = match (b["for"].as_str(), m.env.role.as_deref()) {
                (Some("debug"), Some("debugger")) => "debug",
                (Some("tests"), Some("test-writer")) => "test",
                _ => bail!("wrong role for completion"),
            };
            Ok(Fact::Done(task(about.issue)?.worker(role), ask.into()))
        }
        ("evt.coordinator.decision", 2) if m.env.sender == "coordinator" => {
            ensure!(
                crate::schema::accepts("evt.coordinator.decision.v2", b),
                "invalid decision"
            );
            if b["rule"] == crate::wake::RULE && b["state"] == "not-acted" {
                Ok(Fact::Wake(task(about()?.issue)?))
            } else {
                Ok(Fact::Other)
            }
        }
        _ => bail!("unsupported event"),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Step {
    pub trigger: u64,
    // Latest matching turn end acknowledged while this bind was uncertain.
    pub completed: Option<u64>,
    // A reservation still needs its last complete class for capacity
    // planning. An unstarted task cannot use that class after a void.
    #[serde(default)]
    pub incomplete_labels: bool,
    // Original delivery when this step replaces a voided bind.
    pub replay: Option<u64>,
    pub worker: Worker,
    pub class: Complexity,
    pub choice: Result<Recommendation, String>,
}

impl Step {
    pub fn delivery(&self) -> u64 {
        self.replay.unwrap_or(self.trigger)
    }

    pub fn id(&self) -> String {
        format!("route-{}", self.trigger)
    }
    fn about(&self) -> About {
        About {
            repo: Some(self.worker.task.repo.clone()),
            issue: Some(self.worker.task.issue),
            ..About::default()
        }
    }
    pub fn request(&self) -> Bind<'_> {
        Bind {
            id: self.id(),
            trigger: self.trigger,
            worker: &self.worker,
            binding: &self.choice.as_ref().unwrap().binding,
        }
    }
    pub fn decision_event(&self) -> Draft {
        let mut event = json!({"trigger":self.trigger,"rule":"queue-assign","state":"applied","to":null,"candidates":[]});
        match &self.choice {
            Ok(pick) => {
                event["action"] = json!("assign");
                event["binding"] = self.request().parts();
                event["reason"] = json!(pick.reason);
            }
            Err(why) => {
                event["action"] = json!("park");
                event["reason"] = json!(why);
            }
        }
        Draft::new("evt.coordinator.decision", event)
            .v(2)
            .id(self.id())
            .about(self.about())
    }
    pub fn note(&self) -> Draft {
        let about = About {
            step: Some(self.id()),
            ..self.about()
        };
        let t = &self.worker.task;
        let text = format!("[coord] Assign {}#{}", t.repo, t.issue);
        Draft::new("note.assign", json!({"text":text,"class":self.class}))
            .id(format!("assign-{}", self.trigger))
            .about(about)
    }
}

pub(crate) struct Bind<'a> {
    pub id: String,
    pub trigger: u64,
    pub worker: &'a Worker,
    pub binding: &'a crate::Binding,
}

impl Bind<'_> {
    pub fn parts(&self) -> Value {
        let mut body = json!(self.binding);
        body["worker"] = self.worker.parts();
        body
    }
    pub fn bind(&self) -> Draft {
        let mut body = self.parts();
        body["step"] = json!(self.id);
        let request = Draft::new("req.bridge.bind", body)
            .id(new_id())
            .about(About {
                step: Some(self.id.clone()),
                repo: Some(self.worker.task.repo.clone()),
                issue: Some(self.worker.task.issue),
                ..Default::default()
            });
        if self.worker.role == "impl" {
            request
        } else {
            request.host(&self.binding.host)
        }
    }
    pub fn void(&self) -> Draft {
        let mut request = self.bind();
        let body = request.body.as_object_mut().expect("binding object");
        body.remove("account");
        body.remove("model");
        body.insert("void".into(), json!(true));
        request
    }
}
