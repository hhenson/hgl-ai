//! v2 per-turn endpoint. The checked messages from roles and the relay go
//! through the same authorization, stamping and ask journal.
use super::*;
use futures::stream::FuturesUnordered;
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
};

pub const ENDPOINT_ENV: &str = "HGL_AI_NOTE_ENDPOINT";
pub const TOKEN_ENV: &str = "HGL_AI_NOTE_TOKEN";
const MAX_REQUEST: usize = 7 * (1 << 20) + 64 * 1024;
pub(super) const MAX_IN_FLIGHT: usize = 8;
// Bound both seat rewrites and time spent competing for the global EVT tail.
pub(super) const READY_ATTEMPTS: usize = 8;

/// `evt.roles.run` could not be sent because neither the turn nor its login's
/// standing reading had a vendor account fingerprint (hgl-ai#5247).
#[derive(Debug)]
pub(super) struct NoAccount;

impl std::fmt::Display for NoAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the login has no usage reading for its vendor account")
    }
}

impl std::error::Error for NoAccount {}

pub(super) struct Handler {
    pub bus: Bus,
    pub cfg: SeatConfig,
    pub doc: Document,
    /// The document's turn, which every send checks.
    pub turn: String,
    /// The command's turn, which its warnings name.
    pub job: String,
    /// The command was told that its preparation is accepted, or is about to
    /// be. One that is only saved is evidence for the recovery, and lets the
    /// command do nothing. It is not kept: the command ends with this bridge.
    pub confirmed: AtomicBool,
    /// What the answer is about, where the turn was given a contract read.
    pub read: Option<kit::About>,
    /// The thread of the note that started the turn, where that names one.
    pub thread: Option<String>,
    /// The wake that started the turn, where one did.
    pub wake: Option<deputy::Wake>,
    /// States the start of a control seat's own turn once its command runs. None: the turn
    /// states that itself, once it is prepared.
    pub starts: Option<Bus>,
    /// Its answer went out, or may have.
    answered: AtomicBool,
    warning: Arc<Mutex<Option<String>>>,
    said: Mutex<Said>,
}

/// What became of the turn's messages, by its relay and by its result, as far
/// as the end states it ([`work::ended`]).
#[derive(Clone, Default)]
pub(super) struct Said {
    /// A role event but `run` went out, or may have.
    pub spoke: bool,
    /// The build and test runs that their service refused.
    pub refused: Vec<Value>,
}

impl Said {
    fn note(&mut self, kind: &str, sent: &Result<Value>) {
        match (kind, sent) {
            ("req.builder.run" | "req.tester.run", Ok(reply)) if reply["state"] == "refused" => {
                let reason = reply["reason"].as_str().unwrap_or_default();
                self.refused.push(json!({"id":reply["id"],"kind":kind,
                    "reason":redact::single_line(reason, 512)}));
            }
            // Usage says nothing of the work.
            ("evt.roles.run", _) => {}
            (_, Ok(_)) => self.spoke |= kind.starts_with("evt.roles."),
            // Only a check here or a denial shows that nothing went out.
            (_, Err(error)) => {
                let unknown = error.is::<requests::Unknown>()
                    || error
                        .downcast_ref::<kit::HubError>()
                        .is_some_and(|e| !matches!(e, kit::HubError::Denied { .. }));
                self.spoke |= unknown && kind.starts_with("evt.roles.");
            }
        }
    }
}

// A control seat cannot send a worker's report, distillation, Ready or
// receipt. In particular no role can send an override or a coordinator note.
pub(super) fn version(role: &str, kind: &str) -> Option<u32> {
    let worker = matches!(
        role,
        "implementor" | "reviewer" | "debugger" | "test-writer" | "pin-updater"
    );
    // It writes in a thread, proposes and reads. What it wants done goes through unit owner's gate.
    // The list is its own: a kind added below for the other roles is not opened for it.
    if role == deputy::ROLE {
        return match kind {
            "evt.roles.run" | "req.forge.find" => Some(2),
            "evt.roles.question" | "evt.roles.proposed" | "req.owner.find" | "req.builder.log"
            | "req.tester.log" => Some(1),
            _ => None,
        };
    }
    match kind {
        "evt.roles.ready" if matches!(role, "implementor" | "pin-updater") => Some(1),
        "evt.roles.receipt" if role == "reviewer" => Some(2),
        "note.report" if matches!(role, "debugger" | "test-writer") => Some(1),
        "note.distil" if worker => Some(1),
        "evt.roles.signoff" if role == "architect" => Some(2),
        "evt.roles.escaped" if role == "triage" => Some(1),
        "evt.roles.done" | "evt.roles.run" | "req.builder.run" => Some(2),
        "req.builder.again" if role == "controller" => Some(2),
        "req.rules.set"
        | "req.bridge.run"
        | "req.tester.again"
        | "req.scheduler.trigger"
        | "req.coordinator.again"
            if role == "controller" =>
        {
            Some(1)
        }
        // It reads alone: this version also lists issues and gives one whole (hgl-ai#5149).
        "req.forge.find" => Some(2),
        // Only this version closes an issue.
        "req.forge.write" if role == "triage" => Some(3),
        "req.tester.run" | "req.builder.log" | "req.tester.log" | "req.forge.write"
        | "evt.roles.blocked" | "evt.roles.asked" | "evt.roles.question" => Some(1),
        _ => None,
    }
}

/// What the deputy reads beside every role's documents. Each is named by itself: the same
/// units keep records of their own under `doc.<unit>.`, with requests and addresses in them.
fn deputys(name: &str) -> bool {
    matches!(name, "doc.notifier.wakes" | "doc.coordinator.accounts")
        || [
            "doc.usage.account.",
            "doc.usage.seat.",
            "doc.lander.queue.",
            "doc.deploy.host.",
            "doc.coordinator.blocked.",
            "doc.coordinator.triage.",
            "doc.coordinator.waiting.",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Whether a turn of `role` may read the document `name`, or every document whose name
/// starts with it where it is a prefix, which ends with a dot.
fn public(role: &str, name: &str) -> bool {
    name == RULES
        || (role == deputy::ROLE && deputys(name))
        || [
            "doc.state.",
            "doc.owner.thread.",
            "doc.builder.build.",
            "doc.tester.run.",
            "doc.rules.archive.",
            "doc.forge.branch.",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Whether `id` names a thread that a role's words of this type may go to: a
/// question (`q-`), or for a message also a conversation (`c-`).
pub(super) fn is_thread(id: &str, words: &Value) -> bool {
    let token = id
        .strip_prefix("q-")
        .or_else(|| id.strip_prefix("c-").filter(|_| words == "message"));
    token.is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A unit's name, as `file.unit.v1` has it: `^[a-z][a-z0-9-]{0,31}$`. State
/// ignores a `unit:` label with any other.
fn is_unit(s: &str) -> bool {
    kit::hub::is_host(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

/// Of the forge's writes a worker may ask for one: a new issue in its task's
/// repository, which it labels with units alone. The first line of the text
/// says who proposed it, where nothing that the worker wrote can hide it.
fn check_proposal(name: &str, role: &str, task: (&str, u64), body: &mut Value) -> Result<()> {
    let (repo, issue) = task;
    let op = body["op"].as_str().unwrap_or("a write without op");
    ensure!(
        op == "create_issue",
        "a worker may ask the forge for a new issue only (create_issue), not {op}"
    );
    ensure!(
        body["repo"] == repo,
        "a worker may propose an issue only in the repository of its task: {repo}"
    );
    for label in body["labels"].as_array().into_iter().flatten() {
        let label = label.as_str().context("a label is no text")?;
        let Some(unit) = label.strip_prefix("unit:") else {
            anyhow::bail!("a worker may give a new issue unit:* labels only, not {label}");
        };
        ensure!(
            is_unit(unit),
            "a unit: label takes a unit's name (^[a-z][a-z0-9-]{{0,31}}$), not {label}"
        );
    }
    // A body without a text is left for the contract to refuse.
    if let Some(text) = body["body"].as_str() {
        body["body"] = json!(format!(
            "Proposed by the {role} of #{issue} (seat `{name}`).\n\n{text}"
        ));
    }
    Ok(())
}

/// The two words that answer a contract read.
fn is_answer(kind: &str) -> bool {
    matches!(kind, "evt.roles.done" | "evt.roles.blocked")
}

/// Whether the error of a write leaves open that the hub made it.
fn perhaps_written(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<kit::HubError>(),
        Some(kit::HubError::Unreachable { .. } | kit::HubError::Invalid(_))
    )
}

impl Handler {
    pub fn new(
        bus: Bus,
        cfg: SeatConfig,
        doc: Document,
        (turn, job): (String, String),
        warning: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            bus,
            cfg,
            doc,
            turn,
            job,
            confirmed: Default::default(),
            read: None,
            thread: None,
            wake: None,
            starts: None,
            answered: AtomicBool::new(false),
            warning,
            said: Default::default(),
        }
    }

    pub fn said(&self) -> Said {
        self.said.lock().unwrap().clone()
    }

    /// Nothing goes out for a turn that the document no longer shows, as
    /// after a bind wrote it over, nor for one whose preparation is not saved
    /// and confirmed. A control seat's lease is fenced by the revision of each
    /// of its own writes.
    async fn current(&self) -> Result<()> {
        if !seat::is_bound(&self.cfg.name) {
            return Ok(());
        }
        let doc = self.bus.record(&self.doc).await?;
        self.may_send(&doc.value["turn"])
    }

    fn may_send(&self, turn: &Value) -> Result<()> {
        ensure!(turn["id"] == self.turn, "turn ended");
        ensure!(self.prepared_turn(turn), "the turn has not prepared");
        ensure!(
            self.confirmed.load(Ordering::Acquire),
            "the turn's preparation is not confirmed"
        );
        Ok(())
    }

    async fn read(&self, request: &Value) -> Result<Value> {
        let name = request["doc"].as_str().context("no document")?;
        let name = if name == "doc.rules" { RULES } else { name };
        ensure!(public(&self.cfg.role, name), "{name} is private");
        let hub = &self.bus.hub;
        let doc = if let Some(at) = request["revision"].as_u64() {
            hub.doc_get_at(name, Revision(at)).await?
        } else {
            hub.doc_get(name).await?
        };
        Ok(match doc {
            Some(doc) => json!({"revision":doc.revision.0,"value":doc.value}),
            None => json!({"missing":true}),
        })
    }

    /// The names under a prefix, where each of them may be read.
    async fn list(&self, request: &Value) -> Result<Value> {
        let prefix = request["prefix"].as_str().context("no prefix")?;
        ensure!(
            prefix.ends_with('.') && public(&self.cfg.role, prefix),
            "not every document under {prefix} may be read"
        );
        Ok(json!({"names":self.bus.hub.doc_keys(prefix).await?}))
    }

    async fn handle(&self, request: &Value) -> Result<Value> {
        let line = json!({"request":request,"reply":{"error":"refused"}});
        self.bus
            .check("cmd.bridge.relay.v2", &line)
            .context("the request breaks the contract cmd.bridge.relay.v2")?;
        if let Some(list) = request.get("list") {
            return self.list(list).await;
        }
        if let Some(read) = request.get("read") {
            return self.read(read).await;
        }
        if let Some(send) = request.get("send") {
            // Roles checks the model's answer and its checkout first, and gives it with
            // the turn's result.
            ensure!(
                self.read.is_none() || !is_answer(send["kind"].as_str().unwrap_or_default()),
                "the answer to a contract read goes out with the turn's result"
            );
            return self.send(send).await;
        }
        // Legacy drafts carry role notes (report/distil), which require a
        // worker. Review and resolution commands require a review seat.
        anyhow::bail!("command unavailable to a control seat")
    }

    pub async fn warning(&self, warning: &Value) -> Result<()> {
        let id = warning["id"].as_str().context("missing warning id")?;
        ensure!(
            id.starts_with("soft-limit-")
                && kit::hub::is_id(id)
                && warning["kind"] == "evt.roles.limit"
                && warning["body"]["turn"] == self.job,
            "foreign warning"
        );
        self.bus.check("evt.roles.limit.v2", &warning["body"])?;
        *self.warning.lock().unwrap() = Some(id.into());
        let mut draft = Draft::new("evt.roles.limit", warning["body"].clone())
            .id(id)
            .v(2);
        if let Some(a) = warning.get("about") {
            draft = draft.about(serde_json::from_value(a.clone())?);
        }
        let draft = self.stamp(draft)?;
        self.publish(draft, None).await
    }

    fn login(&self) -> Option<seat::Login> {
        seat::Login::of(&self.cfg.name, &self.cfg.binding)
    }

    fn stamp(&self, draft: Draft) -> Result<Draft> {
        seat::stamp(draft, &self.cfg.name, &self.cfg.role, self.login().as_ref())
    }

    /// Whether `message` is the done of a contract read whose turn did not end clean.
    pub fn unfinished(&self, message: &Value, outcome: &str) -> bool {
        self.read.is_some() && message["kind"] == "evt.roles.done" && outcome != "clean"
    }

    /// Bind a designer's done or blocked to the contract read that the turn was given:
    /// the bridge fills what it is about, and refuses any other request, pull request or
    /// head. True: this is that read's answer. Without a read it may name no step and no
    /// ask, by which the coordinator would match it.
    fn answers(&self, kind: &str, about: &mut kit::About) -> Result<bool> {
        if self.cfg.role != "designer" || !is_answer(kind) {
            return Ok(false);
        }
        let Some(read) = &self.read else {
            ensure!(
                about.step.is_none() && about.ask.is_none(),
                "this turn was given no contract read to answer"
            );
            return Ok(false);
        };
        let (stated, given) = (json!(&*about), json!(read));
        let mut stated = stated.as_object().into_iter().flatten();
        ensure!(
            stated.all(|(key, value)| given.get(key) == Some(value)),
            "the answer is about another request than this turn's"
        );
        *about = read.clone();
        Ok(true)
    }

    /// The document `value` still shows the turn that took the read in, under the
    /// binding that it runs with.
    fn holds_read(&self, read: &kit::About, value: &Value) -> bool {
        let (turn, ours) = (&value["turn"], &self.cfg.binding);
        turn["notes"][0].as_str() == read.ask.as_deref()
            && turn["binding"] == ours["number"]
            && bindings::in_force(value)
                .is_some_and(|b| b["number"] == ours["number"] && b["host"] == ours["host"])
    }

    /// Reserve the next EVT place under the same revision that a bind must
    /// replace. If the bind wins, the reservation fails. If we win, the bind
    /// closes any open slot first (see bound::save_binding). Even a
    /// publish delayed in transit then cannot first append after displacement.
    async fn publish_ready(&self, draft: Draft) -> Result<()> {
        let attempts = self.bus.limits().ready_attempts;
        for _ in 0..attempts {
            let mut doc = self.bus.record(&self.doc).await?;
            self.may_send(&doc.value["turn"])?;
            let tail = self.bus.hub.events_tail().await?.seq;
            let mut next = doc.value.clone();
            next["turn"]["ready_tail"] = json!(tail);
            if !doc.save_if_current(&self.bus, next).await? {
                continue;
            }
            let ready = draft.clone().expected_events_tail(tail);
            // Each reservation can follow a conflict or a long PR scan.
            ways::check_grant(&self.bus, &doc.value["turn"]["waived"]).await?;
            // A `fresh` is a document's update, which the comparison of the tail misses.
            replies::still_tested(&self.bus, &draft).await?;
            match self.bus.hub.publish(ready).await {
                // Another event took the place. Check ownership again before
                // reserving another, keeping the original message id.
                Err(kit::HubError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Ok(()),
            }
        }
        anyhow::bail!("Ready publication lost {attempts} consecutive comparisons")
    }

    async fn publish(&self, draft: Draft, to: Option<kit::hub::Seat>) -> Result<()> {
        let _turn = if seat::is_bound(&self.cfg.name) {
            if draft.kind == ways::MADE {
                return self.publish_ready(draft).await;
            }
            let doc = self.bus.record(&self.doc).await?;
            self.may_send(&doc.value["turn"])?;
            if let Some(read) = self.read.as_ref().filter(|_| is_answer(&draft.kind)) {
                ensure!(
                    self.holds_read(read, &doc.value),
                    "the contract read is not this turn's"
                );
            }
            Some(doc)
        } else {
            None
        };
        match to {
            Some(seat) => self.bus.hub.send_note_to(&seat, draft).await?,
            None => self.bus.hub.publish(draft).await?,
        };
        Ok(())
    }

    /// Publish the one answer to the turn's contract read. Where the hub's
    /// acknowledgement is lost it goes again under its id, which is stored once.
    async fn answer(&self, draft: Draft) -> Result<()> {
        ensure!(
            !self.answered.swap(true, Ordering::Relaxed),
            "the contract read has its answer"
        );
        let id = draft.id.clone().context("an answer needs an id")?;
        match self.publish(draft.clone(), None).await {
            Err(error) if perhaps_written(&error) => self
                .publish(draft, None)
                .await
                .map_err(|_| requests::Unknown(id).into()),
            sent => sent,
        }
    }

    /// A worker speaks of its own task only, and from its own tree.
    fn check_worker(
        &self,
        seat: &kit::hub::Seat,
        kind: &str,
        tree: Option<&Value>,
        about: &mut kit::About,
        body: &mut Value,
    ) -> Result<()> {
        let kit::hub::Seat::Worker { role, repo, issue } = seat else {
            return Ok(());
        };
        ensure!(
            about.repo.as_ref().is_none_or(|r| r == repo)
                && about.issue.is_none_or(|i| i == *issue),
            "another task"
        );
        if kind == "note.distil" {
            // It names no task, so that it opens no topic.
            ensure!(about.issue.is_none(), "a distil note names no task");
        } else {
            about.repo = Some(repo.clone());
            about.issue = Some(*issue);
        }
        if kind == "req.forge.write" {
            check_proposal(
                &self.cfg.name,
                &self.cfg.role,
                (repo.as_str(), *issue),
                body,
            )?;
        }
        let own = matches!(role.as_str(), "debug" | "test")
            .then(|| seat::tree(seat, self.cfg.binding["host"].as_str()?))
            .flatten();
        let named = tree.or(body.get("tree")).cloned();
        if let Some(named) = &named {
            // An implementor's build of an earlier commit runs in the task's test tree,
            // since its own tree stands at the branch's head.
            let earlier =
                (role == "impl" && kind == "req.builder.run" && body["purpose"] == "iterate")
                    .then(|| seat::tree(seat, self.cfg.binding["host"].as_str()?))
                    .flatten()
                    .map(|task| format!("{task}=test"));
            ensure!(
                own.as_ref()
                    .or(earlier.as_ref())
                    .is_some_and(|own| named == own),
                "foreign tree"
            );
        }
        // A debug or test worker builds its own copy, never the task's tree.
        if kind == "req.builder.run"
            && let Some(own) = own
        {
            ensure!(
                matches!(body["purpose"].as_str(), Some("iterate" | "custom")),
                "a copy has no ready build"
            );
            body["tree"] = json!(own);
        } else if let Some(named) = named
            && kind == "req.builder.run"
        {
            body["tree"] = named;
        }
        let closes = match role.as_str() {
            "debug" => Some("debug"),
            "test" => Some("tests"),
            _ => None,
        };
        let field = match kind {
            "evt.roles.done" => "for",
            "note.report" => "of",
            _ => return Ok(()),
        };
        if body.get("ask").is_none() && body.get(field).is_none() && kind == "evt.roles.done" {
            return Ok(());
        }
        ensure!(
            closes.is_some_and(|what| body[field] == what),
            "not this role's completion"
        );
        let ask = body["ask"].as_str().context("missing ask")?;
        ensure!(about.ask.as_deref().is_none_or(|a| a == ask), "another ask");
        about.ask = Some(ask.into());
        Ok(())
    }

    /// The life of the task that a build is of: a worker's own binding names it, and for
    /// any other seat the binding of the task's implementor. None: the first.
    async fn build_life(&self, seat: &kit::hub::Seat, about: &kit::About) -> Result<Option<u64>> {
        if matches!(seat, kit::hub::Seat::Worker { .. }) {
            let doc = self.bus.record(&self.doc).await?;
            return Ok(bindings::task_life(&doc.value));
        }
        let repo = about.repo.as_deref().context("missing repository")?;
        let issue = about.issue.context("missing task")?;
        let life = topics::implementors_life(&self.bus, repo, issue).await?;
        Ok(life.map(|(life, _)| life))
    }

    /// The note that started the turn, where one alone did. An interrupted write of the
    /// document is not settled here: the event's own send says which ID it left open.
    async fn started_by(&self) -> Result<Option<Value>> {
        let doc = self.doc.lock().await;
        let turn = &doc.value["turn"];
        ensure!(turn["id"] == self.turn, "turn ended");
        let notes = turn["notes"].as_array().map(Vec::as_slice);
        Ok(match notes {
            Some([note]) => Some(note.clone()),
            _ => None,
        })
    }

    /// The vendor account fingerprint for `evt.roles.run` (hgl-ai#5247):
    /// from the turn in the seat's document, else (only when the field is
    /// absent, for a turn started by an older bridge) from the login's standing
    /// reading. Never made up.
    async fn run_account(&self) -> Result<Option<String>> {
        let mut doc = self.doc.lock().await;
        if doc.value.is_null() {
            doc.reload(&self.bus).await?;
        }
        let turn = &doc.value["turn"];
        ensure!(turn["id"] == self.turn, "turn ended");
        let recorded = turn.get(accounts::TURN_ACCOUNT).cloned();
        drop(doc);
        match recorded {
            Some(Value::String(fp)) if accounts::is_fingerprint(&fp) => Ok(Some(fp)),
            // New turns record explicit `null` when no reading stood at start:
            // never fall back to a later standing reading.
            Some(_) => Ok(None),
            // Absent field: turn started by an older bridge; fall back to
            // the login's standing reading.
            None => Ok(self
                .bus
                .link
                .as_ref()
                .and_then(|link| link.logins().account(&self.cfg))),
        }
    }

    pub(super) fn insert_ask(next: &mut Value, ask: Value) -> Result<()> {
        let asks = next
            .as_object_mut()
            .unwrap()
            .entry("asks")
            .or_insert(json!([]))
            .as_array_mut()
            .unwrap();
        ensure!(!asks.iter().any(|a| a["id"] == ask["id"]), "duplicate ask");
        asks.push(ask);
        Ok(())
    }

    pub async fn send(&self, message: &Value) -> Result<Value> {
        self.send_as(message, None).await
    }

    /// Send under `stable` where it is given: a note already on the hub under
    /// it is not sent again (a close that runs again sends each layer once).
    pub async fn send_as(&self, message: &Value, stable: Option<String>) -> Result<Value> {
        let sent = self.send_checked(message, stable).await;
        let kind = message["kind"].as_str().unwrap_or_default();
        self.said.lock().unwrap().note(kind, &sent);
        sent
    }

    /// Recover a deferred Ready before ending the turn. Relay callers still
    /// receive the original answer or request id.
    pub async fn send_result(&self, message: &Value, stable: Option<String>) -> Result<()> {
        let Err(error) = self.send_as(message, stable).await else {
            return Ok(());
        };
        if message["kind"] == "req.builder.run"
            && message["body"]["purpose"] == "ready"
            && self.cfg.role == "implementor"
            && let Some(requests::Unknown(id)) = error.downcast_ref()
        {
            self.current().await?;
            let reply =
                requests::replay(&self.bus, &self.doc, &self.cfg.name, id, Some(&self.turn))
                    .await?;
            if let Some(reply) = reply {
                self.said
                    .lock()
                    .unwrap()
                    .note("req.builder.run", &Ok(reply));
            }
            return Ok(());
        }
        Err(error)
    }

    async fn send_checked(&self, message: &Value, stable: Option<String>) -> Result<Value> {
        self.current().await?;
        let kind = message["kind"].as_str().context("no kind")?;
        let v = version(&self.cfg.role, kind).with_context(|| {
            let role = &self.cfg.role;
            let article = if role.starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            };
            format!("{article} {role} may not send {kind}")
        })?;
        let seat = seat::parts(&self.cfg.name)?;
        let worker = matches!(seat, kit::hub::Seat::Worker { .. });
        let bound = seat::is_bound(&self.cfg.name);
        let to: Option<kit::hub::Seat> = message
            .get("to")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("invalid addressee")?;
        ensure!(
            (worker || message.get("tree").is_none()) && to.is_some() == kind.starts_with("note."),
            "no tree or addressee"
        );
        if kind == "note.distil" {
            ensure!(
                matches!(to, Some(kit::hub::Seat::Control { .. })),
                "a distil note is for a control seat"
            );
        }
        let mut body = message.get("body").context("no body")?.clone();
        let mut about: kit::About = message
            .get("about")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("invalid about")?
            .unwrap_or_default();
        about.check().map_err(anyhow::Error::msg)?;
        if worker {
            ensure!(body.is_object(), "invalid body");
            self.check_worker(&seat, kind, message.get("tree"), &mut about, &mut body)?;
        }
        let answer = self.answers(kind, &mut about)?;
        if kind == "evt.roles.done" && !worker {
            ensure!(
                body.get("for").is_none() && body.get("ask").is_none(),
                "worker completion"
            );
        }
        if matches!(kind, "evt.roles.signoff" | "evt.roles.receipt") {
            ensure!(body.is_object(), "invalid verdict");
            // The sign-off is the control seat's, whichever topic gave it.
            body["reviewer"] = match &seat {
                kit::hub::Seat::Topic { name, .. } => json!({"kind":"control","name":name}),
                _ => self.cfg.seat(),
            };
            for key in ["family", "model"] {
                body[key] = self.cfg.binding[key].clone();
            }
        }
        if kind == "evt.roles.signoff" && matches!(seat, kit::hub::Seat::Topic { .. }) {
            // The envelope names the control seat alone, so no reader can see
            // that the topic was another task's.
            let own = seat::task(&seat);
            ensure!(
                own["repo"] == body["repo"]
                    && own == json!({"repo":about.repo,"issue":about.issue}),
                "another task"
            );
        }
        if kind == "evt.roles.question" {
            let thread = about.ask.as_deref().context("missing thread")?;
            ensure!(is_thread(thread, &body["type"]), "invalid thread");
            ensure!(
                !deputy::is(&self.cfg) || body["type"] == "message",
                "a deputy may send a message in a thread only, and neither ask nor withdraw"
            );
            ensure!(
                body.get("note").is_none(),
                "only the bridge names the note that started the turn"
            );
            ensure!(
                body["type"] != "message"
                    || (body.get("title").is_none() && body.get("issue").is_none()),
                "only the bridge writes the title and the issue of a message"
            );
            if !worker
                && body["type"] == "message"
                && let Some(note) = self.started_by().await?
            {
                body["note"] = note;
                if let Some(wake) = &self.wake {
                    if let Some(title) = &wake.title {
                        body["title"] = json!(title);
                    }
                    if let Some(issue) = &wake.issue {
                        body["issue"] = json!(issue);
                    }
                }
            }
        }
        if kind == "evt.roles.proposed" {
            ensure!(body.is_object(), "invalid proposal");
            ensure!(
                body.get("note").is_none(),
                "only the bridge names the note that started the turn"
            );
            // By the note unit owner decides whether the owner asked, so the thread is its own.
            let own = self.thread.as_deref();
            let own = own.context("the note of this turn is in no thread")?;
            ensure!(
                about.ask.as_deref() == Some(own),
                "a proposal goes to the thread of this turn's note: {own}"
            );
            let note = self.started_by().await?;
            body["note"] = note.context("no one note started this turn")?;
        }
        if kind == "evt.roles.run" {
            // Roles names the binding of a worker's or a topic's usage.
            let number = &self.cfg.binding["number"];
            ensure!(
                body.is_object() && body.get("binding").is_none_or(|b| bound && b == number),
                "usage of another binding"
            );
            body["seat"] = self.cfg.seat();
            // The `id` of evt.bridge.turn, whatever roles gave (#3991).
            body["turn"] = json!(self.turn);
            for key in ["runtime", "host", "family", "model"] {
                body[key] = self.cfg.binding[key].clone();
            }
            if bound {
                body["task"] = seat::task(&seat);
                body["binding"] = self.cfg.binding["number"].clone();
            }
            let Some(account) = self.run_account().await? else {
                tracing::warn!(
                    "turn {}: evt.roles.run is not sent: no vendor account reading for login",
                    self.turn
                );
                return Err(NoAccount.into());
            };
            body["account"] = json!(account);
        }
        // The Ready of an override is the one that was asked for, and goes out once,
        // whichever of its turns sends it.
        let mut made = None;
        if kind == ways::MADE {
            let seat = self.bus.record(&self.doc).await?.value.clone();
            made = ways::Made::fit(&seat, &mut about, &body)?;
        }
        if let Some(made) = &made {
            if made.sent(&self.bus).await? {
                return Ok(json!({"id":made.id}));
            }
            made.stands(&self.bus).await?;
        }
        let stable = stable.filter(|_| kind.starts_with("note."));
        let once = stable.is_some();
        let id = match &made {
            Some(made) => made.id.clone(),
            // The turn has one answer, so that a second try stores no other.
            None if answer => format!("answer-{:x}", Sha256::digest(&self.turn)),
            None => stable.unwrap_or_else(new_id),
        };
        let ask = match kind {
            "req.builder.run" | "req.tester.run" => {
                ensure!(
                    body.is_object() && (worker || body.get("tree").is_none()),
                    "foreign tree"
                );
                let repo = about.repo.as_deref().context("missing repository")?;
                let issue = about.issue.context("missing task")?;
                ensure!(issue > 0 && body["repo"] == repo, "wrong task");
                if kind == "req.builder.run" {
                    ensure!(
                        body["issue"] == issue
                            && matches!(
                                body["purpose"].as_str(),
                                Some("iterate" | "ready" | "custom")
                            ),
                        "invalid role build"
                    );
                } else {
                    ensure!(body["kind"] == "custom", "invalid role test");
                }
                ensure!(body.get("notify_parts").is_none(), "foreign notify");
                if bound {
                    // The answer finds the asker by the envelope's seat parts.
                    ensure!(body.get("notify").is_none(), "foreign notify");
                } else {
                    ensure!(
                        body.get("notify").is_none_or(|n| *n == self.cfg.name),
                        "foreign notify"
                    );
                    body["notify"] = json!(self.cfg.name);
                }
                if kind == "req.builder.run" {
                    // Without it tree refuses the place of a task that was opened again.
                    // The bridge alone names it, whatever the seat gave.
                    let life = self.build_life(&seat, &about).await?;
                    let fields = body.as_object_mut().context("invalid body")?;
                    fields.remove("life");
                    if let Some(life) = life {
                        fields.insert("life".into(), json!(life));
                    }
                    Some("build")
                } else {
                    Some("test")
                }
            }
            "evt.roles.question" if body["type"] == "ask" => Some("question"),
            "evt.roles.asked" => {
                ensure!(
                    about.repo.is_some() && about.issue.is_some_and(|issue| issue > 0),
                    "missing ask task"
                );
                body["ask"].as_str()
            }
            _ => None,
        };
        if ask.is_some() && matches!(seat, kit::hub::Seat::Topic { .. }) {
            // Its answer names the ask's task, and a topic takes no note of
            // another: the ask would never end.
            let own = seat::task(&seat);
            ensure!(
                about.repo.as_ref().is_none_or(|r| own["repo"] == **r)
                    && about.issue.is_none_or(|i| own["issue"] == i),
                "another task"
            );
        }
        self.bus
            .check(&format!("{kind}.v{v}"), &body)
            .with_context(|| format!("the body breaks the contract {kind}.v{v}"))?;
        let row = if let Some(ask) = ask {
            let key = if ask == "question" {
                about.ask.as_deref().context("missing thread")?
            } else {
                &id
            };
            let mut row = json!({"id":key,"kind":ask,"turn":self.turn});
            if let (Some(repo), Some(issue)) = (&about.repo, about.issue) {
                row["task"] = json!({"repo":repo,"issue":issue});
            } else if body["repo"].is_string() && body["issue"].is_u64() {
                row["task"] = json!({"repo":body["repo"],"issue":body["issue"]});
            }
            if let Some(reference) = body.get("id") {
                row["ref"] = reference.clone();
            }
            replies::plan(&mut row, ask, &body);
            // Private, as the plan is: the reply has to be to a request in this role.
            row["role"] = json!(self.cfg.role);
            about.ask = Some(key.to_owned());
            if kind.starts_with("req.") {
                row["request"] = json!({"sender":self.bus.hub.identity(),"role":self.cfg.role,"body":body,"about":about});
                if let Some(login) = self.login() {
                    row["request"]["login"] = json!(login);
                }
            }
            Some(row)
        } else {
            None
        };
        if events::journaled(kind) {
            let event = events::Event {
                id,
                kind: kind.into(),
                v,
                turn: self.turn.clone(),
                sender: self.bus.hub.identity().into(),
                role: self.cfg.role.clone(),
                about,
                body,
                login: self.login(),
            };
            return event.send(&self.bus, &self.doc, &self.cfg.name, row).await;
        }
        let journaled = row.is_some();
        if let Some(mut row) = row {
            let mut doc = self.bus.record(&self.doc).await?;
            ensure!(doc.value["turn"]["id"] == self.turn, "turn ended");
            if row["kind"] == "build" && row["purpose"] == "ready" {
                // Keep the turn's rule with the wait after its draft is cleared.
                row["ready_flow"] = doc.value["turn"]["flow"].clone();
            }
            let mut next = doc.value.clone();
            Self::insert_ask(&mut next, row)?;
            if let Err(error) = doc.save(&self.bus, next).await {
                // A draft that was saved after all is sent by a later replay.
                ensure!(!perhaps_written(&error), requests::Unknown(id));
                return Err(error);
            }
        }
        let mut draft = Draft::new(kind, body).id(&id).v(v);
        if about != kit::About::default() {
            draft = draft.about(about);
        }
        let draft = match &seat {
            // The reviewer that a sign-off names has to be its envelope's seat.
            // The login stays the turn's own: by it a reader refuses the answer
            // of an account that the seat has left.
            kit::hub::Seat::Topic { name, .. } if kind == "evt.roles.signoff" => {
                let login = self.login().context("a sign-off without a login")?;
                draft
                    .from_seat(name, &self.cfg.role)
                    .binding(login.account, login.model)
            }
            _ => self.stamp(draft)?,
        };
        if kind.starts_with("req.") {
            if let Err(error) = self.current().await {
                // The saved draft goes with the seat, whose holder sends it.
                ensure!(!journaled, requests::Unknown(id));
                return Err(error);
            }
            let (bus, doc, turn) = (&self.bus, &self.doc, &self.turn);
            // Whether a turn on workers' lines runs again rests on this.
            let marked = kind == "req.forge.write" && !bound;
            if marked {
                gather::writes(bus, doc, turn, &id).await?;
            }
            let sent = requests::submit(bus, doc, draft, false).await;
            let unrouted = |error: &anyhow::Error| {
                let error = error.downcast_ref::<kit::HubError>();
                matches!(error, Some(kit::HubError::NoRoute(_)))
            };
            if marked
                && sent.as_ref().is_err_and(unrouted)
                && let Err(error) = gather::unwritten(bus, doc, turn, &id).await
            {
                tracing::warn!("turn {turn} counts as one that asked the forge: {error:#}");
            }
            sent
        } else {
            if once && self.bus.hub.fetch(&id).await?.is_some() {
                return Ok(json!({"id":id}));
            }
            if answer {
                self.answer(draft).await?;
            } else {
                self.publish(draft, to).await?;
            }
            if let Some(made) = &made {
                // The hub stores nothing under an id that another message took meanwhile.
                ensure!(made.sent(&self.bus).await?, "the Ready is not on the hub");
            }
            Ok(json!({"id":id}))
        }
    }
}
/// One turn's private listener.
pub struct Endpoint {
    listener: TcpListener,
    token: String,
}

impl Endpoint {
    /// Bind a loopback port and make the per-turn token. Refused when the OS cannot give
    /// entropy: the turn must not start with a predictable credential.
    pub async fn bind() -> std::io::Result<Endpoint> {
        let token = token().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("the turn needs OS randomness for its note send token: {e}"),
            )
        })?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        Ok(Endpoint { listener, token })
    }

    pub fn address(&self) -> String {
        self.listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Serve until `stop` changes. In-flight exchanges are finished first.
    pub async fn serve(&self, mut stop: watch::Receiver<bool>, handler: &Handler) {
        let mut in_flight: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
            FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) if in_flight.len() < handler.bus.limits().max_in_flight => {
                        in_flight.push(Box::pin(self.serve_exchange(stream, handler, stop.clone())));
                    }
                    Ok(_) => {
                        // More connections than a turn ever makes: refuse by closing.
                    }
                    Err(e) => {
                        tracing::warn!("note send endpoint: {e}");
                        break;
                    }
                },
                Some(()) = in_flight.next(), if !in_flight.is_empty() => {}
            }
        }
        while in_flight.next().await.is_some() {}
    }

    async fn serve_exchange(
        &self,
        stream: TcpStream,
        handler: &Handler,
        mut stop: watch::Receiver<bool>,
    ) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read.take(MAX_REQUEST as u64 + 1));
        let mut line = Vec::new();
        tokio::select! {
            _=stop.changed()=>return,
            result=reader.read_until(b'\n',&mut line)=>if result.is_err(){return},
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(request)
                if line.len() <= MAX_REQUEST
                    && tokens_equal(request["token"].as_str().unwrap_or_default(), &self.token) =>
            {
                match prepared::operation(&request) {
                    prepared::Operation::Prepared => handler.prepared(&request).await,
                    prepared::Operation::Relay => {
                        relay_reply(&request, handler.handle(&request).await)
                    }
                    prepared::Operation::Mixed => json!({"error":"not one operation"}),
                }
            }
            _ => json!({"error":"invalid turn request"}),
        };
        write_reply(&mut write, &mut stop, &reply).await;
    }
}

fn relay_reply(request: &Value, result: Result<Value>) -> Value {
    let error = match result {
        Ok(ok) => return json!({"ok":ok}),
        Err(error) => error,
    };
    if let Some(unknown) = error.downcast_ref::<requests::Unknown>() {
        let mut reply = json!({"error":unknown.to_string()});
        // Of an event the contract has no id to give.
        let kind = request["send"]["kind"].as_str().unwrap_or_default();
        if kind.starts_with("req.") {
            reply["unknown"] = json!(unknown.0);
        }
        return reply;
    }
    // Nothing was sent, and the turn goes on.
    if let Some(kit::HubError::NoRoute(_)) = error.downcast_ref::<kit::HubError>()
        && let Some(kind) = request["send"]["kind"].as_str()
    {
        return json!({"error":format!("no unit answers {kind} at present")});
    }
    json!({"error":refusal(&error)})
}

/// Why the bridge refused, on one line. Only its own words are given:
/// an error of the hub, or of a library, shows no detail.
fn refusal(error: &anyhow::Error) -> String {
    if error.chain().any(|e| e.is::<kit::HubError>()) {
        return "the hub did not carry out the command".into();
    }
    if let Some(no_account) = error.downcast_ref::<NoAccount>() {
        return no_account.to_string();
    }
    let own = error
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| error.downcast_ref::<&'static str>().copied());
    own.map_or_else(
        || "command refused for this turn".into(),
        |why| {
            // The client prints the decoded value as plain text.
            let escaped = redact::escape(&redact::redact(why));
            redact::cut(escaped.replace(r"\'", "'"), 1024)
        },
    )
}

/// What the log says of a message of this kind that did not go out. An error can quote the
/// message, or the hub's address with its login.
pub(super) fn unsent_detail(kind: &Value, error: &anyhow::Error) -> String {
    redact::single_line(&format!("{kind} is not sent: {error:#}"), 1024)
}

/// What the end of a turn says of a message that did not go out, on one line, as its
/// contract bounds it. Every error has a text here.
pub(super) fn unsent(error: &anyhow::Error) -> String {
    let typed = error
        .downcast_ref::<requests::Unknown>()
        .map(ToString::to_string)
        .or_else(|| error.downcast_ref::<ways::Unfit>().map(ToString::to_string));
    redact::cut(typed.unwrap_or_else(|| refusal(error)), 512)
}

async fn write_reply(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    stop: &mut watch::Receiver<bool>,
    reply: &Value,
) {
    let line = format!("{reply}\n");
    tokio::select! {
        _=stop.changed()=>{},
        _=write.write_all(line.as_bytes())=>{},
    }
}
fn tokens_equal(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    if given.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in given.iter().zip(expected) {
        diff |= a ^ b;
    }
    diff == 0
}

/// A 256-bit token from OS randomness. Without it there is no token: a turn must not
/// start with a guessable per-turn credential (hgl-ai#876 r5).
fn token() -> std::io::Result<String> {
    token_from(|bytes| {
        use std::io::Read as _;
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    })
}

/// [`token`] with its entropy source injected, so the failure path is testable.
fn token_from(
    mut entropy: impl FnMut(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    entropy(&mut bytes)?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_token_is_never_made_without_os_randomness() {
        let err = token_from(|_| Err(std::io::Error::other("entropy unavailable"))).unwrap_err();
        assert!(err.to_string().contains("entropy unavailable"), "{err}");
        // The successful path still fills all 32 bytes.
        let token = token_from(|bytes| {
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = i as u8;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.starts_with("000102"));
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use crate::replies::tests::{FIRST, LATER, STRAY, changed, ready_build, release, upsert};
    use crate::replies::{BUILDS, RUNS};
    use futures::FutureExt;
    use kit::hub::memory::MemoryHub;
    use kit::testing::player::{Player, UnitToml};
    use std::path::Path;

    crate::integration_items!("src_note_send_relay_tests.rs");

    #[test]
    fn a_role_cannot_impersonate_another_role() {
        for (kind, expected) in [
            ("req.rules.set", 1),
            ("req.scheduler.trigger", 1),
            ("req.bridge.run", 1),
            ("req.builder.again", 2),
            ("req.tester.again", 1),
            ("req.coordinator.again", 1),
        ] {
            assert_eq!(version("controller", kind), Some(expected), "{kind}");
            assert!(version("architect", kind).is_none());
        }
        for kind in [
            "req.bridge.override",
            "req.bridge.bind",
            "evt.roles.receipt",
            "note.said",
            "evt.roles.ready",
        ] {
            assert!(version("controller", kind).is_none());
        }
        assert_eq!(version("architect", "evt.roles.signoff"), Some(2));
        assert_eq!(version("designer", "evt.roles.signoff"), None);
        assert_eq!(version("triage", "evt.roles.escaped"), Some(1));
        for role in [
            "implementor",
            "reviewer",
            "debugger",
            "test-writer",
            "pin-updater",
            "controller",
            "architect",
            "designer",
        ] {
            assert_eq!(version(role, "req.forge.find"), Some(2), "{role}");
            assert_eq!(version(role, "req.forge.write"), Some(1), "{role}");
        }
        for role in ["triage", deputy::ROLE] {
            assert_eq!(version(role, "req.forge.find"), Some(2), "{role}");
        }
        assert_eq!(version("triage", "req.forge.write"), Some(3));
    }

    /// The names, without their version, of the contracts that start with one of `starts`.
    fn contract_names(starts: &[&str]) -> std::collections::BTreeSet<String> {
        let units = std::fs::read_dir("../../contracts").unwrap();
        let dirs = units.map(|unit| unit.unwrap().path());
        let mut names = std::collections::BTreeSet::new();
        for dir in dirs.filter(|path| path.is_dir()) {
            for file in std::fs::read_dir(dir).unwrap() {
                let file = file.unwrap().file_name().into_string().unwrap();
                if let Some(id) = file.strip_suffix(".schema.json")
                    && starts.iter().any(|start| id.starts_with(start))
                {
                    names.insert(id.rsplit_once(".v").unwrap().0.to_owned());
                }
            }
        }
        names
    }

    /// Every kind that a contract has. A new one is refused to the deputy until it is here.
    #[test]
    fn the_deputy_sends_its_own_kinds_and_another_control_seat_those_it_had() {
        let kinds = contract_names(&["evt.", "req.", "note."]);
        let sends = |role: &str| -> Vec<(&str, u32)> {
            kinds
                .iter()
                .filter_map(|kind| Some((kind.as_str(), version(role, kind)?)))
                .collect()
        };
        assert_eq!(
            sends(deputy::ROLE),
            [
                ("evt.roles.proposed", 1),
                ("evt.roles.question", 1),
                ("evt.roles.run", 2),
                ("req.builder.log", 1),
                ("req.forge.find", 2),
                ("req.owner.find", 1),
                ("req.tester.log", 1),
            ]
        );
        assert_eq!(
            sends("designer"),
            [
                ("evt.roles.asked", 1),
                ("evt.roles.blocked", 1),
                ("evt.roles.done", 2),
                ("evt.roles.question", 1),
                ("evt.roles.run", 2),
                ("req.builder.log", 1),
                ("req.builder.run", 2),
                ("req.forge.find", 2),
                ("req.forge.write", 1),
                ("req.tester.log", 1),
                ("req.tester.run", 1),
            ]
        );
    }

    /// Every document that a contract has, by its own name or as the start of one.
    #[test]
    fn the_deputy_reads_more_documents_than_another_control_seat() {
        let documents = contract_names(&["doc."]);
        let reads = |role: &str| -> Vec<&str> {
            documents
                .iter()
                .filter(|name| public(role, name) || public(role, &format!("{name}.x")))
                .map(String::as_str)
                .collect()
        };
        let every_role = reads("designer");
        assert!(!every_role.is_empty());
        for name in &every_role {
            let shared = name.starts_with("doc.state.")
                || matches!(
                    *name,
                    "doc.owner.thread"
                        | "doc.builder.build"
                        | "doc.tester.run"
                        | "doc.forge.branch"
                );
            assert!(shared, "{name}");
        }
        assert_eq!(reads("controller"), every_role);
        let deputy = reads(deputy::ROLE);
        assert!(every_role.iter().all(|name| deputy.contains(name)));
        let more: Vec<_> = deputy
            .into_iter()
            .filter(|name| !every_role.contains(name))
            .collect();
        assert_eq!(
            more,
            [
                "doc.coordinator.accounts",
                "doc.coordinator.blocked",
                "doc.coordinator.triage",
                "doc.coordinator.waiting",
                "doc.deploy.host",
                "doc.lander.queue",
                "doc.notifier.wakes",
                "doc.usage.account",
                "doc.usage.seat",
            ]
        );
        for name in [RULES, "doc.rules.archive.r1", "doc.forge.branch.demo.12"] {
            assert!(public("designer", name), "{name}");
            assert!(public("implementor", name), "{name}");
            assert!(public(deputy::ROLE, name), "{name}");
        }
        // Private and other forge records stay unreadable through the relay.
        for name in [
            "doc.forge.",
            "doc.forge.binding.0123456789ab",
            "doc.forge.risk.demo.12",
            "doc.forge.owner-review.demo.12",
            "doc.forge.thread.demo.12",
        ] {
            assert!(!public("implementor", name), "{name}");
            assert!(!public(deputy::ROLE, name), "{name}");
        }
        // The records of these units that no contract has, and what lies above them all.
        for name in [
            "doc.usage.",
            "doc.usage.rewrite.r1",
            "doc.usage.label.0123456789ab",
            "doc.usage.task.demo.12",
            "doc.lander.",
            "doc.lander.dispatch.demo",
            "doc.lander.spent.demo.r1",
            "doc.lander.override.r1",
            "doc.deploy.",
            "doc.deploy.set",
            "doc.deploy.override.r1",
            "doc.notifier.",
            "doc.notifier.item.e1",
            "doc.notifier.wake.n1",
            "doc.notifier.wakes.x",
            "doc.coordinator.",
            "doc.coordinator.accounts.x",
            "doc.coordinator.blocked",
            "doc.coordinator.triage",
            "doc.coordinator.waiting",
            "doc.coordinator.task.demo.12",
            "doc.coordinator.override.r1",
        ] {
            assert!(!public(deputy::ROLE, name), "{name}");
        }
    }

    fn relay(role: &str) -> (Player, Handler) {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let cfg = SeatConfig {
            name: "desk".into(),
            role: role.into(),
            binding: json!({"family":"gpt","model":"local-model"}),
            text: String::new(),
        };
        let turn = "20261219T120000Z-host-a-desk-1";
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: "doc.bridge.seat.control.desk".into(),
            revision: None,
            lease: None,
            writing: None,
            value: json!({"seat":cfg.seat(),"serving":kit::testing::player::PLAYED_HOST,"turn":{"id":turn,"end_id":"end","notes":["one"],"started_at":"20261219T120000Z"}}),
        }));
        let handler = Handler::new(
            bus,
            cfg,
            doc.clone(),
            (turn.into(), turn.into()),
            Arc::new(Mutex::new(None)),
        );
        (p, handler)
    }

    #[tokio::test(start_paused = true)]
    async fn the_relay_reads_forge_branch_document_and_refuses_private_forge_documents() {
        let (p, handler) = relay("implementor");
        let unit = kit::testing::player::UnitToml::load(std::path::Path::new("unit.toml")).unwrap();
        p.limit_reads(&unit);

        let missing = handler
            .handle(&json!({"token":"0","read":{"doc":"doc.forge.branch.demo.12"}}))
            .await
            .unwrap();
        assert_eq!(missing, json!({"missing":true}));

        let forge = p.connect("forge");
        let branch = json!({"repo":"demo","issue":12,"branch":"v3/q12-task","pr":40,"life":0});
        let rev = forge
            .doc_create("doc.forge.branch.demo.12", branch.clone())
            .await
            .unwrap();
        let found = handler
            .handle(&json!({"token":"0","read":{"doc":"doc.forge.branch.demo.12"}}))
            .await
            .unwrap();
        assert_eq!(found, json!({"revision":rev.0,"value":branch}));

        for private in [
            "doc.forge.binding.0123456789ab",
            "doc.forge.risk.demo.12",
            "doc.forge.owner-review.demo.12",
            "doc.forge.thread.demo.12",
        ] {
            let err = handler
                .handle(&json!({"token":"0","read":{"doc":private}}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("is private"), "{private}: {err}");
        }
    }

    const BOUND_TURN: &str = "20261219T120000Z-one-debug-demo-12-0";

    /// A debug worker's handler, its seat document on the hub with [`BOUND_TURN`].
    async fn bound_relay() -> (Player, Handler) {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let host = kit::testing::player::PLAYED_HOST;
        let name = "worker.debug.demo.12";
        let cfg = SeatConfig {
            name: name.into(),
            role: "debugger".into(),
            binding: json!({"number":1,"host":host,"family":"gpt","model":"model-a"}),
            text: String::new(),
        };
        let key = seat::document(name);
        let value = json!({"seat":cfg.seat(),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":host}],
            "turn":{"id":BOUND_TURN,"end_id":"t1-end","notes":["one"],"binding":1,
                "started_at":"20261219T120000Z"}});
        bus.hub.doc_create(&key, value).await.unwrap();
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: key,
            revision: None,
            lease: None,
            writing: None,
            value: Value::Null,
        }));
        let handler = Handler::new(
            bus,
            cfg,
            doc,
            (BOUND_TURN.into(), BOUND_TURN.into()),
            Arc::new(Mutex::new(None)),
        );
        (p, handler)
    }

    /// Save the preparation of [`bound_relay`]'s turn, and confirm it.
    async fn prepare(handler: &Handler) {
        let key = seat::document("worker.debug.demo.12");
        let hub = &handler.bus.hub;
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut next = live.value;
        next["turn"]["prepared"] = json!({});
        hub.doc_update(&key, next, live.revision).await.unwrap();
        handler.confirmed.store(true, Ordering::Release);
    }

    async fn ready_relay() -> (Player, Handler, Draft) {
        let (p, mut handler) = bound_relay().await;
        handler.cfg.name = "worker.impl.demo.12".into();
        handler.cfg.role = "implementor".into();
        handler.cfg.binding["account"] = json!("login");
        handler.cfg.binding["runtime"] = json!("codex");
        handler.turn = "20261219T120000Z-one-impl-demo-12-1".into();
        handler.job = handler.turn.clone();
        handler.confirmed.store(true, Ordering::Release);
        let mut turn = bound_job(&handler.cfg, &handler.turn, "20261219T120000Z").turn;
        // The earlier model turn proved the binding. The release pass is read-only.
        turn["prepared"] = json!({"writes":false,"session":"none"});
        turn["start"]["family"] = Value::Null;
        for field in ["model", "account", "runtime"] {
            turn["start"].as_object_mut().unwrap().remove(field);
        }
        turn["start"]["start_head"] = json!("a".repeat(40));
        let mut binding = handler.cfg.binding.clone();
        binding["proven"] = json!(true);
        let value = json!({"seat":handler.cfg.seat(),"repo":"demo","issue":12,
            "bindings":[binding],"turn":turn});
        let key = seat::document(&handler.cfg.name);
        handler.bus.hub.doc_create(&key, value).await.unwrap();
        handler.doc.lock().await.name = key;
        let about = kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(40),
            head: Some("a".repeat(40)),
            ..Default::default()
        };
        let ready = Draft::new("evt.roles.ready", json!({"text":"Release passed"}))
            .id("ready")
            .about(about);
        let ready = handler.stamp(ready).unwrap();
        (p, handler, ready)
    }

    #[tokio::test(start_paused = true)]
    async fn ready_must_repeat_the_saved_rule_even_after_the_rules_change() {
        let (p, handler, _) = ready_relay().await;
        let mut message = json!({"kind":"evt.roles.ready","body":{"text":"Release passed"},
            "about":{"repo":"demo","issue":12,"pr":40,"head":"a".repeat(40)}});
        let rule = json!({"id":"first","rev":17,"needs":["tested-alone"]});
        message["body"]["rule"] = rule.clone();
        let error = handler.send(&message).await.unwrap_err();
        assert!(error.to_string().contains("Omit Ready.rule"));
        assert!(p.hub.stored().is_empty());
        {
            let mut doc = handler.bus.record(&handler.doc).await.unwrap();
            let mut next = doc.value.clone();
            next["turn"]["flow"] = rule.clone();
            doc.save(&handler.bus, next).await.unwrap();
        }
        p.hub
            .connect("rules")
            .doc_create(RULES, json!({"flow":[]}))
            .await
            .unwrap();
        for wrong in [
            json!({"id":"other","rev":17,"needs":["tested-alone"]}),
            json!({"id":"first","rev":18,"needs":["tested-alone"]}),
            json!({"id":"first","rev":17,"needs":[]}),
            Value::Null,
        ] {
            message["body"]["rule"] = wrong;
            let error = handler.send(&message).await.unwrap_err();
            assert!(error.to_string().contains("Copy this turn's flow"));
        }
        message["body"].as_object_mut().unwrap().remove("rule");
        let error = handler.send(&message).await.unwrap_err();
        assert!(error.to_string().contains("Copy this turn's flow"));
        assert!(p.hub.stored().is_empty());
        message["body"]["rule"] = rule.clone();
        handler.send(&message).await.unwrap();
        assert_eq!(p.hub.stored().len(), 1);
        let event = p.hub.stored()[0].decode().unwrap();
        assert_eq!(event.body["rule"], rule);
    }

    fn deferred_ready() -> Value {
        let head = "a".repeat(40);
        json!({"kind":"req.builder.run","about":{"repo":"demo","issue":12,"head":head},
            "body":{"id":"20261219-085000-4c2a19","repo":"demo","issue":12,
                "head":head,"purpose":"ready","unit":"demo","test":{"release":true}}})
    }

    async fn assert_ready_wait(handler: &Handler, request: &Message) {
        let doc = handler.bus.record(&handler.doc).await.unwrap();
        let asks = bindings::list(&doc.value, "asks");
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0]["id"], request.env.id);
        assert_eq!(asks[0]["ref"], request.body["id"]);
        assert_eq!(asks[0]["head"], request.body["head"]);
        assert_eq!(asks[0]["expected"], "release");
        assert_eq!(asks[0].get("ready_flow"), Some(&doc.value["turn"]["flow"]));
        assert!(asks[0].get("request").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_recorded_ready_needs_no_resend_after_a_lost_reply() {
        recorded_ready_after_timeout(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_cleanup_does_not_undo_ready_acceptance() {
        recorded_ready_after_timeout(false, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_created_during_retry_proves_acceptance_after_two_lost_replies() {
        recorded_ready_after_timeout(true, false).await;
    }

    async fn recorded_ready_after_timeout(retry: bool, cut_cleanup: bool) {
        let (p, handler, _) = ready_relay().await;
        if cut_cleanup {
            let mut doc = handler.bus.record(&handler.doc).await.unwrap();
            let mut next = doc.value.clone();
            next["turn"]["flow"] = json!({"id":"demo","rev":17,"needs":["tested-alone"]});
            doc.save(&handler.bus, next).await.unwrap();
        }
        let ask = deferred_ready();
        let send = handler.send_result(&ask, None);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        let request = p.hub.stored()[0].decode().unwrap();
        if retry {
            p.clock.advance(chrono::Duration::seconds(61));
            assert!(futures::poll!(&mut send).is_pending());
        }
        let mut build: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.build.v2.examples/ok/v2-protocol-summary.json"
        ))
        .unwrap();
        for key in ["id", "repo", "head", "purpose", "unit"] {
            build[key] = request.body[key].clone();
        }
        build.as_object_mut().unwrap().remove("notify");
        build["notify_parts"] = handler.cfg.seat();
        build["asked"]["request"] = request.to_json();
        handler.bus.check("doc.builder.build.v2", &build).unwrap();
        let key = format!("doc.builder.build.{}", build["id"].as_str().unwrap());
        p.connect(&p.identity("builder"))
            .doc_create(&key, build)
            .await
            .unwrap();
        let seat = handler.doc.lock().await.value.clone();
        let mut other = seat["asks"][0].clone();
        other["id"] = json!("another-request");
        assert!(
            !replies::ready_recorded(&handler.bus, &seat, &other)
                .await
                .unwrap()
        );
        other = seat["asks"][0].clone();
        other["request"]["body"]["head"] = json!("b".repeat(40));
        assert!(
            !replies::ready_recorded(&handler.bus, &seat, &other)
                .await
                .unwrap()
        );
        let key = seat::document(&handler.cfg.name);
        if cut_cleanup {
            p.hub.cut(&key, 0);
        }
        p.clock.advance(chrono::Duration::seconds(61));
        send.now_or_never().expect("unexpected retry").unwrap();
        if cut_cleanup {
            let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
            assert!(live.value["asks"][0]["request"].is_object());
            let replay = requests::replay(
                &handler.bus,
                &handler.doc,
                &handler.cfg.name,
                &request.env.id,
                None,
            );
            assert!(replay.await.unwrap().is_none());
        }
        assert_eq!(p.hub.sent_calls().len(), if retry { 2 } else { 1 });
        assert_ready_wait(&handler, &request).await;
    }

    #[tokio::test(start_paused = true)]
    async fn two_unconfirmed_ready_sends_cannot_end_the_turn_cleanly() {
        let (p, handler, _) = ready_relay().await;
        let ask = deferred_ready();
        let send = handler.send_result(&ask, None);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        let request = p.hub.stored()[0].decode().unwrap();
        p.clock.advance(chrono::Duration::seconds(61));
        assert!(futures::poll!(&mut send).is_pending());
        p.clock.advance(chrono::Duration::seconds(61));
        let error = send
            .now_or_never()
            .expect("unexpected third send")
            .unwrap_err();
        let unknown = error.downcast_ref::<requests::Unknown>().unwrap();
        assert_eq!(unknown.0, request.env.id);
        let doc = handler.bus.record(&handler.doc).await.unwrap();
        assert_eq!(doc.value["asks"][0]["request"]["body"], request.body);
        assert_eq!(p.hub.sent_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_lost_before_delivery_reuses_the_saved_request() {
        let (p, handler, _) = ready_relay().await;
        let ask = deferred_ready();
        let key = seat::document(&handler.cfg.name);
        let saved = p.hub.gate(&format!("wrote:{key}"));
        tokio::select! {
            sent = handler.send_result(&ask, None) => panic!("missed draft: {sent:?}"),
            () = saved.reached() => {}
        }
        saved.open();
        assert!(p.hub.sent_calls().is_empty());
        let doc = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        let row = &doc.value["asks"][0];
        let id = row["id"].as_str().unwrap();
        let builder = p.connect(&p.identity("builder"));
        let mut inbox = builder.requests("builder").await.unwrap();
        let accept = async {
            let request = inbox.next().await.unwrap().unwrap().message.unwrap();
            assert_eq!(request.env.id, id);
            assert_eq!(request.body, row["request"]["body"]);
            let reply = json!({"id":id,"state":"accepted","value":{"id":request.body["id"]}});
            builder.answer(&request, reply).await.unwrap();
            request
        };
        let replay = requests::replay(&handler.bus, &handler.doc, &handler.cfg.name, id, None);
        tokio::pin!(replay);
        assert!(futures::poll!(&mut replay).is_pending());
        let request = accept.await;
        assert_eq!(replay.await.unwrap().unwrap()["state"], "accepted");
        assert_ready_wait(&handler, &request).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_first_ready_answers_the_retry_with_one_build_request() {
        let (p, handler, _) = ready_relay().await;
        let builder = p.connect(&p.identity("builder"));
        let mut inbox = builder.requests("builder").await.unwrap();
        let ask = deferred_ready();
        let send = handler.send_result(&ask, None);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        let first = inbox.next().await.unwrap().unwrap();
        let request = first.message.as_ref().unwrap();
        p.clock.advance(chrono::Duration::seconds(61));
        assert!(futures::poll!(&mut send).is_pending());
        let calls = p.hub.sent_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(p.hub.stored().len(), 1);
        let reply =
            json!({"id":request.env.id,"state":"accepted","value":{"id":request.body["id"]}});
        builder.answer(request, reply).await.unwrap();
        send.await.unwrap();
        assert_ready_wait(&handler, request).await;
    }

    fn successor(p: &Player, handler: &Handler) -> Bus {
        Bus {
            hub: p.connect("bridge.second"),
            bound: Default::default(),
            ..handler.bus.clone()
        }
    }

    async fn bind_over_ready(bus: &Bus, handler: &Handler) -> Result<()> {
        let mut doc = Record::unknown(&handler.cfg.name);
        seat::read(bus, &mut doc).await?;
        let request = json!({"worker":handler.cfg.seat(),"number":2,"host":"second",
            "account":"other","model":"model-a","step":"move","over":true});
        let now = bus.hub.clock().now();
        let bindings::Bind::Write(next) =
            bindings::bind(Some(&doc.value), &request, "move", "second", true, now)?
        else {
            panic!("expected a new binding");
        };
        assert!(bound::save_binding(bus, &mut doc, next).await?);
        assert_ne!(doc.value["bindings"][0]["void"], true);
        assert_eq!(doc.value["bindings"][1]["over"], handler.turn);
        assert_eq!(bindings::list(&doc.value, "turns").len(), 1);
        assert_eq!(doc.value["turns"][0]["body"]["outcome"], "displaced");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_displaced_turn_cannot_first_publish_ready_after_its_last_seat_read() {
        let (p, handler, ready) = ready_relay().await;
        let read = p.hub.gate("get:doc.bridge.seat.worker.impl.demo.12");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed seat read: {result:?}"),
            () = read.reached() => {}
        }
        let bus = successor(&p, &handler);
        bind_over_ready(&bus, &handler).await.unwrap();
        read.open();
        assert!(send.await.is_err());
        assert!(p.hub.stored().is_empty());
    }

    async fn publish_turn_start(handler: &Handler) {
        let key = seat::document(&handler.cfg.name);
        let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        completion::publish_start(&handler.bus, &live.value["turn"])
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_in_transit_loses_its_place_even_with_a_stalled_volume() {
        stalled_takeover(false).await;
        stalled_takeover(true).await;
    }

    async fn stalled_takeover(by_override: bool) {
        let (p, handler, mut ready) = ready_relay().await;
        let key = seat::document(&handler.cfg.name);
        let hub = &handler.bus.hub;
        let mut live = hub.doc_get(&key).await.unwrap().unwrap();
        let turn = &mut live.value["turn"];
        if by_override {
            turn["notes"] = json!([]);
            turn["start"]["notes"] = json!([]);
            turn["override"] = json!("operator");
            turn["start"]["override"] = json!("operator");
            ready.body["override"] = json!("operator");
        } else {
            turn["notice"] = json!({"note":"one","kind":"note.test","sender":"tester.one",
                "seat":handler.cfg.seat(),"task":{"repo":"demo","issue":12},"state":"taken"});
            turn["matched"]["one"] = json!({"id":"release","kind":"test"});
        }
        let saved = hub.doc_update(&key, live.value, live.revision).await;
        saved.unwrap();
        publish_turn_start(&handler).await;
        // A refusal of an earlier Ready reached the coordinator after
        // this start. Its controller note is still waiting for delivery.
        let decision = Draft::new(
            "evt.coordinator.decision",
            json!({"trigger":1,"rule":"ready-refused","action":"escalate","to":"controller",
                "reason":"Ready refused","candidates":[],"state":"applied"}),
        )
        .v(2)
        .about(ready.about.clone().unwrap());
        let coordinator = p.connect("coordinator");
        let tail = coordinator.publish(decision).await.unwrap().place.seq;
        let bus = successor(&p, &handler);
        let publish = p.hub.gate("publish:evt.roles.ready");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        host::tests::with_stalled_volume(&bus, async {
            tokio::select! {
                result = &mut send => panic!("missed publication: {result:?}"),
                () = publish.reached() => {}
            }
            bind_over_ready(&bus, &handler).await.unwrap();
        })
        .await;
        let events = p.hub.stored();
        // Only the fence follows the decision. In particular there is
        // no later start to retire the pending escalation.
        assert_eq!(events.len(), if by_override { 3 } else { 4 });
        let fence = events.last().unwrap().decode().unwrap();
        assert_eq!(fence.place.seq, tail + 1);
        assert_eq!(fence.env.sender, "bridge.second");
        assert_eq!(fence.env.kind, "evt.bridge.fence");
        assert_eq!(fence.body, json!({"turn":handler.turn,"tail":tail}));
        publish.open();
        assert!(send.await.is_err());
        assert!(handler.bus.hub.fetch("ready").await.unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn ready_can_win_the_reserved_place_while_takeover_is_publishing() {
        let (p, handler, ready) = ready_relay().await;
        publish_turn_start(&handler).await;
        let bus = successor(&p, &handler);
        let publish = p.hub.gate("publish:evt.roles.ready");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed publication: {result:?}"),
            () = publish.reached() => {}
        }
        let fence = p.hub.gate("publish:evt.bridge.fence");
        let takeover = bind_over_ready(&bus, &handler);
        tokio::pin!(takeover);
        tokio::select! {
            result = &mut takeover => panic!("missed takeover: {result:?}"),
            () = fence.reached() => {}
        }
        publish.open();
        send.await.unwrap();
        fence.open();
        takeover.await.unwrap();
        let events = p.hub.stored();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].subject, "evt.roles.ready");
    }

    #[tokio::test(start_paused = true)]
    async fn a_current_turn_retries_ready_when_another_event_takes_its_place() {
        let (p, handler, ready) = ready_relay().await;
        let publish = p.hub.gate("publish:evt.roles.ready");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed publication: {result:?}"),
            () = publish.reached() => {}
        }
        publish_turn_start(&handler).await;
        publish.open();
        send.await.unwrap();
        let event = handler.bus.hub.fetch("ready").await.unwrap().unwrap();
        assert_eq!(event.place.seq, 2);
        assert_eq!(p.hub.stored().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiver_revoked_between_reservations_stops_the_retry() {
        let (p, handler, mut ready) = ready_relay().await;
        let writer = p.hub.connect("rules");
        let now = handler.bus.hub.clock().now();
        let grant = json!({"repo":"demo","issue":12,"head":"a".repeat(40),
            "proof":"tested-alone","until":utc_stamp(now + chrono::Duration::minutes(1)),
            "set":{"by":"operator","reason":"runner offline","rev":1,"at":utc_stamp(now)}});
        let at = writer
            .doc_create(RULES, json!({"waivers":{"restore":grant}}))
            .await
            .unwrap();
        {
            let mut doc = handler.bus.record(&handler.doc).await.unwrap();
            let mut next = doc.value.clone();
            let turn = &mut next["turn"];
            turn["notes"] = json!([]);
            turn["start"]["notes"] = json!([]);
            turn["override"] = json!("waiver-1");
            turn["start"]["override"] = json!("waiver-1");
            turn["waived"] = json!({"request":"waiver-1","waiver":"restore","grant":grant});
            doc.save(&handler.bus, next).await.unwrap();
        }
        ready.body["override"] = json!("waiver-1");
        let publish = p.hub.gate("publish:evt.roles.ready");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed first attempt: {result:?}"),
            () = publish.reached() => {}
        }
        let host = handler.bus.host().unwrap();
        let body = json!({"host":host,"trees":[],"work_root_free_gb":1});
        handler
            .bus
            .hub
            .publish(Draft::new("evt.bridge.host", body))
            .await
            .unwrap();
        writer.doc_update(RULES, json!({}), at).await.unwrap();
        publish.open();
        assert!(
            send.await
                .unwrap_err()
                .to_string()
                .contains("no longer in force")
        );
        assert_eq!(p.hub.stored().len(), 1);
    }

    /// Write a record as the unit that has it.
    async fn put_work(p: &Player, of: &str, record: &Value) {
        let unit = if of == RUNS { "tester" } else { "builder" };
        upsert(&*p.connect(&p.identity(unit)), of, record).await;
    }

    /// A [`ready_relay`] whose Ready names a pass that counts.
    async fn tested_relay() -> (Player, Handler, Draft) {
        let (p, handler, mut ready) = ready_relay().await;
        put_work(&p, BUILDS, &ready_build()).await;
        put_work(&p, RUNS, &release(LATER)).await;
        ready.body["tested"] = json!({"run":LATER,"build":FIRST});
        ready.about.as_mut().unwrap().head = Some("1".repeat(40));
        (p, handler, ready)
    }

    /// `run` as an attempt that gave no result.
    fn without_result(run: &Value) -> Value {
        changed(run, |r| {
            r["status"] = json!("not-run");
            r["steps"] = json!([]);
            r.as_object_mut().unwrap().remove("tests");
        })
    }

    /// What can take the pass of [`tested_relay`] back, and the work that the refusal names.
    fn taken_back() -> [(&'static str, Value, &'static str); 3] {
        let fresh = json!({"by":STRAY,"override":"override-1"});
        let fence = changed(&without_result(&release(STRAY)), |r| {
            r["ready_rebuild"] = json!(true);
        });
        let run = changed(&release(LATER), |r| r["replaced"] = fresh.clone());
        let build = changed(&ready_build(), |b| b["replaced"] = fresh);
        [
            (RUNS, run, LATER),
            (BUILDS, build, FIRST),
            (RUNS, fence, LATER),
        ]
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_replaced_after_the_reservation_makes_no_ready() {
        for (of, record, named) in taken_back() {
            let (p, handler, ready) = tested_relay().await;
            let key = seat::document(&handler.cfg.name);
            let reserved = p.hub.gate(&format!("wrote:{key}"));
            let send = handler.publish(ready, None);
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => panic!("missed the reservation: {result:?}"),
                () = reserved.reached() => {}
            }
            put_work(&p, of, &record).await;
            reserved.open();
            let error = send.await.unwrap_err().to_string();
            assert!(error.contains("no longer counts"), "{error}");
            assert!(error.contains(named), "{error}");
            assert!(p.hub.stored().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_replaced_between_reservations_stops_the_retry() {
        // With the index that a serving bridge keeps, and without.
        for followed in [false, true] {
            for (of, record, _) in taken_back() {
                let (p, handler, ready) = tested_relay().await;
                let _index = followed.then(|| replies::follow(&handler.bus));
                let publish = p.hub.gate("publish:evt.roles.ready");
                let send = handler.publish(ready, None);
                tokio::pin!(send);
                tokio::select! {
                    result = &mut send => panic!("missed first attempt: {result:?}"),
                    () = publish.reached() => {}
                }
                publish_turn_start(&handler).await;
                put_work(&p, of, &record).await;
                publish.open();
                let error = send.await.unwrap_err().to_string();
                assert!(error.contains("no longer counts"), "{error}");
                assert_eq!(p.hub.stored().len(), 1);
            }
        }
    }

    /// The pass is a reused one. A retry of it, or of its source, is fenced once the check
    /// has looked at the retries of both.
    #[tokio::test(start_paused = true)]
    async fn a_fence_written_during_the_check_makes_no_ready() {
        const RETRY: &str = "20261217-030000-dddddd";
        for case in 0..8 {
            let [followed, known, of_source] = [1, 2, 4].map(|bit| case & bit != 0);
            let (p, handler, ready) = tested_relay().await;
            let source = changed(&release(STRAY), |r| {
                r["asked"]["event"]["ask"] = json!("other");
            });
            let pass = changed(&release(LATER), |r| {
                r["reused"] = json!({"from":STRAY,"host":"tester-a","how":"pass"});
            });
            let of = if of_source { &source } else { &release(LATER) };
            let mut retry = changed(&without_result(of), |r| r["id"] = json!(RETRY));
            put_work(&p, RUNS, &source).await;
            put_work(&p, RUNS, &pass).await;
            if known {
                put_work(&p, RUNS, &retry).await;
            }
            let _index = followed.then(|| replies::follow(&handler.bus));
            // The build is read after the retries.
            let read = p.hub.gate(&format!("get:{BUILDS}{FIRST}"));
            let send = handler.publish(ready, None);
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => panic!("missed the build's read: {result:?}"),
                () = read.reached() => {}
            }
            retry["ready_rebuild"] = json!(true);
            put_work(&p, RUNS, &retry).await;
            read.open();
            let sent = send.await;
            let case = format!("followed {followed}, known {known}, of the source {of_source}");
            let error = sent.expect_err(&case).to_string();
            assert!(error.contains("its build is made again"), "{case}: {error}");
            assert!(p.hub.stored().is_empty(), "{case}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_waits_for_the_index_and_goes_out_with_a_pass_that_counts() {
        let (p, handler, ready) = tested_relay().await;
        let _index = replies::follow(&handler.bus);
        // Only a list shows that no run is missing after a write of another key.
        let tester = p.connect(&p.identity("tester"));
        let other = tester.doc_create("doc.tester.control.other", json!({}));
        other.await.unwrap();
        let publish = p.hub.gate("publish:evt.roles.ready");
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed first attempt: {result:?}"),
            () = publish.reached() => {}
        }
        publish_turn_start(&handler).await;
        publish.open();
        send.await.unwrap();
        let event = handler.bus.hub.fetch("ready").await.unwrap().unwrap();
        assert_eq!(event.body["tested"], json!({"run":LATER,"build":FIRST}));
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_needs_the_records_of_the_pass_that_it_names() {
        let (p, handler, mut ready) = tested_relay().await;
        for (run, build, why) in [
            (STRAY, FIRST, "no valid record"),
            (LATER, STRAY, "is not of build"),
        ] {
            ready.body["tested"] = json!({"run":run,"build":build});
            let error = handler.publish(ready.clone(), None).await.unwrap_err();
            assert!(error.to_string().contains(why), "{error}");
        }
        // The pass of another run was reused, and a `fresh` took that one's place.
        let source = changed(&release(STRAY), |r| {
            r["asked"]["event"]["ask"] = json!("other");
            r["replaced"] = json!({"by":FIRST,"override":"override-1"});
        });
        let reused = json!({"from":STRAY,"host":"tester-a","how":"pass"});
        put_work(&p, RUNS, &source).await;
        put_work(
            &p,
            RUNS,
            &changed(&release(LATER), |r| r["reused"] = reused),
        )
        .await;
        ready.body["tested"] = json!({"run":LATER,"build":FIRST});
        let error = handler.publish(ready, None).await.unwrap_err();
        assert!(error.to_string().contains("no longer counts"), "{error}");
        assert!(p.hub.stored().is_empty());
    }

    /// The records are all in force, and the run is no pass that makes this Ready.
    #[tokio::test(start_paused = true)]
    async fn a_ready_needs_a_release_pass_of_its_own_head() {
        let (p, handler, ready) = tested_relay().await;
        let mut other = ready.clone();
        other.about.as_mut().unwrap().head = Some("a".repeat(40));
        let error = handler.publish(other.clone(), None).await.unwrap_err();
        let of = format!(
            "is of {}, and the Ready is of {}",
            "1".repeat(40),
            "a".repeat(40)
        );
        assert!(error.to_string().contains(&of), "{error}");
        other.about.as_mut().unwrap().head = None;
        let error = handler.publish(other, None).await.unwrap_err();
        assert!(error.to_string().contains("names no head"), "{error}");
        type Case = (&'static str, fn(&mut Value), &'static str);
        let cases: [Case; 8] = [
            (RUNS, |r| r["status"] = json!("fail"), "its status is fail"),
            (
                RUNS,
                |r| r["tests"]["failed"] = json!(1),
                "1 passed, 1 failed",
            ),
            (
                RUNS,
                |r| r["steps"][0]["status"] = json!("fail"),
                "0 failed, 0 skipped; steps that did not pass: unit",
            ),
            (
                BUILDS,
                |b| b["status"] = json!("fail"),
                "build 20261217-000000-aaaaaa did not pass: its status is fail",
            ),
            (
                BUILDS,
                |b| {
                    b["purpose"] = json!("iterate");
                    b["asked"]["request"]["body"]["purpose"] = json!("iterate");
                    for of in ["/test", "/asked/request/body/test"] {
                        *b.pointer_mut(of).unwrap() = json!({"steps":["unit"]});
                    }
                },
                "build 20261217-000000-aaaaaa is not a Ready build",
            ),
            (
                BUILDS,
                |b| {
                    b["unit"] = json!("other");
                    b["asked"]["request"]["body"]["unit"] = json!("other");
                },
                "is not the one that build 20261217-000000-aaaaaa was to have",
            ),
            (
                RUNS,
                |r| {
                    // The release tests of another build, which no seat asked for.
                    r["purpose"] = json!("artifact");
                    r.as_object_mut().unwrap().remove("notify");
                    let event = r["asked"]["event"].as_object_mut().unwrap();
                    event.insert("purpose".into(), json!("artifact"));
                    event.retain(|key, _| !matches!(key.as_str(), "notify" | "ask"));
                },
                "not the release run of a Ready build",
            ),
            (
                BUILDS,
                |b| {
                    b["head"] = json!("2".repeat(40));
                    b["asked"]["request"]["body"]["head"] = b["head"].clone();
                },
                "build 20261217-000000-aaaaaa is of 2222",
            ),
        ];
        for (of, change, why) in cases {
            let whole = if of == RUNS {
                release(LATER)
            } else {
                ready_build()
            };
            put_work(&p, of, &changed(&whole, change)).await;
            let error = handler.publish(ready.clone(), None).await.unwrap_err();
            assert!(error.to_string().contains(why), "{why}: {error}");
            put_work(&p, of, &whole).await;
        }
        assert!(p.hub.stored().is_empty());
        handler.publish(ready, None).await.unwrap();
    }

    /// A second finished attempt that arrives before the Ready goes out, with the index
    /// that a serving bridge keeps, and without.
    #[tokio::test(start_paused = true)]
    async fn a_ready_beside_a_second_result_is_refused() {
        for followed in [false, true] {
            // A second result of its own, and a second reference to the same one.
            for (status, reused) in [("pass", false), ("fail", false), ("pass", true)] {
                let (p, handler, ready) = tested_relay().await;
                let _index = followed.then(|| replies::follow(&handler.bus));
                let key = seat::document(&handler.cfg.name);
                let reserved = p.hub.gate(&format!("wrote:{key}"));
                let send = handler.publish(ready, None);
                tokio::pin!(send);
                tokio::select! {
                    result = &mut send => panic!("missed the reservation: {result:?}"),
                    () = reserved.reached() => {}
                }
                let second = changed(&release(STRAY), |r| {
                    r["status"] = json!(status);
                    if reused {
                        r["reused"] = json!({"from":LATER,"host":"tester-a","how":"pass"});
                    }
                });
                put_work(&p, RUNS, &second).await;
                reserved.open();
                let case = format!("followed {followed}, {status}, reused {reused}");
                let sent = send.await;
                if reused {
                    sent.expect(&case);
                    continue;
                }
                let error = sent.expect_err(&case).to_string();
                assert!(error.contains("no longer counts alone"), "{case}: {error}");
                assert!(error.contains(LATER), "{case}: {error}");
                assert!(p.hub.stored().is_empty(), "{case}");
            }
        }
    }

    const RETRY: &str = "20261217-030000-dddddd";

    fn ready_attempt(id: &str, status: &str) -> Value {
        changed(&ready_build(), |b| {
            b["id"] = json!(id);
            b["status"] = json!(status);
        })
    }

    async fn publish_retry_ready(
        followed: bool,
        mutate: impl AsyncFnOnce(&Player),
    ) -> (Player, Result<()>) {
        let (p, handler, mut ready) = tested_relay().await;
        put_work(&p, BUILDS, &ready_attempt(FIRST, "stopped")).await;
        put_work(&p, BUILDS, &ready_attempt(RETRY, "pass")).await;
        let run = changed(&release(LATER), |r| {
            r["build"] = json!(RETRY);
            r["asked"]["event"]["build"] = json!(RETRY);
        });
        put_work(&p, RUNS, &run).await;
        ready.body["tested"] = json!({"run":LATER,"build":RETRY});
        let _index = followed.then(|| replies::follow(&handler.bus));
        let key = seat::document(&handler.cfg.name);
        let reserved = p.hub.gate(&format!("wrote:{key}"));
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed the reservation: {result:?}"),
            () = reserved.reached() => {}
        }
        mutate(&p).await;
        reserved.open();
        let sent = send.await;
        (p, sent)
    }

    /// The build of the pass is a retry of a stopped one. A second retry that ends before
    /// the Ready goes out leaves neither current, as at the admission of the pass.
    #[tokio::test(start_paused = true)]
    async fn a_ready_beside_a_second_result_of_its_build_is_refused() {
        const SECOND: &str = "20261217-040000-eeeeee";
        for followed in [false, true] {
            // Results of their own, the same one again, and an attempt without one.
            for (status, reused, refused) in [
                ("fail", false, true),
                ("pass", false, true),
                ("pass", true, false),
                ("stopped", false, false),
            ] {
                let (p, sent) = publish_retry_ready(followed, async |p| {
                    let second = changed(&ready_attempt(SECOND, status), |b| {
                        if reused {
                            b["reused"] = json!({"from":RETRY,"host":"build-a","how":"pass"});
                        }
                    });
                    put_work(p, BUILDS, &second).await;
                })
                .await;
                let case = format!("followed {followed}, {status}, reused {reused}");
                if !refused {
                    sent.expect(&case);
                    continue;
                }
                let error = sent.expect_err(&case).to_string();
                let why = format!("build {RETRY} no longer counts alone");
                assert!(error.contains(&why), "{case}: {error}");
                assert!(p.hub.stored().is_empty(), "{case}");
            }
        }
    }

    /// Build A stopped, retry B passed, and the release run tested B. If A's record
    /// disappears or ceases to justify B before Ready goes out, the Ready is refused.
    #[tokio::test(start_paused = true)]
    async fn a_ready_whose_first_build_record_disappeared_is_refused() {
        for followed in [false, true] {
            for (delete, why) in [
                (true, format!("{BUILDS}{FIRST}, which has no valid record")),
                (
                    false,
                    format!("build {RETRY} no longer counts: it does not answer for {FIRST}"),
                ),
            ] {
                let (p, sent) = publish_retry_ready(followed, async |p| {
                    let builder = p.connect(&p.identity("builder"));
                    let first_key = format!("{BUILDS}{FIRST}");
                    let rev = builder.doc_get(&first_key).await.unwrap().unwrap().revision;
                    if delete {
                        builder.doc_delete(&first_key, rev).await.unwrap();
                    } else {
                        builder
                            .doc_update(&first_key, ready_attempt(FIRST, "running"), rev)
                            .await
                            .unwrap();
                    }
                })
                .await;
                let case = format!("followed {followed}, delete {delete}");
                let error = sent.expect_err(&case).to_string();
                assert!(error.contains(&why), "{case}: {error}");
                assert!(p.hub.stored().is_empty(), "{case}");
            }
        }
    }

    /// The refusal of a Ready, whatever its type, is in the record of its turn.
    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_turn_says_why_its_ready_was_refused() {
        let (p, handler, ready) = tested_relay().await;
        let run = changed(&release(LATER), |r| r["status"] = json!("fail"));
        put_work(&p, RUNS, &run).await;
        let message = json!({"kind":"evt.roles.ready","about":ready.about,"body":ready.body});
        let job = bound_job(&handler.cfg, &handler.turn, "20261219T120000Z");
        let result = json!({"outcome":"clean","messages":[message]});
        let out = role_service::finish_result(&job, &handler, result).await;
        let out = out.unwrap();
        assert_eq!(out.outcome, "failed");
        assert_eq!(out.ending, Some(json!({"kind":"crashed"})));
        let why = format!("test run {LATER} did not pass: its status is fail");
        assert_eq!(out.diagnostics["error"], why);
        assert!(p.hub.stored().is_empty());
    }

    /// Each reading finds a failed run that changes before the check of the revisions, and
    /// at last passes. No such reading says why the Ready is refused.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_on_records_that_changed_is_not_stated() {
        let (p, handler, ready) = tested_relay().await;
        let failed = changed(&release(LATER), |r| r["status"] = json!("fail"));
        put_work(&p, RUNS, &failed).await;
        let gate = || p.hub.gate(&format!("get:{RUNS}{LATER}"));
        let mut read = gate();
        let send = handler.publish(ready, None);
        tokio::pin!(send);
        for n in 1..=replies::READINGS {
            tokio::select! {
                result = &mut send => panic!("missed reading {n}: {result:?}"),
                () = read.reached() => {}
            }
            // What it read is the record from before this write.
            let last = n == replies::READINGS;
            let next = if last { release(LATER) } else { failed.clone() };
            put_work(&p, RUNS, &next).await;
            let check = gate();
            read.open();
            tokio::select! {
                result = &mut send => panic!("missed check {n}: {result:?}"),
                () = check.reached() => {}
            }
            read = gate();
            check.open();
        }
        let error = send.await.unwrap_err().to_string();
        assert!(error.contains("not known to be current"), "{error}");
        assert!(p.hub.stored().is_empty());
    }

    #[test]
    fn every_error_of_a_message_has_one_bounded_line() {
        let away = kit::HubError::Unreachable {
            url: "nats://user:s3cret@hub.invalid".into(),
            reason: "away".into(),
        };
        let io = std::io::Error::other("of a library");
        let long = anyhow::anyhow!("two\nlines {}", "é".repeat(600));
        for error in [
            away.into(),
            io.into(),
            long,
            requests::Unknown("one".into()).into(),
        ] {
            let why = unsent(&error);
            assert!(!why.is_empty() && why.len() <= 512, "{why}");
            assert!(!why.contains('\n') && !why.contains("s3cret"), "{why}");
            // The log has the detail too, and no credential either.
            let logged = unsent_detail(&json!("evt.roles.done"), &error);
            assert!(logged.contains("evt.roles.done"), "{logged}");
            assert!(
                !logged.contains('\n') && !logged.contains("s3cret"),
                "{logged}"
            );
            let away = error.is::<kit::HubError>();
            assert_eq!(logged.contains("unreachable"), away, "{logged}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_event_traffic_exhausts_ready_attempts_without_speaking() {
        let (p, handler, _) = ready_relay().await;
        let message = json!({"kind":"evt.roles.ready","body":{"text":"Release passed"},
            "about":{"repo":"demo","issue":12,"pr":40,"head":"a".repeat(40)}});
        let send = handler.send(&message);
        tokio::pin!(send);
        for _ in 0..READY_ATTEMPTS {
            let publish = p.hub.gate("publish:evt.roles.ready");
            tokio::select! {
                result = &mut send => panic!("missed publication: {result:?}"),
                () = publish.reached() => {}
            }
            let host = handler.bus.host().unwrap();
            let body = json!({"host":host,"trees":[],"work_root_free_gb":1});
            let event = Draft::new("evt.bridge.host", body);
            handler.bus.hub.publish(event).await.unwrap();
            publish.open();
        }
        let error = send.await.unwrap_err();
        assert!(error.to_string().contains("consecutive comparisons"));
        assert!(!handler.said().spoke);
        assert_eq!(p.hub.stored().len(), READY_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_published_before_displacement_keeps_its_place() {
        let (p, handler, ready) = ready_relay().await;
        handler.publish(ready, None).await.unwrap();
        let before = handler.bus.hub.fetch("ready").await.unwrap().unwrap();
        let bus = successor(&p, &handler);
        bind_over_ready(&bus, &handler).await.unwrap();
        let after = handler.bus.hub.fetch("ready").await.unwrap().unwrap();
        assert_eq!(after.place, before.place);
        assert_eq!(p.hub.stored().len(), 1);
    }

    /// The contract's new issue, in the repository of [`bound_relay`]'s task.
    fn proposal(p: &Player) -> Value {
        let (examples, _) = p.contracts.examples("req.forge.write.v1").unwrap();
        let mut body = examples
            .iter()
            .find(|e| e.value["body"]["op"] == "create_issue")
            .unwrap()
            .value["body"]
            .clone();
        body["repo"] = json!("demo");
        body["labels"] = json!(["unit:bridge"]);
        body
    }

    #[test]
    fn a_proposed_unit_label_has_a_units_name() {
        let check = |label: &str| {
            let mut body = json!({"op":"create_issue","repo":"demo","labels":[label]});
            check_proposal("worker.debug.demo.12", "debugger", ("demo", 12), &mut body)
        };
        let longest = format!("unit:{}", "a".repeat(32));
        for label in ["unit:a", "unit:bridge", "unit:a-2", &longest] {
            check(label).unwrap();
        }
        let long = format!("{longest}a");
        for label in [
            "unit:",
            "unit:Big_Name",
            "unit:Bridge",
            "unit:big_name",
            "unit:2a",
            "unit:-a",
            "unit:a,ready",
            "unit:a\n",
            &long,
        ] {
            let why = check(label).unwrap_err().to_string();
            assert!(
                why.starts_with("a unit: label takes a unit's name"),
                "{why}"
            );
            assert!(why.ends_with(label), "{why}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_displaced_bound_turn_sends_no_direct_request() {
        let (p, handler) = bound_relay().await;
        let key = seat::document("worker.debug.demo.12");
        let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        let mut moved = live.value.clone();
        moved["turn"]["id"] = json!("20261219T120000Z-one-debug-demo-12-1");
        handler
            .bus
            .hub
            .doc_update(&key, moved, live.revision)
            .await
            .unwrap();
        let (examples, _) = p.contracts.examples("req.forge.write.v1").unwrap();
        let body = examples[0].value["body"].clone();
        let request = json!({"kind":"req.forge.write","about":{"repo":"demo","issue":12},
            "body":body});
        let refused = handler.send(&request).await.unwrap_err();
        assert_eq!(refused.to_string(), "turn ended");
        assert!(p.hub.stored().is_empty());
    }

    /// The relay is open before the turn has prepared: it reads, and sends
    /// nothing (review 12494 item 9).
    #[tokio::test(start_paused = true)]
    async fn a_bound_turn_sends_nothing_before_its_preparation_is_saved() {
        let (p, handler) = bound_relay().await;
        let request = json!({"kind":"req.forge.write","about":{"repo":"demo","issue":12},
            "body":proposal(&p)});
        let refused = handler.send(&request).await.unwrap_err();
        assert_eq!(refused.to_string(), "the turn has not prepared");
        assert!(p.hub.stored().is_empty() && p.hub.sent_calls().is_empty());
        prepare(&handler).await;
        // Prepared, it goes and waits for its reply.
        assert!(handler.send(&request).now_or_never().is_none());
    }

    /// Refused at the relay or from the result, a run is kept for the end.
    #[tokio::test(start_paused = true)]
    async fn a_refused_run_is_kept_with_its_reason_masked_and_cut() {
        let (p, mut handler) = bound_relay().await;
        let turn = "20261219T120000Z-one-debug-demo-12-1";
        (handler.turn, handler.job) = (turn.into(), turn.into());
        let key = seat::document("worker.debug.demo.12");
        let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        let mut next = live.value;
        next["bindings"][0]["step"] = json!("s");
        next["bindings"][0]["request"] = json!("r");
        next["turn"]["id"] = json!(turn);
        next["turn"]["binding"] = json!(1);
        next["turn"]["prepared"] = json!({});
        handler.confirmed.store(true, Ordering::Release);
        let hub = &handler.bus.hub;
        hub.doc_update(&key, next, live.revision).await.unwrap();
        let builder = p.connect(&p.identity("builder"));
        let mut requests = builder.requests("builder").await.unwrap();
        let ask = json!({"kind":"req.builder.run","about":{"repo":"demo","issue":12},
            "body":{"id":"20261219-085000-4c2a19","repo":"demo","issue":12,
                "head":"1".repeat(40),"purpose":"iterate","unit":"demo"}});
        let reason = format!("token=abcdef0123456789\n{}", "é".repeat(600));
        let answer = async {
            let asked = requests.next().await.unwrap().unwrap();
            let m = asked.message.clone().unwrap();
            let reply = json!({"id":m.env.id,"state":"refused","reason":reason});
            builder.answer(&m, reply).await.unwrap();
            m.env.id
        };
        let send = async { handler.send(&ask).await.unwrap() };
        let (sent, id) = tokio::join!(send, answer);
        assert_eq!(sent["state"], "refused");
        let said = handler.said();
        assert!(!said.spoke);
        assert_eq!(said.refused.len(), 1);
        let row = &said.refused[0];
        assert_eq!(row["id"], json!(id));
        assert_eq!(row["kind"], "req.builder.run");
        let kept = row["reason"].as_str().unwrap();
        assert!(kept.starts_with("[redacted]\\né"), "{kept}");
        assert!(kept.len() <= 512 && kept.ends_with('…'), "{kept}");
    }

    #[test]
    fn a_role_event_counts_as_sent_unless_nothing_can_have_gone_out() {
        let spoke = |kind: &str, sent: Result<Value>| {
            let mut said = Said::default();
            said.note(kind, &sent);
            assert!(said.refused.is_empty());
            said.spoke
        };
        let ok = || Ok(json!({"id":"one"}));
        assert!(spoke("evt.roles.blocked", ok()));
        assert!(!spoke("evt.roles.run", ok()));
        assert!(!spoke("note.distil", ok()));
        let accepted = json!({"id":"one","state":"accepted"});
        assert!(!spoke("req.builder.run", Ok(accepted)));
        let denied = kit::HubError::Denied {
            subject: "evt".into(),
            who: "bridge".into(),
        };
        let away = kit::HubError::Unreachable {
            url: "memory".into(),
            reason: "away".into(),
        };
        assert!(!spoke("evt.roles.ready", Err(denied.into())));
        assert!(!spoke("evt.roles.ready", Err(anyhow::anyhow!("invalid"))));
        assert!(spoke("evt.roles.ready", Err(away.into())));
        let unknown = requests::Unknown("one".into());
        assert!(spoke("evt.roles.question", Err(unknown.into())));
    }

    /// Topic 12 may ask nothing about task 13: the answer would be 13's, and
    /// the wait here would never end (review 12494 item 8).
    #[tokio::test(start_paused = true)]
    async fn a_topic_asks_for_runs_of_its_own_task_only() {
        let (p, mut handler) = bound_relay().await;
        let name = "topic.desk.demo.12";
        let key = seat::document(name);
        handler.cfg.name = name.into();
        handler.cfg.role = "designer".into();
        handler.confirmed.store(true, Ordering::Release);
        let turn = "20261219T120000Z-one-desk-demo-12-1";
        (handler.turn, handler.job) = (turn.into(), turn.into());
        let host = kit::testing::player::PLAYED_HOST;
        let value = json!({"seat":handler.cfg.seat(),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":host,"step":"s","request":"r"}],
            "turn":{"id":turn,"end_id":"t1-end","notes":["one"],"prepared":{},
                "started_at":"20261219T120000Z","binding":1}});
        handler
            .bus
            .hub
            .doc_create(&key, value.clone())
            .await
            .unwrap();
        handler.doc.lock().await.name = key.clone();
        let asks = |issue: u64| {
            let about = json!({"repo":"demo","issue":issue});
            [
                json!({"kind":"req.builder.run","about":about,"body":{"id":"20261219-085000-4c2a19",
                    "repo":"demo","issue":issue,"head":"1".repeat(40),"purpose":"iterate",
                    "unit":"demo"}}),
                json!({"kind":"req.tester.run","about":about,"body":{"id":"20261219-085000-4c2a19",
                    "repo":"demo","kind":"custom","build":"20261219-085000-4c2a19","steps":["unit"]}}),
                json!({"kind":"evt.roles.asked","about":about,"body":{"ask":"debug",
                    "run":"20261218-170500-9c2e41","text":"Investigate"}}),
            ]
        };
        for ask in asks(13) {
            let refused = handler.send(&ask).await.unwrap_err();
            assert_eq!(refused.to_string(), "another task", "{ask}");
        }
        handler.bus.check("doc.bridge.seat.v2", &value).unwrap();
        let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(live.value, value);
        assert!(p.hub.stored().is_empty() && p.hub.sent_calls().is_empty());
        let [build, test, asked] = asks(12);
        handler.send(&asked).await.unwrap();
        assert_eq!(p.hub.stored()[0].subject, "evt.roles.asked");
        for (n, ask) in [build, test].iter().enumerate() {
            // Its ask is saved, and it waits for the service's reply.
            assert!(handler.send(ask).now_or_never().is_none(), "{ask}");
            let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
            assert_eq!(live.value["asks"].as_array().unwrap().len(), n + 2);
        }
    }

    /// The body of the build request that the seat `name` sends for task 12, whose own
    /// text names a life. `own` and `implementors`: the lives that the two bindings name.
    async fn build_asked(name: &str, own: Option<u64>, implementors: Option<u64>) -> Value {
        const TURN: &str = "20261219T120000Z-one-seat-1";
        let host = kit::testing::player::PLAYED_HOST;
        let (p, mut handler) = bound_relay().await;
        handler.cfg.name = name.into();
        let role = match name.split('.').nth(1) {
            Some("impl") => "implementor",
            Some("debug") => "debugger",
            _ => "designer",
        };
        handler.cfg.role = role.into();
        handler.confirmed.store(true, Ordering::Release);
        (handler.turn, handler.job) = (TURN.into(), TURN.into());
        let binding = |life: Option<u64>| {
            let mut binding = json!({"number":1,"host":host,"step":"s","request":"r"});
            if let Some(life) = life {
                binding["life"] = json!(life);
            }
            binding
        };
        let mut value = json!({"seat":handler.cfg.seat(),
            "turn":{"id":TURN,"end_id":"t1-end","notes":["one"],"prepared":{},
                "started_at":"20261219T120000Z"}});
        if seat::is_bound(name) {
            value["repo"] = json!("demo");
            value["issue"] = json!(12);
            value["bindings"] = json!([binding(own)]);
            value["turn"]["binding"] = json!(1);
        } else {
            value["serving"] = json!(host);
        }
        let hub = &handler.bus.hub;
        let key = seat::document(name);
        // The debug worker's document is there from the start.
        let live = hub.doc_get(&key).await.unwrap();
        let written = match live {
            Some(live) => hub.doc_update(&key, value.clone(), live.revision).await,
            None => hub.doc_create(&key, value.clone()).await,
        };
        *handler.doc.lock().await = Record {
            name: key,
            revision: Some(written.unwrap()),
            lease: None,
            writing: None,
            value,
        };
        let implementor = "worker.impl.demo.12";
        if name != implementor {
            let doc = json!({"seat":seat::parts(implementor).unwrap(),"repo":"demo","issue":12,
                "bindings":[binding(implementors)]});
            let key = seat::document(implementor);
            hub.doc_create(&key, doc).await.unwrap();
        }

        let builder = p.connect(&p.identity("builder"));
        let mut requests = builder.requests("builder").await.unwrap();
        let ask = json!({"kind":"req.builder.run","about":{"repo":"demo","issue":12},
            "body":{"id":"20261219-085000-4c2a19","repo":"demo","issue":12,
                "head":"1".repeat(40),"purpose":"iterate","unit":"demo","life":7}});
        let answer = async {
            let asked = requests.next().await.unwrap().unwrap();
            let m = asked.message.clone().unwrap();
            let reply = Reply::refused("not now").body(&m.env.id);
            builder.answer(&m, reply).await.unwrap();
            m.body
        };
        let send = async { handler.send(&ask).await.unwrap() };
        let (sent, body) = tokio::join!(send, answer);
        assert_eq!(sent["state"], "refused", "{name}");
        body
    }

    /// Tree makes the removed place of a reopened task again only for its new life.
    #[tokio::test(start_paused = true)]
    async fn a_build_request_names_the_life_of_its_task_from_the_binding_alone() {
        const LIFE: u64 = 118204;
        // A worker's own binding says it, and for the others the implementor's.
        for (name, own, implementors) in [
            ("worker.impl.demo.12", Some(LIFE), None),
            ("worker.debug.demo.12", Some(LIFE), None),
            ("topic.desk.demo.12", None, Some(LIFE)),
            ("desk", None, Some(LIFE)),
        ] {
            let body = build_asked(name, own, implementors).await;
            assert_eq!(body["life"], LIFE, "{name}");
            let first = build_asked(name, None, None).await;
            assert!(first.get("life").is_none(), "{name}");
        }
    }

    #[test]
    fn a_copys_build_runs_in_the_copy_and_never_as_the_ready_build() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let (_p, handler) = runtime.block_on(bound_relay());
        let seat = seat::parts("worker.debug.demo.12").unwrap();
        let own = format!("{}=demo=12=debug", kit::testing::player::PLAYED_HOST);
        let mut about = kit::About::default();
        let mut body = json!({"purpose":"iterate"});
        handler
            .check_worker(&seat, "req.builder.run", None, &mut about, &mut body)
            .unwrap();
        assert_eq!(body["tree"], own);
        assert_eq!(about.issue, Some(12));
        let mut ready = json!({"purpose":"ready"});
        let refused = handler.check_worker(&seat, "req.builder.run", None, &mut about, &mut ready);
        assert!(refused.is_err());
        let mut primary = json!({"purpose":"custom","tree":"played-host=demo=12"});
        let refused =
            handler.check_worker(&seat, "req.builder.run", None, &mut about, &mut primary);
        assert!(refused.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_implementors_iterate_build_alone_may_name_its_tasks_test_tree() {
        let (_p, handler) = bound_relay().await;
        let seat = seat::parts("worker.impl.demo.12").unwrap();
        let task = format!("{}=demo=12", kit::testing::player::PLAYED_HOST);
        let test = format!("{task}=test");
        let check = |kind: &str, tree: Option<&Value>, mut body: Value| {
            let mut about = kit::About::default();
            handler
                .check_worker(&seat, kind, tree, &mut about, &mut body)
                .map(|()| body)
        };
        let build = "req.builder.run";

        // The body or the send names it, and the builder gets it in the body.
        let in_body = check(build, None, json!({"purpose":"iterate","tree":test})).unwrap();
        assert_eq!(in_body["tree"], test);
        let in_send = check(build, Some(&json!(test)), json!({"purpose":"iterate"})).unwrap();
        assert_eq!(in_send["tree"], test);

        // The bridge fills in none.
        for purpose in ["iterate", "ready", "custom"] {
            let body = json!({"purpose":purpose});
            assert_eq!(check(build, None, body.clone()).unwrap(), body);
        }

        let foreign = |kind: &str, purpose: &str, tree: &str| {
            let body = json!({"purpose":purpose,"tree":tree});
            let refused = check(kind, None, body).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "foreign tree",
                "{kind} {purpose} {tree}"
            );
        };
        for tree in [
            task.clone(),
            format!("{task}=debug"),
            format!("{task}=gate"),
            format!("{}=demo=13=test", kit::testing::player::PLAYED_HOST),
            format!("{}=other=12=test", kit::testing::player::PLAYED_HOST),
            "another-host=demo=12=test".into(),
        ] {
            foreign(build, "iterate", &tree);
        }
        foreign(build, "ready", &test);
        foreign(build, "custom", &test);
        foreign("req.tester.run", "iterate", &test);
    }

    #[tokio::test(start_paused = true)]
    async fn an_architect_signs_only_as_its_own_seat_and_model() {
        let (mut p, handler) = relay("architect");
        let (examples, _) = p.contracts.examples("evt.roles.signoff.v2").unwrap();
        let mut body = examples[0].value["body"].clone();
        body["reviewer"] = json!({"kind":"worker","role":"debug","repo":"demo","issue":12});
        body["family"] = json!("another");
        body["model"] = json!("other");
        let reply = handler
            .send(&json!({"kind":"evt.roles.signoff","body":body}))
            .await
            .unwrap();
        let event = handler
            .bus
            .hub
            .fetch(reply["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.body["reviewer"], handler.cfg.seat());
        assert_eq!(event.body["family"], "gpt");
        assert_eq!(event.body["model"], "local-model");
        assert!(
            p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap())
                .is_empty()
        );
    }

    /// The lander and the coordinator credit a sign-off only where its reviewer
    /// is the envelope's seat (#3383).
    #[tokio::test(start_paused = true)]
    async fn a_topics_signoff_is_stamped_as_its_control_seats_for_its_own_task() {
        let (mut p, mut handler) = bound_relay().await;
        handler.cfg.name = "topic.architect.demo.12".into();
        handler.cfg.role = "architect".into();
        handler.confirmed.store(true, Ordering::Release);
        // The turn's own login, which the seat's row may have left since.
        handler.cfg.binding["account"] = json!("login-a");
        let key = seat::document(&handler.cfg.name);
        let value = json!({"seat":handler.cfg.seat(),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":kit::testing::player::PLAYED_HOST}],
            "turn":{"id":BOUND_TURN,"end_id":"t1-end","notes":["one"],"prepared":{},
                "started_at":"20261219T120000Z","binding":1}});
        handler.bus.hub.doc_create(&key, value).await.unwrap();
        handler.doc.lock().await.name = key;
        let (examples, _) = p.contracts.examples("evt.roles.signoff.v2").unwrap();
        let example = &examples
            .iter()
            .find(|e| e.file.ends_with("ok/v3-architect.json"))
            .unwrap()
            .value;
        let message = json!({"kind":"evt.roles.signoff","about":example["env"]["about"],
            "body":example["body"]});
        for (path, value) in [
            ("/about/issue", json!(13)),
            ("/about/repo", json!("other")),
            ("/about", json!({})),
            ("/body/repo", json!("other")),
        ] {
            let mut other = message.clone();
            *other.pointer_mut(path).unwrap() = value;
            let refused = handler.send(&other).await.unwrap_err();
            assert_eq!(refused.to_string(), "another task", "{path}");
        }
        let login = handler.cfg.binding["account"].take();
        let refused = handler.send(&message).await.unwrap_err();
        assert_eq!(refused.to_string(), "a sign-off without a login");
        handler.cfg.binding["account"] = login;
        assert!(p.hub.stored().is_empty());
        let sent = handler.send(&message).await.unwrap();
        let id = sent["id"].as_str().unwrap();
        let event = handler.bus.hub.fetch(id).await.unwrap().unwrap();
        let control = kit::hub::Seat::Control {
            name: "architect".into(),
        };
        assert_eq!(event.env.from_seat(), Some(control.clone()));
        assert_eq!(event.body["reviewer"], json!(control));
        assert_eq!(event.env.role.as_deref(), Some("architect"));
        assert_eq!(event.env.account.as_deref(), Some("login-a"));
        assert_eq!(event.env.model.as_deref(), Some("model-a"));
        assert_eq!(event.body["model"], handler.cfg.binding["model"]);
        let errors = p.contracts.check("evt.roles.signoff.v2", &event.to_json());
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// The body of an example of this type, as the role gives it: the bridge alone names the
    /// note, so an event that has one is not a role's own words.
    fn as_a_role_says<'a>(examples: &'a [kit::testing::player::Example], kind: &str) -> &'a Value {
        let mut bodies = examples.iter().map(|e| &e.value["body"]);
        let own = bodies.find(|body| body["type"] == kind && body.get("note").is_none());
        own.unwrap()
    }

    const READ_TOPIC: &str = "topic.designer.demo.12";

    /// A designer's topic whose turn took the coordinator's request for a contract read,
    /// and what its answer is about.
    async fn reader() -> (Player, Handler, Value) {
        let (p, mut handler) = bound_relay().await;
        let about = json!({"repo":"demo","issue":12,"pr":40,"head":"1".repeat(40),
            "step":"read-41-7-demo-12","ask":"note-read-41-7-demo-12"});
        handler.cfg.name = READ_TOPIC.into();
        handler.cfg.role = "designer".into();
        handler.read = Some(serde_json::from_value(about.clone()).unwrap());
        handler.confirmed.store(true, Ordering::Release);
        let key = seat::document(READ_TOPIC);
        let value = json!({"seat":handler.cfg.seat(),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":kit::testing::player::PLAYED_HOST}],
            "turn":{"id":BOUND_TURN,"end_id":"t1-end","notes":[about["ask"]],"prepared":{},
                "started_at":"20261219T120000Z","binding":1}});
        handler.bus.hub.doc_create(&key, value).await.unwrap();
        handler.doc.lock().await.name = key;
        (p, handler, about)
    }

    fn answer(kind: &str, about: &Value) -> Value {
        json!({"kind":kind,"about":about,"body":{"text":"Read whole."}})
    }

    #[tokio::test(start_paused = true)]
    async fn the_answer_to_a_contract_read_is_bound_to_the_request_of_its_turn() {
        for (kind, v) in [("evt.roles.done", 2), ("evt.roles.blocked", 1)] {
            let (mut p, handler, about) = reader().await;
            for (key, value) in [
                ("repo", json!("other")),
                ("issue", json!(13)),
                ("pr", json!(41)),
                ("head", json!("2".repeat(40))),
                ("step", json!("read-40-7-demo-12")),
                ("ask", json!("note-read-40-7-demo-12")),
                ("note", json!("note-read-41-7-demo-12")),
            ] {
                let mut other = about.clone();
                other[key] = value;
                let refused = handler.send(&answer(kind, &other)).await.unwrap_err();
                let why = "the answer is about another request than this turn's";
                assert_eq!(refused.to_string(), why, "{kind} {key}");
            }
            // The run itself has no way past the checks that roles makes at its end.
            let relayed = json!({"token":"t","send":answer(kind, &about)});
            let refused = handler.handle(&relayed).await.unwrap_err();
            let why = "the answer to a contract read goes out with the turn's result";
            assert_eq!(refused.to_string(), why);
            assert!(p.hub.stored().is_empty());

            // What it leaves out, the bridge fills.
            let sent = handler.send(&answer(kind, &json!({}))).await.unwrap();
            let id = sent["id"].as_str().unwrap();
            let event = handler.bus.hub.fetch(id).await.unwrap().unwrap();
            assert_eq!((event.env.kind.as_str(), event.env.v), (kind, v));
            assert_eq!(json!(event.env.about), about);
            assert_eq!(event.env.role.as_deref(), Some("designer"));
            assert_eq!(json!(event.env.from_seat()), handler.cfg.seat());
            assert_eq!(event.body, json!({"text":"Read whole."}));
            for again in ["evt.roles.done", "evt.roles.blocked"] {
                let refused = handler.send(&answer(again, &about)).await.unwrap_err();
                assert_eq!(refused.to_string(), "the contract read has its answer");
            }
            assert_eq!(p.hub.stored().len(), 1);
            let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_contract_read_is_no_helpers_completion_and_no_sign_off() {
        let (p, handler, about) = reader().await;
        let mut helper = answer("evt.roles.done", &about);
        helper["body"]["for"] = json!("debug");
        helper["body"]["ask"] = about["ask"].clone();
        let refused = handler.send(&helper).await.unwrap_err();
        assert_eq!(refused.to_string(), "worker completion");
        let refused = handler.send(&answer("evt.roles.signoff", &about)).await;
        let refused = refused.unwrap_err().to_string();
        assert_eq!(refused, "a designer may not send evt.roles.signoff");
        assert!(p.hub.stored().is_empty());
        let done = answer("evt.roles.done", &about);
        assert!(handler.unfinished(&done, "failed") && !handler.unfinished(&done, "clean"));
        assert!(!handler.unfinished(&answer("evt.roles.blocked", &about), "failed"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_designers_other_turn_names_no_step_and_no_ask() {
        let (p, mut handler, about) = reader().await;
        handler.read = None;
        for kind in ["evt.roles.done", "evt.roles.blocked"] {
            for key in ["step", "ask"] {
                let mut named = json!({"repo":"demo","issue":12});
                named[key] = about[key].clone();
                let refused = handler.send(&answer(kind, &named)).await.unwrap_err();
                let why = "this turn was given no contract read to answer";
                assert_eq!(refused.to_string(), why, "{kind} {key}");
            }
        }
        assert!(p.hub.stored().is_empty());
        // A done that answers nothing goes out as it did.
        let done = answer("evt.roles.done", &json!({"repo":"demo","issue":12}));
        handler.send(&done).await.unwrap();
        assert_eq!(p.hub.stored().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_contract_read_is_answered_only_under_the_binding_that_took_it() {
        type Change = fn(&mut Value);
        let changes: [(&str, Change); 3] = [
            ("rebound", |doc| {
                let host = doc["bindings"][0]["host"].clone();
                let bindings = doc["bindings"].as_array_mut().unwrap();
                bindings.push(json!({"number":2,"host":host}));
            }),
            ("another note", |doc| {
                doc["turn"]["notes"] = json!(["note-read-50-7-demo-12"])
            }),
            ("another turn", |doc| {
                doc["turn"]["id"] = json!("20261219T130000Z-one-designer-demo-12-1")
            }),
        ];
        for (what, change) in changes {
            let (p, handler, about) = reader().await;
            let key = seat::document(READ_TOPIC);
            let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
            let mut next = live.value;
            change(&mut next);
            let hub = &handler.bus.hub;
            hub.doc_update(&key, next, live.revision).await.unwrap();
            let sent = handler.send(&answer("evt.roles.done", &about)).await;
            assert!(sent.is_err(), "{what}");
            assert!(p.hub.stored().is_empty(), "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_whose_acknowledgement_is_lost_is_stored_once() {
        let (p, handler, about) = reader().await;
        let done = answer("evt.roles.done", &about);
        p.hub.cut("evt.roles.done", 0);
        let sent = handler.send(&done).await.unwrap();
        assert_eq!(p.hub.stored().len(), 1);
        // The hub had it after all, and the turn sends it again.
        handler.answered.store(false, Ordering::Relaxed);
        assert_eq!(handler.send(&done).await.unwrap(), sent);
        assert_eq!(p.hub.stored().len(), 1);
        // Neither try is confirmed: the outcome is unknown, not refused.
        let (p, handler, about) = reader().await;
        p.hub.cut("evt.roles.done", 0);
        p.hub.cut("evt.roles.done", 0);
        let lost = handler.send(&answer("evt.roles.done", &about)).await;
        assert!(lost.unwrap_err().is::<requests::Unknown>());
    }

    /// Usage puts a run's cost on the turn that the bridge names, never on one
    /// that roles names (#3991).
    #[tokio::test(start_paused = true)]
    async fn a_run_carries_its_turns_id_and_not_one_from_roles() {
        const FP: &str = "5e1f0c2a9b77";
        let control = relay("deputy");
        control.1.doc.lock().await.value["turn"][accounts::TURN_ACCOUNT] = json!(FP);
        let worker = bound_relay().await;
        prepare(&worker.1).await;
        {
            let key = seat::document("worker.debug.demo.12");
            let hub = &worker.1.bus.hub;
            let live = hub.doc_get(&key).await.unwrap().unwrap();
            let mut next = live.value;
            next["turn"][accounts::TURN_ACCOUNT] = json!(FP);
            hub.doc_update(&key, next, live.revision).await.unwrap();
        }
        let cases = [(control, "v3-control-no-task"), (worker, "v3-binding-1")];
        for ((mut p, mut handler), example) in cases {
            handler.cfg.binding["runtime"] = json!("codex");
            handler.cfg.binding["host"] = json!(kit::testing::player::PLAYED_HOST);
            let (examples, _) = p.contracts.examples("evt.roles.run.v2").unwrap();
            let file = format!("ok/{example}.json");
            let found = examples.iter().find(|e| e.file.ends_with(&file)).unwrap();
            let mut body = found.value["body"].clone();
            assert!(body.get("turn").is_none());
            for supplied in [None, Some("20261219T120000Z-host-a-other-9")] {
                if let Some(turn) = supplied {
                    body["turn"] = json!(turn);
                }
                let message = json!({"kind":"evt.roles.run","body":body});
                let sent = handler.send(&message).await.unwrap();
                let id = sent["id"].as_str().unwrap();
                let event = handler.bus.hub.fetch(id).await.unwrap().unwrap();
                assert_eq!(event.body["turn"], handler.turn, "{example} {supplied:?}");
                assert_eq!(event.body["account"], FP, "{example} {supplied:?}");
                let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
                assert!(errors.is_empty(), "{errors:?}");
            }
        }
    }

    fn usage_reading(account: &str, at: &str) -> Value {
        json!({
            "runtime": "codex",
            "account": account,
            "host": kit::testing::player::PLAYED_HOST,
            "observed_at": at,
            "collected_at": at,
            "source_age_s": 0,
            "signed_in": true,
            "buckets": [{"scope": "all", "window": "5h", "used_pct": 12.5}]
        })
    }

    fn run_message(p: &Player, example: &str) -> Value {
        let (examples, _) = p.contracts.examples("evt.roles.run.v2").unwrap();
        let file = format!("ok/{example}.json");
        let found = examples.iter().find(|e| e.file.ends_with(&file)).unwrap();
        json!({"kind": "evt.roles.run", "body": found.value["body"].clone()})
    }

    fn bound_job(cfg: &SeatConfig, id: &str, at: &str) -> Job {
        let start = json!({
            "phase": "started", "id": id, "host": cfg.binding["host"], "seat": cfg.seat(),
            "role": cfg.role, "task": {"repo": "demo", "issue": 12}, "binding": 1,
            "runtime": cfg.binding["runtime"], "family": cfg.binding["family"],
            "model": cfg.binding["model"], "account": cfg.binding["account"],
            "can_write": false, "notes": [{"id": "one"}], "started_at": at
        });
        Job {
            id: id.into(),
            turn: json!({
                "id": id, "started_at": at, "notes": ["one"], "end_id": "t1-end",
                "binding": 1, "prepared": {"session": "new"}, "start": start
            }),
            request: json!({}),
            delivered: false,
            ready: false,
            read: None,
            tree: None,
            undo: Default::default(),
        }
    }

    struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Two logins of one vendor account give one value in evt.roles.run, and two
    /// vendor accounts give two (hgl-ai#5247). Only fingerprints pass.
    #[tokio::test(start_paused = true)]
    async fn two_logins_of_one_vendor_account_give_one_value_and_two_accounts_give_two() {
        const VENDOR_A: &str = "5e1f0c2a9b77";
        const VENDOR_B: &str = "0123456789ab";
        let paths = [PathBuf::from("../../contracts")];
        let mut p = Player::new(&paths).unwrap();
        let hub = p.connect(&p.identity("bridge"));
        let link = outage::Link::new(hub.clone(), Default::default());
        let bus = Bus {
            hub: hub.clone(),
            contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: Some(link.clone()),
        };
        let host = kit::testing::player::PLAYED_HOST;
        let user = accounts::own_user().unwrap();
        let login = Login {
            runtime: "codex".into(),
            user: user.clone(),
            login_dir: true,
        };
        let now = hub.clock().now();
        let at = utc_stamp(now);
        let state = RunState {
            rules: json!({
                "accounts": {
                    "login-a": {"host": host, "user": user, "runtime": "codex"},
                    "login-b": {"host": host, "user": user, "runtime": "codex"},
                    "login-c": {"host": host, "user": user, "runtime": "codex"},
                }
            }),
            logins: link.logins().clone(),
            ..Default::default()
        };
        for (name, fp) in [
            ("login-a", VENDOR_A),
            ("login-b", VENDOR_A),
            ("login-c", VENDOR_B),
        ] {
            state
                .logins
                .set_reading(name, &login, true, Some(usage_reading(fp, &at)));
        }
        let (env, body) = Draft::new("note.assign", json!({"text": "work"}))
            .id("n1")
            .stamp("coordinator", hub.clock().as_ref());
        let note = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let mut sent_accounts = Vec::new();
        for login_name in ["login-a", "login-b", "login-c"] {
            let cfg = SeatConfig {
                name: "desk".into(),
                role: "designer".into(),
                binding: json!({
                    "host": host,
                    "account": login_name,
                    "runtime": "codex",
                    "family": "gpt",
                    "model": "model-a"
                }),
                text: String::new(),
            };
            let account = state.admit(&cfg, &Value::Null, now).unwrap();
            let mut job = Job::new(&cfg, &Value::Null, 1, &note, 1, now);
            job.with_account(account.as_deref());
            let doc = Arc::new(tokio::sync::Mutex::new(Record {
                name: seat::document("desk"),
                revision: None,
                lease: None,
                writing: None,
                value: json!({"seat": cfg.seat(), "serving": host, "turn": job.turn}),
            }));
            let handler = Handler::new(
                bus.clone(),
                cfg,
                doc,
                (job.id.clone(), job.id.clone()),
                Default::default(),
            );
            let message = run_message(&p, "v3-control-no-task");
            let sent = handler.send(&message).await.unwrap();
            let id = sent["id"].as_str().unwrap();
            let event = hub.fetch(id).await.unwrap().unwrap();
            let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
            assert!(errors.is_empty(), "{errors:?}");
            sent_accounts.push(event.body["account"].as_str().unwrap().to_owned());
        }
        assert_eq!(sent_accounts[0], VENDOR_A);
        assert_eq!(sent_accounts[0], sent_accounts[1]);
        assert_ne!(sent_accounts[0], sent_accounts[2]);
        assert_eq!(sent_accounts[2], VENDOR_B);

        // Only 12-hex fingerprints pass; raw vendor ids never enter the turn.
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({
                "host": host, "account": "login-a", "runtime": "codex",
                "family": "gpt", "model": "model-a"
            }),
            text: String::new(),
        };
        let mut job = Job::new(&cfg, &Value::Null, 1, &note, 1, now);
        for raw in ["user@example.org", "5E1F0C2A9B77", "5e1f0c2a9b7", ""] {
            job.with_account(Some(raw));
            assert_eq!(
                job.turn.get(accounts::TURN_ACCOUNT),
                Some(&Value::Null),
                "{raw:?}"
            );
        }
    }

    /// A login whose account changes (or signs out) during a turn keeps the
    /// fingerprint recorded when the turn started; the field stays private to
    /// the seat document (hgl-ai#5247).
    #[tokio::test(start_paused = true)]
    async fn a_login_whose_account_changes_during_a_turn_keeps_the_first() {
        const FIRST_FP: &str = "5e1f0c2a9b77";
        const LATER_FP: &str = "0123456789ab";
        let host = kit::testing::player::PLAYED_HOST;
        let user = accounts::own_user().unwrap();
        let login = Login {
            runtime: "codex".into(),
            user: user.clone(),
            login_dir: true,
        };
        for bound in [false, true] {
            let paths = [PathBuf::from("../../contracts")];
            let mut p = Player::new(&paths).unwrap();
            let hub = p.connect(&p.identity("bridge"));
            let link = outage::Link::new(hub.clone(), Default::default());
            let bus = Bus {
                hub: hub.clone(),
                contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: Some(link.clone()),
            };
            let now = hub.clock().now();
            let at = utc_stamp(now);
            let state = RunState {
                rules: json!({
                    "accounts": {"login": {"host": host, "user": user, "runtime": "codex"}}
                }),
                logins: link.logins().clone(),
                ..Default::default()
            };
            state
                .logins
                .set_reading("login", &login, true, Some(usage_reading(FIRST_FP, &at)));
            let (name, role, binding, example) = if bound {
                (
                    "worker.debug.demo.12",
                    "debugger",
                    json!({"number": 1, "host": host, "account": "login", "runtime": "codex",
                           "family": "gpt", "model": "model-a"}),
                    "v3-binding-1",
                )
            } else {
                (
                    "desk",
                    "designer",
                    json!({"host": host, "account": "login", "runtime": "codex",
                           "family": "gpt", "model": "model-a"}),
                    "v3-control-no-task",
                )
            };
            let cfg = SeatConfig {
                name: name.into(),
                role: role.into(),
                binding,
                text: String::new(),
            };
            let task = if bound {
                json!({"repo": "demo", "issue": 12})
            } else {
                Value::Null
            };
            let admitted = state.admit(&cfg, &task, now).unwrap();
            assert_eq!(admitted.as_deref(), Some(FIRST_FP));
            let (env, body) = Draft::new("note.assign", json!({"text": "work"}))
                .id("n1")
                .stamp("coordinator", hub.clock().as_ref());
            let note = Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            };
            let mut job = if bound {
                bound_job(&cfg, &format!("{at}-{host}-debug-demo-12-1"), &at)
            } else {
                Job::new(&cfg, &Value::Null, 1, &note, 1, now)
            };
            job.with_account(admitted.as_deref());
            assert_eq!(job.turn[accounts::TURN_ACCOUNT], FIRST_FP);
            // Private: bound::turn_event omits it.
            assert!(
                bound::turn_event(&job.turn)
                    .get(accounts::TURN_ACCOUNT)
                    .is_none()
            );

            let key = seat::document(name);
            let seat_doc = if bound {
                json!({"seat": cfg.seat(), "repo": "demo", "issue": 12,
                       "bindings": [{"number": 1, "host": host, "account": "login", "model": "model-a"}],
                       "turn": job.turn})
            } else {
                json!({"seat": cfg.seat(), "serving": host, "turn": job.turn})
            };
            let rev = hub.doc_create(&key, seat_doc.clone()).await.unwrap();
            let doc = Arc::new(tokio::sync::Mutex::new(Record {
                name: key,
                revision: Some(rev),
                lease: None,
                writing: None,
                value: seat_doc,
            }));
            if !bound {
                // Private: SeatRt::beat strips it from evt.bridge.seat.
                let dir = tempfile::tempdir().unwrap();
                let mut seat_rt = SeatRt {
                    unread: Default::default(),
                    ends: Default::default(),
                    held: None,
                    keeper: None,
                    renewed: false,
                    done: None,
                    known: Default::default(),
                    desk: Default::default(),
                    cfg: cfg.clone(),
                    _lock: lock::SeatLocks::default()
                        .serve(dir.path(), "desk")
                        .unwrap()
                        .unwrap(),
                    activity: Activity::default(),
                    said: None,
                    doc: doc.clone(),
                    topics: BTreeMap::new(),
                    inbox: Box::pin(futures::stream::empty()),
                    replays: requests::Replays::new(),
                    owed: Default::default(),
                    gather: Default::default(),
                    pending: VecDeque::new(),
                    running: Some(RunningTurn {
                        id: job.id.clone(),
                        job: job.id.clone(),
                        delivery: Some(Delivery::detached(note)),
                        mend: None,
                        more: Vec::new(),
                        topic: None,
                        claims: None,
                        login: json!("login"),
                        moved: false,
                        decision: mpsc::channel(1).0,
                        warning: Default::default(),
                        ending: false,
                    }),
                    retiring: false,
                };
                seat_rt.beat(&bus, &state).await.unwrap();
                let advertised = p.hub.stored().last().unwrap().decode().unwrap();
                assert_eq!(advertised.env.kind, "evt.bridge.seat");
                assert!(
                    advertised.body["turn"]
                        .get(accounts::TURN_ACCOUNT)
                        .is_none()
                );
            }

            let handler = Handler::new(
                bus.clone(),
                cfg,
                doc,
                (job.id.clone(), job.id.clone()),
                Default::default(),
            );
            if bound {
                handler.confirmed.store(true, Ordering::Release);
            }
            // The login switches to another vendor account, then signs out.
            for changed in [
                Some(usage_reading(LATER_FP, &at)),
                Some(json!({"signed_in": false})),
                None,
            ] {
                state.logins.set_reading("login", &login, true, changed);
                let message = run_message(&p, example);
                let sent = handler.send(&message).await.unwrap();
                let id = sent["id"].as_str().unwrap();
                let event = hub.fetch(id).await.unwrap().unwrap();
                assert_eq!(event.body["account"], FIRST_FP, "bound={bound}");
                let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
                assert!(errors.is_empty(), "{errors:?}");
            }
        }
    }

    /// A restart during a turn preserves the account saved in the seat document;
    /// a turn with none (started by an older bridge) falls back to the login's
    /// standing reading (hgl-ai#5247).
    #[tokio::test(start_paused = true)]
    async fn a_restart_during_a_turn_keeps_its_account_and_an_older_turn_uses_standing_reading() {
        const FIRST_FP: &str = "5e1f0c2a9b77";
        const LATER_FP: &str = "0123456789ab";
        let host = kit::testing::player::PLAYED_HOST;
        let user = accounts::own_user().unwrap();
        let login = Login {
            runtime: "codex".into(),
            user,
            login_dir: true,
        };
        let paths = [PathBuf::from("../../contracts")];
        let mut p = Player::new(&paths).unwrap();
        let hub = p.connect(&p.identity("bridge"));
        let now = hub.clock().now();
        let at = utc_stamp(now);
        let name = "worker.debug.demo.12";
        let key = seat::document(name);
        let cfg = SeatConfig {
            name: name.into(),
            role: "debugger".into(),
            binding: json!({"number": 1, "host": host, "account": "login", "runtime": "codex",
                            "family": "gpt", "model": "model-a"}),
            text: String::new(),
        };
        let start = json!({
            "phase": "started", "id": BOUND_TURN, "host": host, "seat": cfg.seat(),
            "role": "debugger", "task": {"repo": "demo", "issue": 12}, "binding": 1,
            "runtime": "codex", "family": "gpt", "model": "model-a", "account": "login",
            "can_write": false, "notes": [{"id": "one"}], "started_at": at
        });
        let seat_doc = json!({
            "seat": cfg.seat(), "repo": "demo", "issue": 12,
            "bindings": [{"number": 1, "host": host, "account": "login", "model": "model-a"}],
            "turn": {
                "id": BOUND_TURN, "end_id": "t1-end", "notes": ["one"], "binding": 1,
                "started_at": at, "prepared": {"session": "new"}, "start": start,
                "account": FIRST_FP
            }
        });
        hub.doc_create(&key, seat_doc).await.unwrap();
        hub.doc_create(
            &dispatch::note_key("one"),
            json!({"seat": cfg.seat(), "note": "one", "seq": 1,
                   "end": {"kind": "turn", "turn": BOUND_TURN, "at": at}}),
        )
        .await
        .unwrap();

        // After a restart: fresh Link (first empty, then with a different account)
        // and fresh Record reopened from the hub. The turn's saved account wins.
        for reading in [None, Some(usage_reading(LATER_FP, &at))] {
            let link = outage::Link::new(hub.clone(), Default::default());
            if let Some(found) = reading {
                link.logins()
                    .set_reading("login", &login, true, Some(found));
            }
            let bus = Bus {
                hub: hub.clone(),
                contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: Some(link),
            };
            let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
            let handler = Handler::new(
                bus,
                cfg.clone(),
                doc,
                (BOUND_TURN.into(), BOUND_TURN.into()),
                Default::default(),
            );
            handler.confirmed.store(true, Ordering::Release);
            let sent = handler
                .send(&run_message(&p, "v3-binding-1"))
                .await
                .unwrap();
            let event = hub
                .fetch(sent["id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.body["account"], FIRST_FP);
            let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
            assert!(errors.is_empty(), "{errors:?}");
        }

        // Recovery after a restart accepts the seat document with the private
        // field and publishes the restart end without leaking it.
        let bus = Bus {
            hub: hub.clone(),
            contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
        work::recover(&bus, &doc, &json!({})).await.unwrap();
        let after = hub.doc_get(&key).await.unwrap().unwrap().value;
        assert!(after.get("turn").is_none());
        let end = hub.fetch("t1-end").await.unwrap().unwrap();
        assert_eq!(end.body["phase"], "failed");
        assert_eq!(end.body["ending"]["kind"], "restart");
        assert_eq!(end.body["account"], "login");

        // A turn started by an older bridge (no private account field on `turn`):
        // falls back to the login's standing reading.
        let link = outage::Link::new(hub.clone(), Default::default());
        link.logins()
            .set_reading("login", &login, true, Some(usage_reading(LATER_FP, &at)));
        let bus = Bus {
            hub: hub.clone(),
            contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: Some(link),
        };
        let live = hub.doc_get(&key).await.unwrap().unwrap();
        let mut legacy = live.value;
        legacy["turn"] = json!({
            "id": BOUND_TURN, "end_id": "t2-end", "notes": ["one"], "binding": 1,
            "started_at": at, "prepared": {"session": "new"}, "start": start
        });
        hub.doc_update(&key, legacy, live.revision).await.unwrap();
        let doc = Arc::new(tokio::sync::Mutex::new(Record::unknown(name)));
        let handler = Handler::new(
            bus,
            cfg,
            doc,
            (BOUND_TURN.into(), BOUND_TURN.into()),
            Default::default(),
        );
        handler.confirmed.store(true, Ordering::Release);
        let sent = handler
            .send(&run_message(&p, "v3-binding-1"))
            .await
            .unwrap();
        let event = hub
            .fetch(sent["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.body["account"], LATER_FP);
        let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// With neither a turn account nor a standing reading — or a new turn
    /// forced to start with explicit absence even if an account signs in
    /// before send — no evt.roles.run is sent, a warning naming the turn id is
    /// logged, and the turn's end still goes out (hgl-ai#5247).
    #[tokio::test(start_paused = true)]
    async fn no_reading_at_all_sends_no_run_event_and_still_states_the_end() {
        use tracing::instrument::WithSubscriber;
        const LATER_FP: &str = "0123456789ab";
        let host = kit::testing::player::PLAYED_HOST;
        let user = accounts::own_user().unwrap();
        let login = Login {
            runtime: "codex".into(),
            user,
            login_dir: true,
        };
        for (bound, signed_out, forced_then_signed_in) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let paths = [PathBuf::from("../../contracts")];
            let p = Player::new(&paths).unwrap();
            let hub = p.connect(&p.identity("bridge"));
            let link = outage::Link::new(hub.clone(), Default::default());
            if signed_out {
                link.logins()
                    .set_reading("login", &login, true, Some(json!({"signed_in": false})));
            }
            let bus = Bus {
                hub: hub.clone(),
                contracts: Arc::new(Mutex::new(Contracts::built().unwrap())),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: Some(link.clone()),
            };
            let now = hub.clock().now();
            let at = utc_stamp(now);
            let (name, role, binding, example) = if bound {
                (
                    "worker.debug.demo.12",
                    "debugger",
                    json!({"number": 1, "host": host, "account": "login", "runtime": "codex",
                           "family": "gpt", "model": "model-a"}),
                    "v3-binding-1",
                )
            } else {
                (
                    "desk",
                    "designer",
                    json!({"host": host, "account": "login", "runtime": "codex",
                           "family": "gpt", "model": "model-a"}),
                    "v3-control-no-task",
                )
            };
            let cfg = SeatConfig {
                name: name.into(),
                role: role.into(),
                binding,
                text: String::new(),
            };
            let (env, body) = Draft::new("note.assign", json!({"text": "work"}))
                .id("one")
                .stamp("coordinator", hub.clock().as_ref());
            let note = Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            };
            let mut job = if bound {
                bound_job(&cfg, &format!("{at}-{host}-debug-demo-12-1"), &at)
            } else {
                Job::new(&cfg, &Value::Null, 1, &note, 1, now)
            };
            if forced_then_signed_in {
                job.with_account(None);
                assert_eq!(job.turn.get(accounts::TURN_ACCOUNT), Some(&Value::Null));
                // A different account signs in before evt.roles.run is sent.
                link.logins().set_reading(
                    "login",
                    &login,
                    true,
                    Some(usage_reading(LATER_FP, &at)),
                );
            }
            let key = seat::document(name);
            let seat_doc = if bound {
                json!({"seat": cfg.seat(), "repo": "demo", "issue": 12,
                       "bindings": [{"number": 1, "host": host, "account": "login", "model": "model-a"}],
                       "turn": job.turn})
            } else {
                json!({"seat": cfg.seat(), "serving": host, "turn": job.turn})
            };
            let rev = hub.doc_create(&key, seat_doc.clone()).await.unwrap();
            let doc = Arc::new(tokio::sync::Mutex::new(Record {
                name: key,
                revision: Some(rev),
                lease: None,
                writing: None,
                value: seat_doc,
            }));
            let handler = Handler::new(
                bus.clone(),
                cfg.clone(),
                doc.clone(),
                (job.id.clone(), job.id.clone()),
                Default::default(),
            );
            if bound {
                handler.confirmed.store(true, Ordering::Release);
            }
            let result = json!({
                "outcome": "clean",
                "messages": [
                    run_message(&p, example),
                    {"kind": "evt.roles.done", "body": {"text": "Finished."}},
                ],
                "run": {"session": "model-a-[seat]", "result_ok": true},
            });

            let captured = Arc::new(Mutex::new(Vec::new()));
            let sink = captured.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || LogBuf(sink.clone()))
                .with_ansi(false)
                .finish();
            let out = role_service::finish_result(&job, &handler, result)
                .with_subscriber(subscriber)
                .await
                .unwrap();
            assert_eq!(out.outcome, "clean");
            assert!(out.ending.is_none());

            let logged = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
            assert!(logged.contains(&job.id), "missing turn id in log: {logged}");

            let runs: Vec<_> = p
                .hub
                .stored()
                .into_iter()
                .filter(|s| s.subject == "evt.roles.run")
                .collect();
            assert!(runs.is_empty(), "evt.roles.run must not be sent");
            let dones: Vec<_> = p
                .hub
                .stored()
                .into_iter()
                .filter(|s| s.subject == "evt.roles.done")
                .collect();
            assert_eq!(dones.len(), 1);

            // The turn's end still goes out.
            if bound {
                assert!(
                    work::finish(&bus, &doc, (&job.id, &job.id), &out, false)
                        .await
                        .unwrap()
                );
            } else {
                let dir = tempfile::tempdir().unwrap();
                let mut seat_rt = SeatRt {
                    unread: Default::default(),
                    ends: Default::default(),
                    held: None,
                    keeper: None,
                    renewed: false,
                    done: None,
                    known: Default::default(),
                    desk: Default::default(),
                    cfg,
                    _lock: lock::SeatLocks::default()
                        .serve(dir.path(), "desk")
                        .unwrap()
                        .unwrap(),
                    activity: Activity::default(),
                    said: None,
                    doc,
                    topics: BTreeMap::new(),
                    inbox: Box::pin(futures::stream::empty()),
                    replays: requests::Replays::new(),
                    owed: Default::default(),
                    gather: Default::default(),
                    pending: VecDeque::new(),
                    running: Some(RunningTurn {
                        id: job.id.clone(),
                        job: job.id.clone(),
                        delivery: Some(Delivery::detached(note)),
                        mend: None,
                        more: Vec::new(),
                        topic: None,
                        claims: None,
                        login: json!("login"),
                        moved: false,
                        decision: mpsc::channel(1).0,
                        warning: Default::default(),
                        ending: false,
                    }),
                    retiring: false,
                };
                seat_rt.finish(&bus, Ok(out)).await.unwrap();
            }
            let end_id = job.turn["end_id"].as_str().unwrap();
            let end = hub.fetch(end_id).await.unwrap().unwrap();
            assert_eq!(end.env.kind, "evt.bridge.turn");
            assert_eq!(end.body["phase"], "ended");
            assert_eq!(end.body["outcome"], "clean");
            assert_eq!(end.body["started_at"], at);
        }
    }

    /// Whatever roles wrote in `account` (wrong fingerprint, invalid string,
    /// null, or omitted) is replaced from the turn before checking evt.roles.run
    /// (hgl-ai#5247).
    #[tokio::test(start_paused = true)]
    async fn a_value_that_roles_wrote_in_run_account_is_replaced_before_checking() {
        const FP: &str = "5e1f0c2a9b77";
        let (mut p, mut handler) = relay("designer");
        handler.cfg.binding["runtime"] = json!("codex");
        handler.cfg.binding["host"] = json!(kit::testing::player::PLAYED_HOST);
        handler.doc.lock().await.value["turn"][accounts::TURN_ACCOUNT] = json!(FP);
        for supplied in [
            Some(json!("deadbeef0000")),
            Some(json!("not-a-valid-fingerprint")),
            Some(Value::Null),
            None,
        ] {
            let mut message = run_message(&p, "v3-control-no-task");
            match &supplied {
                Some(v) => message["body"]["account"] = v.clone(),
                None => {
                    message["body"].as_object_mut().unwrap().remove("account");
                }
            }
            let sent = handler.send(&message).await.unwrap();
            let id = sent["id"].as_str().unwrap();
            let event = handler.bus.hub.fetch(id).await.unwrap().unwrap();
            assert_eq!(event.body["account"], FP, "{supplied:?}");
            let errors = p.contracts.check("evt.roles.run.v2", &event.to_json());
            assert!(errors.is_empty(), "{errors:?}");
        }
        // Other contract violations are still refused after filling `account`.
        let mut bad = run_message(&p, "v3-control-no-task");
        bad["body"]["at"] = json!("not-a-stamp");
        let err = handler.send(&bad).await.unwrap_err().to_string();
        assert_eq!(err, "the body breaks the contract evt.roles.run.v2");
    }

    #[tokio::test(start_paused = true)]
    async fn all_question_variants_need_the_thread_id() {
        let (p, handler) = relay("designer");
        let (examples, _) = p.contracts.examples("evt.roles.question.v1").unwrap();
        for kind in ["ask", "message", "withdraw"] {
            let body = as_a_role_says(&examples, kind);
            let mut message = json!({"kind":"evt.roles.question","body":body});
            assert!(handler.send(&message).await.is_err());
            message["about"] = json!({"ask":"not-a-thread"});
            assert!(handler.send(&message).await.is_err());
            message["about"]["ask"] = json!("q-1234abcd");
            handler.send(&message).await.unwrap();
            assert_eq!(
                handler.doc.lock().await.value["asks"]
                    .as_array()
                    .unwrap()
                    .len(),
                usize::from(kind != "withdraw")
            );
        }
    }

    /// Only the owner starts a conversation (`c-`): a role replies in it, and
    /// asks and withdraws in a question alone (hgl-ai#3867).
    #[tokio::test(start_paused = true)]
    async fn a_message_may_name_a_conversation_and_an_ask_or_a_withdrawal_may_not() {
        let (mut p, handler) = relay("controller");
        let (examples, _) = p.contracts.examples("evt.roles.question.v1").unwrap();
        for kind in ["ask", "message", "withdraw"] {
            let body = as_a_role_says(&examples, kind);
            let message = |thread: &str| json!({"kind":"evt.roles.question","body":body,"about":{"ask":thread}});
            for bad in ["c-1234abc", "c-1234abcg", "c-1234abcd5", "d-1234abcd"] {
                let refused = handler.send(&message(bad)).await.unwrap_err();
                assert_eq!(refused.to_string(), "invalid thread", "{kind} {bad}");
            }
            let sent = handler.send(&message("c-1234abcd")).await;
            assert_eq!(sent.is_ok(), kind == "message", "{kind}");
        }
        let stored = p.hub.stored();
        assert_eq!(stored.len(), 1);
        let said = stored[0].decode().unwrap();
        assert_eq!(said.env.about.unwrap().ask.as_deref(), Some("c-1234abcd"));
        assert_eq!(said.body["type"], "message");
        // It waits for nothing: no ask is open.
        let doc = handler.doc.lock().await.value.clone();
        assert!(bindings::list(&doc, "asks").is_empty());
        assert!(bindings::list(&doc, "events").is_empty());
        let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// The write that saves a run's draft can stand though its reply is lost.
    /// A replay may send it, so the caller is not told that nothing went.
    #[tokio::test(start_paused = true)]
    async fn a_run_whose_saved_draft_is_not_confirmed_is_unknown() {
        let (p, handler) = relay("designer");
        let name = handler.doc.lock().await.name.clone();
        p.hub.cut(&name, 0);
        let (examples, _) = p.contracts.examples("cmd.roles.turn.v3").unwrap();
        let send = &examples
            .iter()
            .find(|e| e.file.ends_with("assign.json"))
            .unwrap()
            .value["result"]["messages"][0];
        let reply = relay_reply(&json!({"send":send}), handler.send(send).await);
        assert!(reply["unknown"].is_string(), "{reply}");
        assert!(p.hub.sent_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_debug_or_tests_ask_requires_its_task_before_journaling() {
        let (p, handler) = relay("designer");
        let (examples, _) = p.contracts.examples("evt.roles.asked.v1").unwrap();
        for example in examples {
            let mut message = json!({"kind":"evt.roles.asked","body":example.value["body"]});
            for about in [
                json!({}),
                json!({"issue":12}),
                json!({"repo":"demo"}),
                json!({"repo":"demo","issue":0}),
            ] {
                message["about"] = about;
                assert!(handler.send(&message).await.is_err());
            }
            message["about"] = json!({"repo":"demo","issue":12});
            handler.send(&message).await.unwrap();
        }
        let doc = handler.doc.lock().await;
        let asks = doc.value["asks"].as_array().unwrap();
        assert!(
            asks.iter()
                .all(|a| a["task"] == json!({"repo":"demo","issue":12}))
        );
        assert_eq!(asks.len(), p.hub.stored().len());
    }

    fn question() -> Value {
        json!({"kind":"evt.roles.question","about":{"ask":"q-0123abcd"},
            "body":{"type":"ask","priority":"p2","title":"Check","question":"Continue?"}})
    }

    #[tokio::test(start_paused = true)]
    async fn retrying_an_uncertain_role_event_uses_the_original_id() {
        for cut in ["authorize", "publish", "settle"] {
            for message in [
                question(),
                json!({"kind":"evt.roles.asked","about":{"repo":"demo","issue":12},
                    "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}}),
                json!({"kind":"evt.roles.asked","about":{"repo":"demo","issue":12},
                    "body":{"ask":"tests","build":"20261218-164657-83181b","text":"Cover"}}),
            ] {
                let (p, handler) = relay("designer");
                let key = handler.doc.lock().await.name.clone();
                match cut {
                    "authorize" => p.hub.cut(&key, 1),
                    "settle" => p.hub.cut(&key, 2),
                    _ => p.hub.cut(message["kind"].as_str().unwrap(), 0),
                }
                let reply = relay_reply(&json!({"send":message}), handler.send(&message).await);
                let staged = handler.doc.lock().await.value.clone();
                let id = staged["events"][0]["id"].as_str().unwrap();
                let error = reply["error"].as_str().unwrap();
                assert!(error.contains("unknown") && error.contains(id));
                assert_eq!(p.hub.stored().len(), usize::from(cut == "settle"));
                assert_eq!(handler.send(&message).await.unwrap()["id"], id);
                let saved = handler.doc.lock().await.value.clone();
                assert_eq!(saved["asks"], staged["asks"]);
                assert_eq!(saved["asks"].as_array().unwrap().len(), 1);
                assert!(saved.get("events").is_none());
                assert_eq!(p.hub.sent_calls().len(), 1);
                assert_eq!(p.hub.stored()[0].decode().unwrap().env.id, id);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_denied_publication_is_refused_only_after_rollback() {
        for cut in [false, true] {
            let (_, mut handler) = relay("designer");
            let (hub, _) = kit::hub::memory::MemoryHub::scripted();
            hub.unit("bridge", "bridge", true);
            handler.bus.hub = Arc::new(hub.connect("bridge.first"));
            handler.doc.lock().await.value["serving"] = json!("first");
            let other = json!({"id":"other","kind":"debug"});
            handler.doc.lock().await.value["asks"] = json!([other]);
            if cut {
                hub.cut(&handler.doc.lock().await.name, 2);
            }
            let reply = relay_reply(&json!({"send":question()}), handler.send(&question()).await);
            let staged = handler.doc.lock().await.value.clone();
            if cut {
                let id = staged["events"][0]["id"].as_str().unwrap();
                let error = reply["error"].as_str().unwrap();
                assert!(error.contains("unknown") && error.contains(id));
            } else {
                assert_eq!(reply["error"], "the hub did not carry out the command");
                assert_eq!(staged["asks"], json!([other]));
                assert!(staged.get("events").is_none());
            }
            hub.grant("bridge", "evt.roles.>");
            let reply = handler.send(&question()).await.unwrap();
            if cut {
                assert_eq!(reply["id"], staged["events"][0]["id"]);
            }
            let saved = handler.doc.lock().await.value.clone();
            assert_eq!(saved["asks"].as_array().unwrap().len(), 2);
            assert_eq!(saved["asks"][0], other);
            assert_eq!(hub.stored().len(), 1);
        }
    }

    /// The turn's mark is written with the draft and goes with it, and the bridge names the
    /// note that a message answers.
    #[tokio::test(start_paused = true)]
    async fn the_deputy_has_spoken_only_where_its_event_goes_out() {
        let (_, mut handler) = relay(deputy::ROLE);
        let (hub, _) = MemoryHub::scripted();
        hub.unit("bridge", "bridge", true);
        handler.bus.hub = Arc::new(hub.connect("bridge.first"));
        handler.doc.lock().await.value["serving"] = json!("first");
        let mut message = question();
        message["body"] = json!({"type":"message","text":"Yes.","note":"another"});
        assert!(handler.send(&message).await.is_err());
        let value = handler.doc.lock().await.value.clone();
        assert!(value["turn"].get("spoke").is_none());

        message["body"].as_object_mut().unwrap().remove("note");
        assert!(handler.send(&message).await.is_err());
        let value = handler.doc.lock().await.value.clone();
        assert_eq!(value["turn"]["spoke"], json!([]));

        hub.grant("bridge", "evt.roles.>");
        let sent = handler.send(&message).await.unwrap();
        let value = handler.doc.lock().await.value.clone();
        assert_eq!(value["turn"]["spoke"], json!([sent["id"]]));
        assert_eq!(hub.stored()[0].decode().unwrap().body["note"], "one");
    }

    /// The bridge names the note for each control seat, in a topic too, where one note alone
    /// started the turn. A role that names one is refused.
    #[tokio::test(start_paused = true)]
    async fn a_control_seats_message_names_the_one_note_of_its_turn() {
        let mut message = question();
        message["body"] = json!({"type":"message","text":"Yes."});
        for (notes, named) in [
            (json!(["one"]), Some("one")),
            (json!(["one", "two"]), None),
            (json!([]), None),
        ] {
            let (p, handler) = relay("designer");
            handler.doc.lock().await.value["turn"]["notes"] = notes;
            handler.send(&message).await.unwrap();
            let sent = p.hub.stored()[0].decode().unwrap();
            assert_eq!(sent.body.get("note").and_then(Value::as_str), named);
        }
        let (p, handler, about) = reader().await;
        handler.send(&message).await.unwrap();
        let sent = p.hub.stored()[0].decode().unwrap();
        assert_eq!(sent.body["note"], about["ask"]);

        for role in ["designer", "controller", deputy::ROLE] {
            let (p, handler) = relay(role);
            // Also the right one.
            let mut claims = message.clone();
            claims["body"]["note"] = json!("one");
            let refused = handler.send(&claims).await.unwrap_err();
            let why = "only the bridge names the note that started the turn";
            assert_eq!(refused.to_string(), why, "{role}");
            let asked = handler.send(&question()).await;
            if role == deputy::ROLE {
                // It asks back in a message.
                let why = asked.unwrap_err().to_string();
                assert!(why.contains("neither ask nor withdraw"), "{why}");
                assert!(p.hub.stored().is_empty());
                continue;
            }
            // By the contract only a message has one.
            let asked = p.hub.stored()[0].decode().unwrap();
            assert!(asked.body.get("note").is_none(), "{role}");
        }
    }

    /// Unit owner is to open the wake's thread by them (hgl-ai#5138), so they are the bridge's word alone.
    #[tokio::test(start_paused = true)]
    async fn a_message_of_a_wakes_turn_has_the_bridges_title_and_issue() {
        let mut message = question();
        message["about"]["ask"] = json!("c-1234abcd");
        message["body"] = json!({"type":"message","text":"Look."});
        let wake = |title: Option<&str>, issue: Option<&str>| deputy::Wake {
            title: title.map(str::to_owned),
            issue: issue.map(str::to_owned),
        };
        for (woken, title, issue) in [
            (
                Some(wake(Some("Rolled back"), Some("demo#12"))),
                Some("Rolled back"),
                Some("demo#12"),
            ),
            (
                Some(wake(Some("Rolled back"), None)),
                Some("Rolled back"),
                None,
            ),
            // The owner's words started the turn.
            (None, None, None),
        ] {
            let (mut p, mut handler) = relay(deputy::ROLE);
            handler.wake = woken;
            let sent = handler.send(&message).await.unwrap();
            assert_eq!(handler.send(&message).await.unwrap(), sent);
            assert_eq!(p.hub.stored().len(), 1);
            let body = p.hub.stored()[0].decode().unwrap().body;
            assert_eq!(body.get("title").and_then(Value::as_str), title);
            assert_eq!(body.get("issue").and_then(Value::as_str), issue);
            assert_eq!(body["note"], "one");
            let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_role_that_writes_a_messages_title_or_issue_is_refused() {
        let why = "only the bridge writes the title and the issue of a message";
        let mut message = question();
        for role in ["designer", deputy::ROLE] {
            for (key, value) in [("title", "Rolled back"), ("issue", "demo#12")] {
                let (p, mut handler) = relay(role);
                // Also the right one.
                handler.wake = (role == deputy::ROLE).then(|| deputy::Wake {
                    title: Some("Rolled back".into()),
                    issue: Some("demo#12".into()),
                });
                message["body"] = json!({"type":"message","text":"Look.",key:value});
                let refused = handler.send(&message).await.unwrap_err();
                assert_eq!(refused.to_string(), why, "{role} {key}");
                assert!(p.hub.stored().is_empty());
            }
        }
        // A worker's too.
        let (p, handler) = bound_relay().await;
        prepare(&handler).await;
        message["body"] = json!({"type":"message","text":"Look.","title":"Mine"});
        let refused = handler.send(&message).await.unwrap_err();
        assert_eq!(refused.to_string(), why);
        assert!(p.hub.stored().is_empty());
    }

    /// What `hgl-ai act` gives the bridge: each act of the contract, with no note.
    fn proposals(p: &Player) -> Vec<Value> {
        let (examples, _) = p.contracts.examples("evt.roles.proposed.v1").unwrap();
        let bare = |e: &kit::testing::player::Example| {
            let mut body = e.value["body"].clone();
            body.as_object_mut().unwrap().remove("note");
            json!({"kind":"evt.roles.proposed","about":{"ask":"c-1234abcd"},"body":body})
        };
        examples.iter().map(bare).collect()
    }

    /// Each act goes out once, with the note of the turn, by the contract.
    #[tokio::test(start_paused = true)]
    async fn a_proposal_names_the_note_of_its_turn_and_goes_out_once() {
        let (mut p, mut handler) = relay(deputy::ROLE);
        handler.thread = Some("c-1234abcd".into());
        let proposals = proposals(&p);
        assert!(!proposals.is_empty());
        for (n, message) in proposals.iter().enumerate() {
            let sent = handler.send(message).await.unwrap();
            assert_eq!(handler.send(message).await.unwrap(), sent);
            let stored = p.hub.stored();
            assert_eq!(stored.len(), n + 1);
            let event = stored[n].decode().unwrap();
            assert_eq!(sent["id"], json!(event.env.id));
            assert_eq!(event.env.role.as_deref(), Some(deputy::ROLE));
            assert_eq!(event.env.about.unwrap().ask.as_deref(), Some("c-1234abcd"));
            let mut body = message["body"].clone();
            body["note"] = json!("one");
            assert_eq!(event.body, body);
        }
        assert!(handler.said().spoke);
        let doc = handler.doc.lock().await.value.clone();
        assert!(bindings::list(&doc, "asks").is_empty());
        assert!(bindings::list(&doc, "events").is_empty());
        let spoke = bindings::list(&doc["turn"], "spoke");
        assert_eq!(spoke.len(), proposals.len());
        let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// The contract leaves other fields open: one that a question has is no ask here.
    #[tokio::test(start_paused = true)]
    async fn a_proposal_with_the_type_of_an_ask_keeps_the_receipts_of_its_thread() {
        let (p, mut handler) = relay(deputy::ROLE);
        handler.thread = Some("c-1234abcd".into());
        let mut proposals = proposals(&p);
        proposals.truncate(2);
        proposals[1]["body"]["type"] = json!("ask");
        let mut sent = Vec::new();
        for message in &proposals {
            sent.push(handler.send(message).await.unwrap());
        }
        for (message, first) in proposals.iter().zip(&sent) {
            assert_eq!(handler.send(message).await.unwrap(), *first);
        }
        assert_eq!(p.hub.stored().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proposal_with_a_note_or_for_another_thread_is_refused() {
        let (p, mut handler) = relay(deputy::ROLE);
        let message = proposals(&p).remove(0);
        // The turn's note is in no thread.
        assert!(handler.send(&message).await.is_err());
        handler.thread = Some("c-1234abcd".into());
        // Also the right one.
        for note in ["one", "another"] {
            let mut claims = message.clone();
            claims["body"]["note"] = json!(note);
            let refused = handler.send(&claims).await.unwrap_err();
            let why = "only the bridge names the note that started the turn";
            assert_eq!(refused.to_string(), why, "{note}");
        }
        let mut foreign = message.clone();
        for about in [
            json!({"ask":"c-1234abce"}),
            json!({"ask":"q-1234abcd"}),
            json!({}),
        ] {
            foreign["about"] = about;
            let refused = handler.send(&foreign).await.unwrap_err();
            let why = "a proposal goes to the thread of this turn's note: c-1234abcd";
            assert_eq!(refused.to_string(), why, "{foreign}");
        }
        // Two notes: which one asked is not known.
        handler.doc.lock().await.value["turn"]["notes"] = json!(["one", "two"]);
        assert!(handler.send(&message).await.is_err());
        assert!(p.hub.stored().is_empty());
        assert!(!handler.said().spoke);
    }

    #[tokio::test(start_paused = true)]
    async fn no_role_but_the_deputy_proposes() {
        for role in [
            "implementor",
            "reviewer",
            "debugger",
            "test-writer",
            "pin-updater",
            "controller",
            "architect",
            "designer",
            "triage",
        ] {
            let (p, mut handler) = relay(role);
            handler.thread = Some("c-1234abcd".into());
            let refused = handler.send(&proposals(&p).remove(0)).await.unwrap_err();
            let why = refused.to_string();
            assert!(why.ends_with("may not send evt.roles.proposed"), "{why}");
            assert!(p.hub.stored().is_empty(), "{role}");
        }
    }

    /// The hub's acknowledgement is lost: the same proposal again has the first one's id.
    #[tokio::test(start_paused = true)]
    async fn an_uncertain_proposal_is_sent_again_under_its_id() {
        let (p, mut handler) = relay(deputy::ROLE);
        handler.thread = Some("c-1234abcd".into());
        let message = proposals(&p).remove(0);
        p.hub.cut("evt.roles.proposed", 0);
        let error = handler.send(&message).await.unwrap_err();
        assert!(error.is::<requests::Unknown>(), "{error:#}");
        let id = handler.doc.lock().await.value["events"][0]["id"].clone();
        assert_eq!(handler.send(&message).await.unwrap()["id"], id);
        assert_eq!(p.hub.stored().len(), 1);
        assert_eq!(json!(p.hub.stored()[0].decode().unwrap().env.id), id);
        assert!(handler.doc.lock().await.value.get("events").is_none());
    }

    /// A stop came between the draft of the only message and its publication. What follows
    /// the turn is decided once a replay has sent the draft, or the hub has refused it.
    #[tokio::test(start_paused = true)]
    async fn a_restart_decides_a_deputys_death_after_its_drafts_are_settled() {
        for published in [false, true] {
            let (_, mut handler) = relay(deputy::ROLE);
            let (hub, _) = MemoryHub::scripted();
            hub.unit("bridge", "bridge", true);
            handler.bus.hub = Arc::new(hub.connect("bridge.first"));
            let (seat, id) = (handler.cfg.seat(), handler.turn.clone());
            let key = {
                let mut doc = handler.doc.lock().await;
                doc.value["serving"] = json!("first");
                let turn = &mut doc.value["turn"];
                let at = turn["started_at"].clone();
                turn["answers"] = json!([]);
                turn["start"] = json!({"phase":"started","id":id,"host":"first","seat":seat,
                    "role":deputy::ROLE,"family":"gpt","started_at":at,"can_write":false,
                    "notes":[{"id":"one"}]});
                turn["notice"] = json!({"note":"one","seat":seat,"kind":"note.said",
                    "sender":"owner","state":"taken"});
                doc.name.clone()
            };
            let end = json!({"kind":"turn","turn":id});
            let note = json!({"note":"one","seat":seat,"end":end});
            let writer = &handler.bus.hub;
            writer
                .doc_create("doc.bridge.note.one", note)
                .await
                .unwrap();
            hub.cut(&key, 1); // The draft is written, and nothing after it.
            let mut message = question();
            message["body"] = json!({"type":"message","text":"Yes."});
            let error = handler.send(&message).await.unwrap_err();
            assert!(error.is::<requests::Unknown>());

            let mut doc = handler.bus.record(&handler.doc).await.unwrap();
            let mut activity = Activity::default();
            let done = completion::recover(&handler.bus, &mut doc, None, &mut activity, None).await;
            assert!(done.unwrap());
            assert!(doc.value.get("turn").is_none() && doc.value.get("again").is_none());
            assert!(doc.value["turns"][0].get("died").is_none());
            assert!(deputy::keeps(&doc.value, "one"));
            let event = events::pending(&doc.value).unwrap().remove(0);
            drop(doc);

            if published {
                hub.grant("bridge", "evt.roles.>");
            }
            let name = &handler.cfg.name;
            let replay = event.replay(&handler.bus, &handler.doc, name).await;
            let refused = matches!(replay.unwrap(), events::Replay::Refused);
            assert_eq!(refused, !published);
            let mut doc = handler.doc.lock().await;
            let mut next = doc.value.clone();
            let over = deputy::resolve(&mut next);
            assert_eq!(over.len(), usize::from(published));
            assert_eq!(deputy::owed(&next, "one").is_some(), !published);
            doc.save(&handler.bus, next).await.unwrap();
            completion::publish_owed(&handler.bus, &mut doc)
                .await
                .unwrap();
            let told = hub.stored().into_iter().map(|s| s.decode().unwrap());
            let told: Vec<_> = told.filter(|m| m.body.get("reason").is_some()).collect();
            assert_eq!(told.len(), usize::from(published));
            assert!(doc.value["turns"][0].get("untold").is_none());
        }
    }

    async fn interrupted_refusal() -> (MemoryHub, Handler, String, String) {
        let (_, mut handler) = relay("designer");
        let (hub, _) = MemoryHub::scripted();
        hub.unit("bridge", "bridge", true);
        handler.bus.hub = Arc::new(hub.connect("bridge.first"));
        let mut doc = handler.doc.lock().await;
        doc.value["serving"] = json!("first");
        let key = doc.name.clone();
        drop(doc);
        hub.cut(&key, 2); // Interrupt rollback of the first denial.
        let error = handler.send(&question()).await.unwrap_err();
        let id = error.downcast_ref::<requests::Unknown>().unwrap().0.clone();
        drop(handler.bus.record(&handler.doc).await.unwrap());
        (hub, handler, key, id)
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_needs_publication_evidence_after_another_retry_settles() {
        for published in [false, true] {
            let (hub, handler, key, id) = interrupted_refusal().await;
            let message = question();
            let prepare = hub.gate(&format!("get:{key}"));
            let retry = handler.send(&message);
            tokio::pin!(retry);
            tokio::select! {
                result = &mut retry => panic!("missed prepare: {result:?}"),
                () = prepare.reached() => {}
            }
            if published {
                hub.grant("bridge", "evt.roles.>");
                assert_eq!(handler.send(&message).await.unwrap()["id"], id);
            } else {
                assert_eq!(
                    relay_reply(&json!({"send":message}), handler.send(&message).await)["error"],
                    "event publication refused"
                );
            }
            assert!(handler.doc.lock().await.value.get("events").is_none());
            prepare.open();
            if published {
                assert_eq!(retry.await.unwrap()["id"], id);
            } else {
                let error = retry.await.unwrap_err();
                assert_eq!(error.downcast_ref::<requests::Unknown>().unwrap().0, id);
            }
            assert_eq!(hub.stored().len(), usize::from(published));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_publish_phase_cannot_send_after_refusal() {
        for legacy in [false, true] {
            stale_publish_after_refusal(legacy).await;
        }
    }

    async fn stale_publish_after_refusal(legacy: bool) {
        let (hub, handler, key, id) = interrupted_refusal().await;
        if legacy {
            fill_legacy_seat(&handler).await;
        }
        let message = question();

        let read = format!("get:{key}");
        hub.gate(&read).open(); // The first retry's prepare phase.
        hub.gate(&read).open(); // Check the seat before recording authorization.
        hub.gate(&read).open(); // Confirm the proposal against the seat.
        let publish = hub.gate(&read);
        let first = handler.send(&message);
        tokio::pin!(first);
        tokio::select! {
            result = &mut first => panic!("missed publish phase: {result:?}"),
            () = publish.reached() => {}
        }
        assert_eq!(
            relay_reply(&json!({"send":message}), handler.send(&message).await)["error"],
            "event publication refused"
        );
        let refused = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(refused.value["asks"], json!([]));
        assert!(refused.value.get("events").is_none());
        hub.grant("bridge", "evt.roles.>");
        publish.open();
        let error = first.await.unwrap_err();
        assert_eq!(error.downcast_ref::<requests::Unknown>().unwrap().0, id);
        assert!(hub.sent_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_denial_cannot_settle_a_newer_authorization() {
        for legacy in [false, true] {
            old_denial_after_newer_authorization(legacy).await;
        }
    }

    async fn old_denial_after_newer_authorization(legacy: bool) {
        let (hub, handler, key, id) = interrupted_refusal().await;
        if legacy {
            fill_legacy_seat(&handler).await;
        }
        let message = question();
        let read = format!("get:{key}");
        hub.gate(&read).open(); // The first retry's prepare phase.
        hub.gate(&read).open(); // Authorization checks the seat.
        hub.gate(&read).open(); // Confirmation checks the seat again.
        let first_publish = hub.gate(&read);
        let first = handler.send(&message);
        tokio::pin!(first);
        tokio::select! {
            result = &mut first => panic!("missed first publish phase: {result:?}"),
            () = first_publish.reached() => {}
        }

        hub.gate(&read).open(); // The second retry's prepare phase.
        hub.gate(&read).open(); // Authorization checks the seat.
        hub.gate(&read).open(); // Confirmation checks the seat again.
        let second_publish = hub.gate(&read);
        let second = handler.send(&message);
        tokio::pin!(second);
        tokio::select! {
            result = &mut second => panic!("missed second publish phase: {result:?}"),
            () = second_publish.reached() => {}
        }
        first_publish.open();
        let error = first.await.unwrap_err();
        assert_eq!(error.downcast_ref::<requests::Unknown>().unwrap().0, id);
        assert_eq!(handler.doc.lock().await.value["asks"][0]["event_id"], id);

        hub.grant("bridge", "evt.roles.>");
        second_publish.open();
        assert_eq!(second.await.unwrap()["id"], id);
        assert_eq!(hub.sent_calls(), vec![("evt.roles.question".into(), id)]);
    }

    #[tokio::test(start_paused = true)]
    async fn refreshing_the_lease_does_not_supersede_a_replay_denial() {
        let (hub, handler, key, _) = interrupted_refusal().await;
        let message = question();
        let read = format!("get:{key}");
        hub.gate(&read).open(); // Prepare.
        hub.gate(&read).open(); // Authorization checks the seat.
        hub.gate(&read).open(); // Confirmation checks the seat again.
        let publish = hub.gate(&read);
        let replay = handler.send(&message);
        tokio::pin!(replay);
        tokio::select! {
            result = &mut replay => panic!("missed publish phase: {result:?}"),
            () = publish.reached() => {}
        }

        let dir = tempfile::tempdir().unwrap();
        let mut seat = SeatRt {
            unread: Default::default(),
            ends: Default::default(),
            held: None,
            keeper: None,
            renewed: false,
            done: None,
            known: Default::default(),
            desk: Default::default(),
            cfg: handler.cfg.clone(),
            _lock: lock::SeatLocks::default()
                .serve(dir.path(), "desk")
                .unwrap()
                .unwrap(),
            activity: Activity::default(),
            said: None,
            doc: handler.doc.clone(),
            topics: BTreeMap::new(),
            inbox: Box::pin(futures::stream::empty()),
            replays: requests::Replays::new(),
            owed: Default::default(),
            gather: Default::default(),
            pending: VecDeque::new(),
            running: None,
            retiring: false,
        };
        let before = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        seat.refresh(&handler.bus).await.unwrap();
        let refreshed = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert!(refreshed.revision > before.revision);
        assert_eq!(refreshed.value, before.value);

        publish.open();
        assert_eq!(
            relay_reply(&json!({"send":question()}), replay.await)["error"],
            "event publication refused"
        );
        let retired = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(retired.value["asks"], json!([]));
        assert!(retired.value.get("events").is_none());
        assert!(hub.sent_calls().is_empty());
    }

    async fn fill_legacy_seat(handler: &Handler) -> (usize, Revision) {
        let mut doc = handler.doc.lock().await;
        let mut legacy = doc.value.clone();
        legacy["events"][0]
            .as_object_mut()
            .unwrap()
            .remove("authorization");
        legacy["padding"] = json!("");
        let limit = kit::hub::nats::MAX_DOC_BYTES - 64;
        let size = serde_json::to_vec(&legacy).unwrap().len();
        legacy["padding"] = json!("a".repeat(limit - size));
        doc.save(&handler.bus, legacy).await.unwrap();
        (limit, doc.revision.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn replay_of_a_full_legacy_seat_does_not_grow_the_document() {
        for marked in [false, true] {
            let (hub, handler, key, id) = interrupted_refusal().await;
            if !marked {
                let mut doc = handler.doc.lock().await;
                let mut next = doc.value.clone();
                next["events"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("publishing");
                doc.save(&handler.bus, next).await.unwrap();
            }
            let (limit, filled) = fill_legacy_seat(&handler).await;
            hub.grant("bridge", "evt.roles.>");
            assert_eq!(handler.send(&question()).await.unwrap()["id"], id);
            let writes = hub.writes();
            let mut replay = writes
                .iter()
                .filter(|write| write.name == key && write.revision > filled);
            let settled = replay.next().unwrap();
            assert!(settled.value.get("events").is_none());
            assert!(serde_json::to_vec(&settled.value).unwrap().len() < limit);
            assert!(replay.next().is_none());
            assert_eq!(settled.value["asks"][0]["event_id"], id);
            assert_eq!(hub.sent_calls(), vec![("evt.roles.question".into(), id)]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn remote_replay_of_a_full_legacy_seat_survives_refresh_before_the_sender_reads() {
        let (hub, handler, key, id) = interrupted_refusal().await;
        // Use the same length as the original host so the test stays at the boundary.
        let successor = Bus {
            hub: Arc::new(hub.connect("bridge.other")),
            contracts: handler.bus.contracts.clone(),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        fill_legacy_seat(&handler).await;
        let mut doc = handler.doc.lock().await;
        let mut claimed = doc.value.clone();
        claimed["serving"] = json!("other");
        doc.save(&successor, claimed).await.unwrap();
        let event = events::pending(&doc.value).unwrap().pop().unwrap();
        drop(doc);
        hub.grant("bridge", "evt.roles.>");

        let mailbox = "put:doc.bridge.replay.first";
        hub.gate(mailbox).open(); // Prepare reply.
        let publish = hub.gate(mailbox);
        let replay = event.replay(&successor, &handler.doc, "desk");
        let sender = requests::serve_replays(handler.bus.clone());
        tokio::pin!(replay, sender);
        tokio::select! {
            result = &mut replay => panic!("missed publish request: {result:?}"),
            result = &mut sender => panic!("sender stopped: {result:?}"),
            () = publish.reached() => {}
        }
        let dir = tempfile::tempdir().unwrap();
        let mut seat = SeatRt {
            unread: Default::default(),
            ends: Default::default(),
            held: None,
            keeper: None,
            renewed: false,
            done: None,
            known: Default::default(),
            desk: Default::default(),
            cfg: handler.cfg.clone(),
            _lock: lock::SeatLocks::default()
                .serve(dir.path(), "desk")
                .unwrap()
                .unwrap(),
            activity: Activity::default(),
            said: None,
            doc: handler.doc.clone(),
            topics: BTreeMap::new(),
            inbox: Box::pin(futures::stream::empty()),
            replays: requests::Replays::new(),
            owed: Default::default(),
            gather: Default::default(),
            pending: VecDeque::new(),
            running: None,
            retiring: false,
        };
        let before = successor.hub.doc_get(&key).await.unwrap().unwrap();
        seat.refresh(&successor).await.unwrap();
        let refreshed = successor.hub.doc_get(&key).await.unwrap().unwrap();
        assert!(refreshed.revision > before.revision);
        assert_eq!(refreshed.value, before.value);
        publish.open();
        tokio::select! {
            result = &mut replay => assert!(matches!(result.unwrap(), events::Replay::Published)),
            result = &mut sender => panic!("sender stopped: {result:?}"),
        }
        assert_eq!(hub.sent_calls(), vec![("evt.roles.question".into(), id)]);
    }

    #[tokio::test(start_paused = true)]
    async fn incompatible_senders_and_holders_do_not_prepare_role_event_replay() {
        let (p, handler) = relay("designer");
        let key = handler.doc.lock().await.name.clone();
        p.hub.cut(&key, 1); // Stage before attempting authorization.
        assert!(
            handler
                .send(&question())
                .await
                .unwrap_err()
                .is::<requests::Unknown>()
        );
        let mut doc = handler.bus.record(&handler.doc).await.unwrap();
        let mut next = doc.value.clone();
        next["serving"] = json!("second");
        doc.save(&handler.bus, next).await.unwrap();
        let before = doc.revision;
        let event = events::pending(&doc.value).unwrap().pop().unwrap();
        drop(doc);
        let owner = Bus {
            hub: p.connect("bridge.second"),
            contracts: handler.bus.contracts.clone(),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let sender = &handler.bus;
        let mailbox = format!("doc.bridge.replay.{}", sender.hub.host().unwrap());
        let legacy_sender = async {
            let mut inbox = sender.hub.doc_watch(&mailbox).await.unwrap();
            let mut request = inbox.next().await.unwrap().unwrap();
            let entry = request
                .value
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap();
            assert_eq!(entry["request"]["prepare"], true);
            assert_eq!(entry["request"]["event"], event.id);
            *entry = json!({"reply":{"event":event.id},"until":entry["until"]});
            sender
                .hub
                .doc_update(&mailbox, request.value, request.revision)
                .await
                .unwrap();
            p.hub
                .until(|hub| {
                    hub.writes().iter().any(|write| {
                        write.name == mailbox
                            && write.value.as_object().is_some_and(|entries| {
                                entries
                                    .values()
                                    .any(|entry| entry["request"]["revision"].is_u64())
                            })
                    })
                })
                .await;
        };
        let result = tokio::select! {
            result = event.replay(&owner, &handler.doc, "desk") => result,
            () = legacy_sender => panic!("holder authorized publication after a legacy prepare reply"),
        };
        assert_eq!(
            result.unwrap_err().to_string(),
            "event replay protocol unavailable"
        );

        let legacy_holder = requests::exchange(
            &owner,
            &event.sender,
            "desk",
            json!({"event":event.id,"prepare":true}),
        );
        tokio::select! {
            result = legacy_holder => assert_eq!(result.unwrap(), Value::Null),
            result = requests::serve_replays(sender.clone()) => panic!("sender stopped: {result:?}"),
        }
        let live = sender.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(Some(live.revision), before);
        assert_eq!(live.value["events"][0]["publishing"], false);
        assert!(p.hub.sent_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn replay_cannot_publish_after_a_committed_rollback_loses_its_reply() {
        let (_, mut handler) = relay("designer");
        let (hub, _) = kit::hub::memory::MemoryHub::scripted();
        hub.unit("bridge", "bridge", true);
        handler.bus.hub = Arc::new(hub.connect("bridge.first"));
        handler.doc.lock().await.value["serving"] = json!("first");
        let name = handler.doc.lock().await.name.clone();
        let message = question();
        // Staging creates the document. Let authorization finish, then
        // drop the rollback's reply, leaving the cached draft.
        hub.gate(&format!("wrote:{name}")).open();
        let rollback = hub.gate(&format!("wrote:{name}"));
        tokio::select! {
            result = handler.send(&message) => panic!("rollback did not stop: {result:?}"),
            () = rollback.reached() => {}
        }
        let live = handler.bus.hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(live.value["asks"], json!([]));
        assert!(live.value.get("events").is_none());
        let old = events::pending(&handler.doc.lock().await.value)
            .unwrap()
            .pop()
            .unwrap();
        hub.grant("bridge", "evt.roles.>");
        let _ = old.replay(&handler.bus, &handler.doc, "desk").await;
        assert!(hub.sent_calls().is_empty());
        let retry = handler.send(&message).await.unwrap();
        assert_ne!(retry["id"], old.id);
        assert_eq!(hub.stored().len(), 1);
        assert_eq!(hub.stored()[0].decode().unwrap().env.id, retry["id"]);
    }

    async fn interrupted_update(handler: &Handler) -> (Revision, Value) {
        let doc = handler.doc.lock().await;
        (
            doc.revision.unwrap(),
            doc.writing.as_ref().unwrap().value.clone(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn lost_write_replies_preserve_the_ask_across_retry_refresh_and_finish() {
        for (stage, delayed) in [(true, false), (false, false), (true, true), (false, true)] {
            for next in ["retry", "refresh", "finish"] {
                let (p, mut handler) = relay("designer");
                let bus = &handler.bus;
                let now = bus.hub.clock().now();
                handler.cfg.binding = json!({"host":kit::testing::player::PLAYED_HOST,
                    "account":"login","runtime":"codex","family":"gpt","model":"model-a"});
                let (env, body) = Draft::new("note.assign", json!({}))
                    .stamp("coordinator", bus.hub.clock().as_ref());
                let note = Message {
                    env,
                    body,
                    place: kit::Place::new("notes", 1),
                };
                let job = Job::new(&handler.cfg, &Value::Null, 1, &note, 1, now);
                handler.turn = job.id.clone();
                let mut doc = handler.doc.lock().await;
                doc.value["turn"] = job.turn;
                // Only updates pass the gates. Make staging an update for
                // its cut and let it create the document for the settlement cut.
                if stage {
                    let initial = doc.value.clone();
                    doc.save(bus, initial).await.unwrap();
                }
                let key = doc.name.clone();
                drop(doc);
                let point = if delayed { "put" } else { "wrote" };
                if !stage {
                    p.hub.gate(&format!("{point}:{key}")).open(); // Authorization.
                }
                let cut = p.hub.gate(&format!("{point}:{key}"));
                let message = question();
                tokio::select! {
                    result = handler.send(&message) => panic!("missed cut: {result:?}"),
                    () = cut.reached() => {}
                }
                let (revision, attempted) = interrupted_update(&handler).await;
                if !delayed {
                    assert_eq!(
                        bus.hub.doc_get(&key).await.unwrap().unwrap().value,
                        attempted
                    );
                }
                assert_eq!(attempted.get("events").is_some(), stage);
                let id = &attempted["asks"][0]["event_id"];
                let dir = tempfile::tempdir().unwrap();
                let mut seat = SeatRt {
                    unread: Default::default(),
                    ends: Default::default(),
                    held: None,
                    keeper: None,
                    renewed: false,
                    done: None,
                    known: Default::default(),
                    desk: Default::default(),
                    cfg: handler.cfg.clone(),
                    _lock: lock::SeatLocks::default()
                        .serve(dir.path(), "desk")
                        .unwrap()
                        .unwrap(),
                    activity: Activity::default(),
                    said: None,
                    doc: handler.doc.clone(),
                    topics: BTreeMap::new(),
                    inbox: Box::pin(futures::stream::empty()),
                    replays: requests::Replays::new(),
                    owed: Default::default(),
                    gather: Default::default(),
                    pending: VecDeque::new(),
                    running: Some(RunningTurn {
                        job: job.id.clone(),
                        id: job.id,
                        delivery: Some(Delivery::detached(note)),
                        mend: None,
                        more: Vec::new(),
                        topic: None,
                        claims: None,
                        login: Value::Null,
                        moved: false,
                        decision: mpsc::channel(1).0,
                        warning: handler.warning.clone(),
                        ending: false,
                    }),
                    retiring: false,
                };
                let resume = async {
                    if delayed && next != "retry" {
                        seat.beat(bus, &RunState::default()).await.unwrap();
                    }
                    match next {
                        "retry" => assert_eq!(handler.send(&message).await.unwrap()["id"], *id),
                        "refresh" => seat.refresh(bus).await.unwrap(),
                        _ => {}
                    }
                    seat.finish(bus, Ok(TurnOut::failed("crashed")))
                        .await
                        .unwrap();
                };
                if delayed {
                    // Deliver the cancelled request after the retry or the
                    // read-only beat has already taken its snapshot at R.
                    let snapshot = p.hub.gate(&format!("get:{key}"));
                    let commit = async {
                        snapshot.reached().await;
                        bus.hub
                            .doc_update(&key, attempted.clone(), revision)
                            .await
                            .unwrap();
                        snapshot.open();
                    };
                    tokio::join!(commit, resume);
                } else {
                    resume.await;
                }
                if stage && next != "retry" {
                    seat.replays.join_next().await.unwrap().unwrap().unwrap();
                }
                let saved = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
                assert_eq!(saved["asks"], attempted["asks"]);
                assert!(saved.get("events").is_none());
                assert!(saved.get("turn").is_none());
                assert_eq!(saved["turns"][0]["published"], true);
                let calls = p.hub.sent_calls();
                let mut ids = calls
                    .iter()
                    .filter(|(kind, _)| kind == "evt.roles.question");
                assert_eq!(ids.next().unwrap().1, *id);
                assert!(ids.next().is_none());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncertain_fence_keeps_the_original_write_until_one_commit_wins() {
        for fence_won in [false, true] {
            let (p, handler) = relay("designer");
            let bus = &handler.bus;
            let mut doc = handler.doc.lock().await;
            let initial = doc.value.clone();
            doc.save(bus, initial).await.unwrap();
            let key = doc.name.clone();
            drop(doc);
            let message = question();
            p.hub.cut(&key, 0);
            let error = handler.send(&message).await.unwrap_err();
            let original = &error.downcast_ref::<requests::Unknown>().unwrap().0;
            let (revision, attempted) = interrupted_update(&handler).await;
            if fence_won {
                let committed = p.hub.gate(&format!("wrote:{key}"));
                tokio::select! {
                    _ = bus.record(&handler.doc) => panic!("missed fence"),
                    () = committed.reached() => {}
                }
                assert!(matches!(
                    bus.hub.doc_update(&key, attempted, revision).await,
                    Err(kit::HubError::Conflict { .. })
                ));
            } else {
                p.hub.cut(&key, 0);
                let retry = handler.send(&message).await.unwrap_err();
                assert_eq!(
                    &retry.downcast_ref::<requests::Unknown>().unwrap().0,
                    original
                );
                bus.hub.doc_update(&key, attempted, revision).await.unwrap();
            }
            let id = handler.send(&message).await.unwrap()["id"].clone();
            assert_eq!(id == *original, !fence_won);
            assert_eq!(p.hub.sent_calls().len(), 1);
            let saved = bus.hub.doc_get(&key).await.unwrap().unwrap().value;
            assert_eq!(saved["asks"].as_array().unwrap().len(), 1);
            assert_eq!(saved["asks"][0]["event_id"], id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_staging_reply_cannot_transfer_the_successors_lease_back() {
        let (p, handler) = relay("designer");
        let mut doc = handler.doc.lock().await;
        let initial = doc.value.clone();
        doc.save(&handler.bus, initial).await.unwrap();
        let key = doc.name.clone();
        drop(doc);
        let message = question();
        let committed = p.hub.gate(&format!("wrote:{key}"));
        tokio::select! {
            result = handler.send(&message) => panic!("missed cut: {result:?}"),
            () = committed.reached() => {}
        }
        let successor = p.connect("bridge.second");
        let mut live = successor.doc_get(&key).await.unwrap().unwrap();
        live.value["serving"] = json!("second");
        let id = live.value["events"][0]["id"].as_str().unwrap().to_owned();
        let revision = successor
            .doc_update(&key, live.value, live.revision)
            .await
            .unwrap();
        let error = handler.send(&message).await.unwrap_err();
        assert_eq!(error.downcast_ref::<requests::Unknown>().unwrap().0, id);
        assert_eq!(
            successor.doc_get(&key).await.unwrap().unwrap().revision,
            revision
        );
        assert!(p.hub.sent_calls().is_empty());
    }

    enum TakeoverAt {
        StagingReply,
        AuthorizationReply,
        LiveRead,
        LiveReadWithClockSkew,
        Rollback,
    }

    async fn takeover_during_first_send(at: TakeoverAt) {
        let (mut p, mut handler) = relay("designer");
        let refused = matches!(at, TakeoverAt::Rollback);
        if refused {
            // Give the sender its bridge rights without role event publication.
            (p.hub, p.clock) = kit::hub::memory::MemoryHub::scripted();
            p.hub.unit("bridge", "bridge", true);
            p.hub.grant("coordinator", "note.>");
            handler.bus.hub = p.connect(&p.identity("bridge"));
        }
        let bus = &handler.bus;
        handler.cfg.binding = json!({"host":kit::testing::player::PLAYED_HOST,
            "account":"login","runtime":"codex","family":"gpt","model":"model-a"});
        let coordinator = p.connect("coordinator");
        let about = kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        };
        coordinator
            .send_note(
                "desk",
                Draft::new("note.assign", json!({"text":"Investigate"}))
                    .id("assign")
                    .about(about.clone()),
            )
            .await
            .unwrap();
        let rules = p
            .connect("rules")
            .doc_create(RULES, json!({}))
            .await
            .unwrap();
        let note = bus.hub.fetch("assign").await.unwrap().unwrap();
        let job = Job::new(
            &handler.cfg,
            &Value::Null,
            rules.0,
            &note,
            1,
            bus.hub.clock().now(),
        );
        handler.turn = job.id;
        bus.hub
            .doc_create(
                &dispatch::note_key("assign"),
                json!({"seat":handler.cfg.seat(),"note":"assign","seq":note.place.seq,
                    "end":{"kind":"turn","turn":handler.turn,"at":job.turn["started_at"]}}),
            )
            .await
            .unwrap();
        let mut doc = handler.doc.lock().await;
        let mut next = doc.value.clone();
        next["turn"] = job.turn;
        doc.save(bus, next).await.unwrap();
        let key = doc.name.clone();
        drop(doc);

        let wrote = format!("wrote:{key}");
        let authorized = !matches!(at, TakeoverAt::StagingReply);
        let reply = match at {
            TakeoverAt::StagingReply => p.hub.gate(&wrote),
            TakeoverAt::AuthorizationReply => {
                p.hub.gate(&wrote).open(); // Let staging finish.
                p.hub.gate(&wrote)
            }
            TakeoverAt::LiveRead | TakeoverAt::LiveReadWithClockSkew => {
                p.hub.gate(&format!("get:{key}"))
            }
            TakeoverAt::Rollback => {
                let put = format!("put:{key}");
                p.hub.gate(&put).open(); // Staging.
                p.hub.gate(&put).open(); // Authorization.
                p.hub.gate(&put)
            }
        };
        let message = json!({"kind":"evt.roles.asked","about":about,
            "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
        let send = handler.send(&message);
        tokio::pin!(send);
        tokio::select! {
            result = &mut send => panic!("missed reply: {result:?}"),
            () = reply.reached() => {}
        }
        let committed = bus.hub.doc_get(&key).await.unwrap().unwrap();
        let id = committed.value["events"][0]["id"].as_str().unwrap();
        assert_eq!(committed.value["asks"][0]["event_id"], id);
        assert_eq!(
            committed.value["events"][0]["publishing"] == true,
            authorized
        );

        p.clock.advance(activity::GAP);
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: "second".into(),
            data_dir: dir.path().into(),
            roles: PathBuf::new(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let successor = Bus {
            hub: p.connect("bridge.second"),
            contracts: bus.contracts.clone(),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let mut cfg = handler.cfg.clone();
        cfg.binding["host"] = json!(opts.host);
        let mut seat = SeatRt::take_seat(&opts, &successor, cfg)
            .await
            .unwrap()
            .unwrap();
        assert!(!Arc::ptr_eq(&seat.doc, &handler.doc));
        assert!(seat.doc.lock().await.value.get("turn").is_none());
        if authorized {
            // The original sender can serve replay while the send is paused.
            tokio::select! {
                result = requests::serve_replays(bus.clone()) => panic!("sender stopped: {result:?}"),
                result = seat.replays.join_next() => result.unwrap().unwrap().unwrap(),
            }
            let doc = seat.doc.lock().await;
            assert!(doc.value.get("events").is_none());
            if refused {
                assert_eq!(doc.value["asks"], json!([]));
            } else {
                assert_eq!(doc.value["asks"][0]["event_id"], id);
            }
            assert_eq!(successor.hub.fetch(id).await.unwrap().is_some(), !refused);
        }
        coordinator
            .send_note(
                "desk",
                Draft::new("note.closed", json!({"text":"Closed"}))
                    .id("closed")
                    .about(about),
            )
            .await
            .unwrap();
        let close = successor.hub.fetch("closed").await.unwrap().unwrap();
        seat.on_delivery(&successor, Delivery::detached(close))
            .await
            .unwrap();
        let state = RunState {
            revision: rules.0,
            ..Default::default()
        };
        let mut turns = Turns::new();
        seat.start_next(&successor, &state, &opts, &mut turns, &Default::default())
            .await
            .unwrap();
        // Admission is durable. Cancel the role task before it runs.
        turns.abort_all();
        let closed = successor.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(closed.value["serving"], "second");
        // The task's closure ends its topic and starts no turn.
        let topic = successor
            .hub
            .doc_get("doc.bridge.seat.topic.desk.demo.12")
            .await
            .unwrap()
            .unwrap();
        assert!(topic.value["ended"].is_object());
        assert_eq!(closed.value["asks"], json!([]));
        assert!(closed.value.get("events").is_none());

        if matches!(at, TakeoverAt::LiveReadWithClockSkew) {
            // The successor reached lease expiry. Resume the old sender at
            // the reading of a clock one second behind the successor's.
            p.clock.advance(chrono::Duration::seconds(-1));
            assert_eq!(
                bus.hub.clock().now() - committed.created,
                activity::GAP - chrono::Duration::seconds(1)
            );
        }
        reply.open();
        let error = send.await.unwrap_err();
        assert_eq!(error.downcast_ref::<requests::Unknown>().unwrap().0, id);
        assert_eq!(
            p.hub
                .sent_calls()
                .iter()
                .filter(|(_, sent)| sent == id)
                .count(),
            usize::from(authorized && !refused),
            "the old send published retired event {id}"
        );
        assert_eq!(
            successor.hub.doc_get(&key).await.unwrap().unwrap().revision,
            closed.revision
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_successor_can_close_an_ask_before_the_first_publish() {
        takeover_during_first_send(TakeoverAt::StagingReply).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_authorization_reply_cannot_republish_a_recovered_event() {
        takeover_during_first_send(TakeoverAt::AuthorizationReply).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_live_read_cannot_republish_a_recovered_event() {
        takeover_during_first_send(TakeoverAt::LiveRead).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_sender_with_a_slow_clock_cannot_republish_a_recovered_event() {
        takeover_during_first_send(TakeoverAt::LiveReadWithClockSkew).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_successor_recovers_an_interrupted_refusal_and_admits_closure() {
        takeover_during_first_send(TakeoverAt::Rollback).await;
    }

    #[tokio::test(start_paused = true)]
    async fn replay_cannot_publish_an_event_retired_by_a_new_holder() {
        let (p, handler) = relay("designer");
        let key = handler.doc.lock().await.name.clone();
        p.hub.cut(&key, 1);
        assert!(handler.send(&question()).await.is_err());
        let doc = handler.bus.record(&handler.doc).await.unwrap();
        let old = events::pending(&doc.value).unwrap().pop().unwrap();
        let retired = json!({"seat":handler.cfg.seat(),"serving":"second","asks":[]});
        p.connect("bridge.second")
            .doc_update(&doc.name, retired, doc.revision.unwrap())
            .await
            .unwrap();
        drop(doc);
        let _ = old.replay(&handler.bus, &handler.doc, "desk").await;
        assert!(p.hub.sent_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_original_role_and_turn_can_retry_a_pending_send() {
        for change_role in [false, true] {
            let (p, mut handler) = relay("designer");
            p.hub.cut("evt.roles.question", 0);
            assert!(handler.send(&question()).await.is_err());
            if change_role {
                handler.cfg.role = "architect".into();
            } else {
                handler.turn.push('2');
                let mut doc = handler.doc.lock().await;
                let mut next = doc.value.clone();
                next["turn"]["id"] = json!(handler.turn);
                doc.save(&handler.bus, next).await.unwrap();
            }
            assert!(handler.send(&question()).await.is_err());
            assert!(p.hub.sent_calls().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_retry_keeps_its_id_after_recovery_but_a_new_turn_gets_its_own() {
        for example in relay("designer")
            .0
            .contracts
            .examples("evt.roles.asked.v1")
            .unwrap()
            .0
        {
            let (p, mut handler) = relay("designer");
            let message = json!({"kind":"evt.roles.asked","about":{"repo":"demo","issue":12},
                "body":example.value["body"]});
            p.hub.cut("evt.roles.asked", 0);
            assert!(handler.send(&message).await.is_err());
            let old = events::pending(&handler.doc.lock().await.value)
                .unwrap()
                .pop()
                .unwrap();
            old.replay(&handler.bus, &handler.doc, "desk")
                .await
                .unwrap();
            assert_eq!(handler.send(&message).await.unwrap()["id"], old.id);
            assert_eq!(p.hub.sent_calls().len(), 1);
            handler.turn.push('2');
            {
                let mut doc = handler.doc.lock().await;
                let mut next = doc.value.clone();
                next["turn"]["id"] = json!(handler.turn);
                doc.save(&handler.bus, next).await.unwrap();
            }
            assert_ne!(handler.send(&message).await.unwrap()["id"], old.id);
            assert_eq!(p.hub.sent_calls().len(), 2);
            assert_eq!(
                handler.doc.lock().await.value["asks"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn encoded_event_size_is_checked_before_reserving_a_thread() {
        let (p, handler) = relay("designer");
        let mut message = question();
        message["body"]["context"] = json!("");
        let draft = Draft::new("evt.roles.question", message["body"].clone())
            .id(new_id())
            .from_seat("desk", "designer")
            .about(serde_json::from_value(message["about"].clone()).unwrap());
        let (env, body) = draft.stamp(handler.bus.hub.identity(), handler.bus.hub.clock().as_ref());
        let overhead = Message {
            env,
            body,
            place: kit::Place::new("events", 0),
        }
        .encode()
        .len();
        let room = kit::hub::nats::MAX_MESSAGE_BYTES - overhead;
        message["body"]["context"] = json!("a".repeat(room + 1));
        assert_eq!(
            relay_reply(&json!({"send":message}), handler.send(&message).await)["error"],
            "event too large"
        );
        assert!(p.hub.writes().is_empty());
        message["body"]["context"] = json!("a".repeat(room));
        handler.send(&message).await.unwrap();
        assert_eq!(p.hub.stored().len(), 1);
        let writes = p.hub.writes();
        let staged = &writes[0].value;
        let authorized = &writes[1].value;
        assert!(
            serde_json::to_vec(authorized).unwrap().len()
                <= serde_json::to_vec(staged).unwrap().len()
        );
        assert_eq!(staged["events"][0]["publishing"], false);
        assert_eq!(authorized["events"][0]["publishing"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn staging_reserves_room_for_a_wider_authorization_revision() {
        let (p, handler) = relay("designer");
        handler.send(&question()).await.unwrap();
        let staged = &p.hub.writes()[0].value;
        let mut with_padding = staged.clone();
        with_padding["padding"] = json!("");
        let overhead = serde_json::to_vec(&with_padding).unwrap().len();
        let header = |revision| {
            format!("NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {revision}\r\n\r\n").len()
        };
        let limit = kit::hub::nats::MAX_DOC_BYTES - header(u64::MAX);

        for extra in [0, 1] {
            let (p, handler) = relay("designer");
            let mut doc = handler.doc.lock().await;
            let mut initial = doc.value.clone();
            initial["padding"] = json!("a".repeat(limit - overhead + extra));
            doc.save(&handler.bus, initial).await.unwrap();
            assert_eq!(doc.revision, Some(Revision(1)));
            drop(doc);
            for i in 2..100 {
                handler
                    .bus
                    .hub
                    .doc_create(&format!("doc.bridge.test.{i}"), Value::Null)
                    .await
                    .unwrap();
            }
            let result = handler.send(&question()).await;
            let writes = p.hub.writes();
            if extra == 0 {
                result.unwrap();
                assert_eq!(writes[99].revision, Revision(100));
                assert_eq!(serde_json::to_vec(&writes[99].value).unwrap().len(), limit);
                let authorized = serde_json::to_vec(&writes[100].value).unwrap().len();
                assert!(authorized + header(100) <= kit::hub::nats::MAX_DOC_BYTES);
                assert!(authorized + header(u64::MAX) <= kit::hub::nats::MAX_DOC_BYTES);
                assert_eq!(p.hub.sent_calls().len(), 1);
            } else {
                assert!(result.unwrap_err().to_string().contains("too large"));
                assert_eq!(writes.len(), 99);
                assert!(p.hub.sent_calls().is_empty());
            }
        }
    }

    async fn closure_during_replay(moved: bool) {
        let (p, handler) = relay("designer");
        let mut message = question();
        message["about"]["repo"] = json!("demo");
        message["about"]["issue"] = json!(12);
        let key = handler.doc.lock().await.name.clone();
        p.hub.cut(&key, 1); // Leave staging committed and authorization unwritten.
        assert!(handler.send(&message).await.is_err());
        let mut owner = handler.bus.clone();
        if moved {
            owner.hub = p.connect("bridge.second");
        }
        let mut doc = handler.bus.record(&handler.doc).await.unwrap();
        let mut next = doc.value.clone();
        next.as_object_mut().unwrap().remove("turn");
        next["serving"] = json!(owner.hub.identity().strip_prefix("bridge.").unwrap());
        doc.save(&owner, next).await.unwrap();
        let event = events::pending(&doc.value).unwrap().pop().unwrap();
        let snapshot = p.hub.gate(&format!("get:{}", doc.name));
        drop(doc);
        let close = async {
            snapshot.reached().await;
            let (env, body) = Draft::new("note.closed", json!({}))
                .about(kit::About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    ..Default::default()
                })
                .stamp("coordinator", owner.hub.clock().as_ref());
            let msg = Message {
                env,
                body,
                place: kit::Place::new("notes", 2),
            };
            let mut doc = handler.doc.lock().await;
            let mut next = doc.value.clone();
            let ids = dispatch::closed(&next, &msg);
            dispatch::clear(&mut next, &ids);
            doc.save(&owner, next).await.unwrap();
            snapshot.open();
        };
        let race = async {
            let replay = event.replay(&owner, &handler.doc, "desk");
            tokio::pin!(replay);
            tokio::select! {
                () = close => {}
                result = &mut replay => panic!("replay bypassed live seat: {result:?}"),
            }
            let _ = replay.await;
        };
        tokio::select! {
            () = race => {}
            result = requests::serve_replays(handler.bus.clone()) => panic!("sender stopped: {result:?}"),
        }
        let doc = handler.doc.lock().await;
        assert_eq!(doc.value["asks"], json!([]));
        assert!(doc.value.get("events").is_none());
        assert!(p.hub.sent_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_closure_can_win_after_the_remote_sender_reads_the_draft() {
        closure_during_replay(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_closure_can_win_after_the_local_sender_reads_the_draft() {
        closure_during_replay(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_closure_retires_only_its_tasks_unsent_asks() {
        let (p, handler) = relay("designer");
        let key = handler.doc.lock().await.name.clone();
        for issue in [12, 13] {
            p.hub.cut(&key, 1);
            let message = json!({"kind":"evt.roles.asked","about":{"repo":"demo","issue":issue},
                "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
            assert!(
                handler
                    .send(&message)
                    .await
                    .unwrap_err()
                    .is::<requests::Unknown>()
            );
            drop(handler.bus.record(&handler.doc).await.unwrap());
        }
        let (env, body) = Draft::new("note.closed", json!({}))
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                ..Default::default()
            })
            .stamp("coordinator", handler.bus.hub.clock().as_ref());
        let close = Message {
            env,
            body,
            place: kit::Place::new("notes", 2),
        };
        let mut doc = handler.doc.lock().await;
        let mut next = doc.value.clone();
        let pending = events::pending(&next).unwrap();
        // Recovering admission of the sending turn cannot cancel its own asks.
        dispatch::clear(&mut next, &dispatch::closed(&doc.value, &close));
        assert_eq!(next, doc.value);
        next.as_object_mut().unwrap().remove("turn");
        dispatch::clear(&mut next, &dispatch::closed(&doc.value, &close));
        assert_eq!(next["asks"], json!([doc.value["asks"][1]]));
        assert_eq!(next["events"], json!([doc.value["events"][1]]));
        doc.save(&handler.bus, next).await.unwrap();
        drop(doc);
        for event in &pending {
            event
                .replay(&handler.bus, &handler.doc, "desk")
                .await
                .unwrap();
        }
        assert_eq!(p.hub.stored().len(), 1);
        assert_eq!(p.hub.stored()[0].decode().unwrap().env.id, pending[1].id);
    }

    #[tokio::test(start_paused = true)]
    async fn a_different_sender_cannot_confirm_a_pending_event() {
        let (p, handler) = relay("designer");
        let ask = question();
        p.hub.cut("evt.roles.question", 0);
        assert!(handler.send(&ask).await.is_err());
        let staged = handler.doc.lock().await.value.clone();
        let id = staged["events"][0]["id"].as_str().unwrap();
        p.connect("bridge.other")
            .publish(
                Draft::new("evt.roles.question", ask["body"].clone())
                    .id(id)
                    .about(serde_json::from_value(ask["about"].clone()).unwrap())
                    .from_seat("desk", "designer"),
            )
            .await
            .unwrap();
        let reply = relay_reply(&json!({"send":ask}), handler.send(&ask).await);
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains("unknown") && error.contains(id));
        assert_eq!(handler.doc.lock().await.value, staged);
        assert_eq!(p.hub.sent_calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn settled_messages_and_withdrawals_keep_their_ids_after_lost_replies() {
        for body in [
            json!({"type":"message","text":"Update"}),
            json!({"type":"withdraw"}),
        ] {
            let (p, handler) = relay("designer");
            let mut message = question();
            handler.send(&message).await.unwrap();
            message["body"] = body;
            let point = format!("wrote:{}", handler.doc.lock().await.name);
            p.hub.gate(&point).open(); // Staging.
            p.hub.gate(&point).open(); // Authorization.
            let settled = p.hub.gate(&point);
            tokio::select! {
                result = handler.send(&message) => panic!("missed settlement: {result:?}"),
                () = settled.reached() => {}
            }
            let id = p.hub.stored()[1].decode().unwrap().env.id;
            assert_eq!(handler.send(&message).await.unwrap()["id"], id);
            assert_eq!(p.hub.sent_calls().len(), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_message_preserves_earlier_confirmations_on_its_thread() {
        let ask = question();
        let mut message = ask.clone();
        message["body"] = json!({"type":"message","text":"First"});
        let mut later = ask.clone();
        later["body"] = json!({"type":"message","text":"Later"});
        let mut withdraw = ask.clone();
        withdraw["body"] = json!({"type":"withdraw"});

        for confirmed in [&ask, &message] {
            let (p, handler) = relay("designer");
            if confirmed == &message {
                handler.send(&ask).await.unwrap();
            }
            // Lose the reply and recover the expected ID from the published event.
            handler.send(confirmed).await.unwrap();
            let id = p.hub.stored().last().unwrap().decode().unwrap().env.id;
            p.hub.cut("evt.roles.question", 0);
            let error = handler.send(&later).await.unwrap_err();
            let pending_id = &error.downcast_ref::<requests::Unknown>().unwrap().0;
            let staged = handler.doc.lock().await.value.clone();
            assert_eq!(staged["events"][0]["id"], *pending_id);
            let calls = p.hub.sent_calls();

            assert_eq!(handler.send(confirmed).await.unwrap()["id"], id);
            assert!(handler.send(&withdraw).await.is_err());
            assert_eq!(p.hub.sent_calls(), calls);
            assert_eq!(handler.doc.lock().await.value, staged);
            assert_eq!(handler.send(&later).await.unwrap()["id"], *pending_id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reopening_a_question_resets_only_that_threads_retry_ids() {
        let (p, handler) = relay("designer");
        let ask = question();
        let mut message = ask.clone();
        message["body"] = json!({"type":"message","text":"Update"});
        let mut withdraw = ask.clone();
        withdraw["body"] = json!({"type":"withdraw"});
        let mut other = message.clone();
        other["about"]["ask"] = json!("q-12345678");
        let other_id = handler.send(&other).await.unwrap();
        let mut ids = std::collections::BTreeSet::new();
        for _ in 0..2 {
            for send in [&ask, &message, &withdraw] {
                let receipt = handler.send(send).await.unwrap();
                assert!(ids.insert(receipt["id"].as_str().unwrap().to_owned()));
                assert_eq!(handler.send(send).await.unwrap(), receipt);
            }
            assert_eq!(handler.send(&other).await.unwrap(), other_id);
            assert_eq!(handler.doc.lock().await.value["asks"], json!([]));
        }
        assert_eq!(p.hub.sent_calls().len(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_withdrawal_replay_cannot_remove_a_reopened_question() {
        let (p, handler) = relay("designer");
        let ask = question();
        let mut withdraw = ask.clone();
        withdraw["body"] = json!({"type":"withdraw"});
        handler.send(&ask).await.unwrap();
        p.hub.cut(&handler.doc.lock().await.name, 2);
        assert!(
            handler
                .send(&withdraw)
                .await
                .unwrap_err()
                .is::<requests::Unknown>()
        );
        let old = events::pending(&handler.doc.lock().await.value)
            .unwrap()
            .pop()
            .unwrap();
        assert!(handler.send(&ask).await.is_err());
        handler.send(&withdraw).await.unwrap();
        handler.send(&ask).await.unwrap();
        old.replay(&handler.bus, &handler.doc, "desk")
            .await
            .unwrap();
        let saved = handler.doc.lock().await.value.clone();
        assert_eq!(saved["asks"].as_array().unwrap().len(), 1);
        assert_eq!(saved["asks"][0]["id"], ask["about"]["ask"]);
        assert_eq!(p.hub.sent_calls().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn turn_stop_interrupts_a_blocked_reply() {
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let (stop, mut stopped) = watch::channel(false);
        let reply = json!({"ok":"a reply larger than the pipe"});
        let stop_after_first_byte = async {
            assert_eq!(reader.read_u8().await.unwrap(), b'{');
            stop.send_replace(true);
        };
        tokio::join!(
            write_reply(&mut writer, &mut stopped, &reply),
            stop_after_first_byte
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_outcomes_keep_the_ask_and_tell_the_caller_its_id() {
        let (_, handler) = relay("designer");
        let draft = Draft::new("req.builder.run", json!({})).id("request-7");
        handler.doc.lock().await.value["asks"] =
            json!([{"kind":"build","id":"request-7","request":{}}]);
        for answer in [
            Ok(kit::Answer::NoAnswer {
                id: "request-7".into(),
            }),
            Err(kit::HubError::Invalid("bad reply".into())),
            Err(kit::HubError::Denied {
                who: handler.bus.hub.identity().into(),
                subject: "reply.builder.run".into(),
            }),
        ] {
            let result =
                requests::submitted(&handler.bus, &handler.doc, &draft, false, answer).await;
            let reply = relay_reply(&json!({"send":{"kind":"req.builder.run"}}), result);
            assert_eq!(reply["unknown"], "request-7");
            let error = reply["error"].as_str().unwrap();
            assert!(error.contains("unknown") && error.contains("request-7"));
            assert_eq!(handler.doc.lock().await.value["asks"][0]["id"], "request-7");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_route_is_definitive_only_after_the_draft_is_durably_removed() {
        for cut in [false, true] {
            let (p, handler) = relay("designer");
            let name = handler.doc.lock().await.name.clone();
            p.hub.answered_by(&[]);
            if cut {
                p.hub.cut(&name, 1);
            }
            let (examples, _) = p.contracts.examples("cmd.roles.turn.v3").unwrap();
            let send = &examples
                .iter()
                .find(|e| e.file.ends_with("assign.json"))
                .unwrap()
                .value["result"]["messages"][0];
            let reply = relay_reply(&json!({"send":send}), handler.send(send).await);
            assert_eq!(p.hub.unrouted().len(), 1);
            let saved = handler.bus.hub.doc_get(&name).await.unwrap().unwrap();
            let asks = saved.value["asks"].as_array().unwrap();
            if cut {
                let error = reply["error"].as_str().unwrap();
                assert!(error.contains("unknown"));
                assert!(error.contains(asks[0]["id"].as_str().unwrap()));
                assert_eq!(asks[0]["request"]["body"]["id"], send["body"]["id"]);
            } else {
                assert!(asks.is_empty());
                let why = "no unit answers req.builder.run at present";
                assert_eq!(reply["error"], why);
                assert!(reply.get("unknown").is_none());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_builder_must_accept_the_requested_build_id_or_refuse() {
        let (p, handler) = relay("designer");
        let (examples, _) = p.contracts.examples("cmd.roles.turn.v3").unwrap();
        let send = &examples
            .iter()
            .find(|e| e.file.ends_with("assign.json"))
            .unwrap()
            .value["result"]["messages"][0];
        let builder = p.connect(&p.identity("builder"));
        let mut requests = builder.requests("builder").await.unwrap();
        for mut body in [
            json!({"state":"accepted"}),
            json!({"state":"accepted","value":{"id":"20261219-085000-ffffff"}}),
            json!({"state":"done"}),
        ] {
            let answer = async {
                let d = requests.next().await.unwrap().unwrap();
                let msg = d.message.as_ref().unwrap();
                body["id"] = json!(msg.env.id);
                builder.answer(msg, body).await.unwrap();
                d.ack().await.unwrap();
                msg.env.id.clone()
            };
            let (result, id) = tokio::join!(handler.send(send), answer);
            let reply = relay_reply(&json!({"send":send}), result);
            assert_eq!(reply["unknown"], id);
            assert!(reply["error"].as_str().unwrap().contains(&id));
            assert!(
                handler.doc.lock().await.value["asks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["id"] == id)
            );
        }
    }
}
