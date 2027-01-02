//! v2 RoleService::turn at the roles command boundary.
mod output;

use super::*;
use crate::note_send::{ENDPOINT_ENV, Endpoint, Handler, TOKEN_ENV};
use sha2::{Digest, Sha256};
use std::process::Stdio;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::watch,
};

pub(super) struct Job {
    pub id: String,
    pub turn: Value,
    pub request: Value,
    /// The seat is held or its login barred: only a `deliver` of the note, in
    /// the revision of its document that the turn claims, lets it start.
    pub delivered: bool,
    /// The login is barred: only as the pass that makes Ready, which runs no model,
    /// does the note start it.
    pub ready: bool,
    /// What the answer is about, where the note asks a designer's topic for a contract
    /// read ([`work::contract_read`]).
    pub read: Option<kit::About>,
    /// The locks of the task's tree, until the result of the command is handled.
    pub tree: Option<Arc<TurnLock>>,
    /// For the turn to be given back, where its command never runs.
    pub undo: give_back::Undo,
}

impl Job {
    /// Keep the vendor account fingerprint from the login reading that let the
    /// model start with the turn in the seat's document, or explicit `null`
    /// when no reading stood at start so a later reading cannot fill in for a
    /// new turn (hgl-ai#5247).
    pub fn with_account(&mut self, account: Option<&str>) {
        let value = account
            .filter(|s| accounts::is_fingerprint(s))
            .map_or(Value::Null, |s| json!(s));
        self.turn[accounts::TURN_ACCOUNT] = value;
    }
}

pub(super) struct TurnOut {
    pub outcome: String,
    pub ending: Option<Value>,
    pub model_ran: bool,
    pub diagnostics: serde_json::Map<String, Value>,
    pub(super) last_message: Option<tokio::sync::Mutex<tokio::fs::File>>,
    /// The command result, with display text kept separately. Null where it gave none.
    pub result: Value,
    pub said: note_send::Said,
    /// The bridge stopped before the command ran: the turn has no end, and is given back by
    /// this ([`give_back`]).
    pub unstarted: Option<give_back::Undo>,
}

impl TurnOut {
    pub fn failed(kind: &str) -> Self {
        Self {
            outcome: "failed".into(),
            ending: Some(json!({"kind":kind})),
            model_ran: false,
            diagnostics: Default::default(),
            result: Value::Null,
            last_message: None,
            said: Default::default(),
            unstarted: None,
        }
    }

    /// The end of a turn that gave no result. Of the errors only these are stated: that of a
    /// command that did not start, and what roles itself gave as the error of one that failed.
    /// Another can quote what the command said.
    pub fn crashed(error: &anyhow::Error) -> Self {
        let mut out = Self::failed("crashed");
        if let Some(why) = error.downcast_ref::<NotStarted>() {
            out.diagnostics.insert("error".into(), why.stated());
        } else if let Some(Failed { why: Some(why) }) = error.downcast_ref() {
            out.diagnostics.insert("error".into(), json!(why));
        }
        out
    }

    /// The end of a turn that ended before its command ran. At a stop that is no end of its
    /// work: the next bridge has it again.
    fn ended_first(why: &EndedFirst, undo: give_back::Undo) -> Self {
        match why {
            EndedFirst::Asked(reason) => {
                let mut out = Self::failed("controller-ended");
                out.ending = Some(json!({"kind":"controller-ended","reason":reason}));
                out
            }
            EndedFirst::Stop => Self::unstarted(undo),
        }
    }

    /// The bridge stopped before the command of the turn ran.
    pub fn unstarted(undo: give_back::Undo) -> Self {
        Self {
            unstarted: Some(undo),
            ..Self::failed("restart")
        }
    }
}

/// This host could not start the command of a turn: it has no process, descriptor or
/// room left for it, or the program is not there.
#[derive(Debug)]
struct NotStarted {
    step: &'static str,
    error: std::io::Error,
}

impl NotStarted {
    fn new(step: &'static str, error: std::io::Error) -> Self {
        Self { step, error }
    }

    /// What the turn's end says of it.
    fn stated(&self) -> Value {
        json!(self.to_string().chars().take(512).collect::<String>())
    }

    /// The open files or processes that had run out, where that was the cause.
    fn lack(&self) -> Option<outage::Lack> {
        os_error_code(&self.error).and_then(outage::Lack::of)
    }
}

/// The OS error code of `error`, following wrapped I/O errors such as `tempfile`'s path
/// wrapper, so no local directory path enters the published event.
fn os_error_code(error: &std::io::Error) -> Option<i32> {
    if let Some(code) = error.raw_os_error() {
        return Some(code);
    }
    let first = error.get_ref()?;
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(first);
    while let Some(inner) = current {
        if let Some(io) = inner.downcast_ref::<std::io::Error>()
            && let Some(code) = os_error_code(io)
        {
            return Some(code);
        }
        current = inner.source();
    }
    None
}

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = os_error_code(&self.error) {
            let plain = std::io::Error::from_raw_os_error(code);
            write!(
                f,
                "the turn's command did not start ({}): {plain}",
                self.step
            )
        } else {
            write!(
                f,
                "the turn's command did not start ({}): {}",
                self.step,
                self.error.kind()
            )
        }
    }
}

impl std::error::Error for NotStarted {}

/// The command of a turn exited with a failure.
#[derive(Debug)]
struct Failed {
    /// The complete rendered reason, fit for the log and for the end of the turn. None where
    /// the command gave no `error`.
    why: Option<String>,
}

impl Failed {
    const TEXT: &str = "roles turn failed";
    const MAX_CHARS: usize = 512;

    /// `said` is the last line of the command, where it printed one.
    fn new(said: Option<&Value>) -> Self {
        let why = said
            .and_then(|said| said["error"].as_str())
            .map(str::trim)
            .filter(|why| !why.is_empty())
            .map(|why| {
                let escaped = kit::redact::escape(&kit::redact::redact(why));
                cut_chars(format!("{}: {escaped}", Self::TEXT), Self::MAX_CHARS)
            });
        Self { why }
    }
}

/// At most `max_chars` characters of a rendered line, with `…` where cut.
fn cut_chars(mut s: String, max_chars: usize) -> String {
    if max_chars == 0 {
        s.clear();
        return s;
    }
    let mut indices = s.char_indices();
    if let Some((end, _)) = indices.nth(max_chars - 1)
        && indices.next().is_some()
    {
        s.truncate(end);
        s.push('…');
    }
    s
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.why.as_deref().unwrap_or(Self::TEXT))
    }
}

impl std::error::Error for Failed {}

/// Why a turn that waited for its command to start runs none.
#[derive(Debug, PartialEq)]
enum EndedFirst {
    /// A person or the controller ended it, for this reason.
    Asked(String),
    /// The bridge was told to stop.
    Stop,
}

impl std::fmt::Display for EndedFirst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Asked(reason) => write!(f, "ended before its command ran: {reason}"),
            Self::Stop => f.write_str("the bridge stops before its command ran"),
        }
    }
}

impl std::error::Error for EndedFirst {}

/// Seconds between two tries of a start that found no open file or process left.
const START_AGAIN_S: i64 = 10;

/// The tries to start a turn's command. Where the host has no open file or process left,
/// that is no fault of the task (hgl-ai#7576): the turn keeps its notes and its place, and
/// the whole start is made again until it works, the turn is ended or the bridge stops.
struct Starts {
    clock: Arc<dyn kit::Clock>,
    link: Option<outage::Link>,
    id: String,
    control: mpsc::Receiver<Value>,
    /// What came for the command before it ran.
    early: Vec<Value>,
    waits: Option<outage::NoRoom>,
}

impl Starts {
    fn new(bus: &Bus, id: &str, control: mpsc::Receiver<Value>) -> Self {
        Self {
            clock: bus.hub.clock(),
            link: bus.link.clone(),
            id: id.into(),
            control,
            early: Vec::new(),
            waits: None,
        }
    }

    /// Return when the start, which failed for `why`, is to be made again. The error is that
    /// it is not. The caller holds nothing of the failed start meanwhile.
    async fn again(&mut self, why: NotStarted) -> Result<()> {
        let Some(lack) = why.lack() else {
            return Err(why.into());
        };
        // Each try can find another limit reached.
        if self.waits.as_ref().is_none_or(|waits| waits.lack != lack) {
            tracing::warn!("{} is tried again every {START_AGAIN_S} s: {why}", self.id);
            self.waits = self.link.as_ref().map(|link| link.no_room(lack));
        }
        let link = self.link.clone();
        let stopped = async {
            match &link {
                Some(link) => link.stopped().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(stopped);
        let next = self.clock.now() + chrono::Duration::seconds(START_AGAIN_S);
        loop {
            tokio::select! {
                biased;
                Some(line) = self.control.recv() => {
                    if line["decision"]["action"] == "end" {
                        let reason = line["reason"].as_str().filter(|r| !r.is_empty());
                        let reason = reason.unwrap_or("no reason given").into();
                        return Err(EndedFirst::Asked(reason).into());
                    }
                    self.early.push(line);
                }
                () = &mut stopped => return Err(EndedFirst::Stop.into()),
                () = self.clock.until(next) => return Ok(()),
            }
        }
    }
}

/// What a turn has in hand once it has started.
enum Started {
    Command(Box<Launched>),
    /// What a test plays for the command.
    Played(Vec<Value>),
}

/// Start the command of a turn, or what a test plays for it.
async fn start(
    program: &accounts::Program,
    job: &Job,
    handler: &Handler,
) -> Result<Started, NotStarted> {
    match handler.bus.bound.sessions.played() {
        Some(played) => played("turn", &job.request)
            .map(Started::Played)
            .map_err(|e| NotStarted::new("spawn", e)),
        None => {
            let launched = launch(program, job).await?;
            Ok(Started::Command(Box::new(launched)))
        }
    }
}

/// A turn's command that runs, with what it needs until it ends.
struct Launched {
    endpoint: Endpoint,
    child: tokio::process::Child,
    _request: tempfile::NamedTempFile,
}

/// Start the command of a turn, whole. A start that fails lets go of all that it opened:
/// the turns that wait would else hold the files that each of them needs.
async fn launch(program: &accounts::Program, job: &Job) -> Result<Launched, NotStarted> {
    let endpoint = Endpoint::bind()
        .await
        .map_err(|e| NotStarted::new("endpoint", e))?;
    let request = tempfile::NamedTempFile::new().map_err(|e| NotStarted::new("request file", e))?;
    serde_json::to_writer(request.as_file(), &job.request)
        .map_err(|e| NotStarted::new("write request", e.into()))?;
    let child = program
        .command(&["turn", "--request"])
        .arg(request.path())
        .args(job.flags())
        .env(ENDPOINT_ENV, endpoint.address())
        .env(TOKEN_ENV, endpoint.token())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| NotStarted::new("spawn", e))?;
    Ok(Launched {
        endpoint,
        child,
        _request: request,
    })
}

pub(super) async fn turn(
    program: accounts::Program,
    job: Job,
    handler: Handler,
    rx: mpsc::Receiver<Value>,
) -> Result<TurnOut> {
    let ended = run_turn(program, &job, handler, rx).await;
    if let Err(error) = &ended
        && let Some(why) = error.downcast_ref()
    {
        return Ok(TurnOut::ended_first(why, job.undo));
    }
    ended
}

async fn run_turn(
    program: accounts::Program,
    job: &Job,
    handler: Handler,
    rx: mpsc::Receiver<Value>,
) -> Result<TurnOut> {
    let mut starts = Starts::new(&handler.bus, &job.id, rx);
    let launched = loop {
        match start(&program, job, &handler).await {
            Ok(launched) => break launched,
            Err(why) => {
                if let Err(error) = starts.again(why).await {
                    // Only a turn that is given back has no end, and so no start.
                    if error.downcast_ref() != Some(&EndedFirst::Stop) {
                        state_start(job, &handler).await?;
                    }
                    return Err(error);
                }
            }
        }
    };
    state_start(job, &handler).await?;
    let Launched {
        endpoint,
        child,
        _request,
    } = match launched {
        Started::Command(launched) => *launched,
        Started::Played(said) => {
            drop(starts);
            let result = take_played(said, job, &handler).await?;
            return finish_result(job, &handler, result).await;
        }
    };
    let (stop, stopped) = watch::channel(false);
    let run = async {
        let result = run_command(child, job, &handler, starts).await;
        stop.send_replace(true);
        result
    };
    let (result, ()) = tokio::join!(run, endpoint.serve(stopped, &handler));
    let (result, last_message) = result?;
    let mut out = finish_result(job, &handler, result).await?;
    out.last_message = last_message.map(tokio::sync::Mutex::new);
    Ok(out)
}

/// State the start of a control seat's own turn. That of another waits until it is prepared.
async fn state_start(job: &Job, handler: &Handler) -> Result<()> {
    match &handler.starts {
        Some(bus) => job.publish(bus).await,
        None => Ok(()),
    }
}

/// Apply the command's result and deliver its messages through `handler`.
pub(super) async fn finish_result(job: &Job, handler: &Handler, result: Value) -> Result<TurnOut> {
    let (mut out, sends) = take(job, handler, &result).await?;
    if !sends {
        return Ok(out);
    }
    // A close may run again: its notes keep their ids, one per place in
    // its list, so each goes once (roles, close: the layers in order).
    let closing = job
        .turn
        .get("ends_task")
        .and(job.turn["notes"][0].as_str().or(job.turn["again"].as_str()));
    let messages = result["messages"].as_array().context("missing messages")?;
    for (i, message) in messages.iter().enumerate() {
        if handler.unfinished(message, &out.outcome) {
            tracing::warn!("{} did not end clean: its done is not sent", job.id);
            continue;
        }
        let stable = closing.map(|note| {
            format!(
                "close-{:x}",
                Sha256::digest(format!("{note}\0{i}").as_bytes())
            )
        });
        if let Err(error) = handler.send_result(message, stable).await {
            if error.is::<note_send::NoAccount>() {
                continue;
            }
            let mut failed = TurnOut::failed("crashed");
            failed.model_ran = out.model_ran;
            // The round end and the session stand, whatever became of the message.
            failed.result = std::mem::take(&mut out.result);
            // So does a refused Ready: its work is pushed, and no build was asked for.
            for key in ["summary", "ready_refused"] {
                if let Some(value) = out.diagnostics.remove(key) {
                    failed.diagnostics.insert(key.into(), value);
                }
            }
            // A close whose notes did not all go runs again; the task is
            // not over meanwhile.
            if closing.is_some() {
                failed.result["unsent"] = json!(true);
            }
            let detail = note_send::unsent_detail(&message["kind"], &error);
            tracing::warn!("{}: {detail}", job.id);
            let why = note_send::unsent(&error);
            failed.diagnostics.insert("error".into(), json!(why));
            out = failed;
            break;
        }
    }
    out.said = handler.said();
    Ok(out)
}

/// What stands of the command's result, and whether its messages may go. Its
/// own work counts only under a preparation that was accepted.
pub(super) async fn take(job: &Job, handler: &Handler, result: &Value) -> Result<(TurnOut, bool)> {
    use prepared::Beyond;
    let mut out = job.outcome(&handler.bus, result)?;
    if handler.unconfirmed() {
        // Whatever it says, a close has not run: [`work::ended`] has it again.
        out.result["unconfirmed"] = json!(true);
    }
    let Some(beyond) = handler.beyond(result).await else {
        return Ok((out, true));
    };
    let handoff = handler.recovered(&job.turn, result).await;
    let mut failed = TurnOut::failed("crashed");
    let why = match beyond {
        Beyond::Stated => {
            let kept = out.result.as_object_mut().context("no result")?;
            for key in ["handoff", "layers", "record"] {
                kept.remove(key);
            }
            if let Some(handoff) = handoff {
                kept.insert("handoff".into(), handoff);
            }
            return Ok((out, true));
        }
        // Only the recovery of its debt stands.
        Beyond::Unprepared => {
            failed.result = json!({});
            if let Some(paid) = result.get("owed_end") {
                failed.result["owed_end"] = paid.clone();
            }
            if let Some(handoff) = handoff {
                failed.result["handoff"] = handoff;
            }
            "the turn acted without preparing"
        }
        // These give no result: what was left in the tree is unknown, and the
        // saved start and checkpoint are what the recovery goes by.
        Beyond::Unconfirmed => {
            failed.model_ran = out.model_ran;
            "the turn acted before its preparation was confirmed"
        }
        Beyond::Model => {
            failed.model_ran = true;
            "the turn ran a model that it had not prepared"
        }
    };
    failed.diagnostics.insert("error".into(), json!(why));
    Ok((failed, false))
}

impl Job {
    /// An older roles refuses a flag it does not know, and so cannot run a bound turn that
    /// it would not prepare.
    fn flags(&self) -> &'static [&'static str] {
        if self.turn["binding"].is_u64() {
            &["--json", "--prepared-v1"]
        } else {
            &["--json"]
        }
    }

    fn outcome(&self, bus: &Bus, result: &Value) -> Result<TurnOut> {
        // Only the bridge stamps identity, admission, outcome and timing.
        let mut diagnostics = serde_json::Map::new();
        let mend = self.turn.get("mend").is_some();
        for key in [
            "trigger",
            "actions",
            "summary",
            "error",
            "thinking",
            "files_changed",
            "runbook",
        ] {
            if mend && key == "trigger" {
                continue;
            }
            if let Some(value) = result["record"].get(key) {
                diagnostics.insert(key.into(), value.clone());
            }
        }
        // `ready_refused` goes on as roles states it: whether it fits the end is for the
        // reader to check (evt.bridge.turn.v3).
        for key in ["progress", "note", "ready_refused"] {
            if mend && key == "note" {
                continue;
            }
            if let Some(value) = result["failure"].get(key) {
                diagnostics.insert(key.into(), value.clone());
            }
        }
        // v2 TurnRecord names the outcome's explanation "error".
        if let Some(why) = result["why"]
            .as_str()
            .or_else(|| result["failure"]["why"].as_str())
        {
            let error = match diagnostics.get("error").and_then(Value::as_str) {
                Some(text) if !text.contains(why) => format!("{why}: {text}"),
                Some(text) => text.to_owned(),
                None => why.to_owned(),
            };
            diagnostics.insert(
                "error".into(),
                json!(error.chars().take(512).collect::<String>()),
            );
        }
        let out = TurnOut {
            diagnostics,
            outcome: result["outcome"]
                .as_str()
                .context("missing outcome")?
                .into(),
            model_ran: result.get("run").is_some(),
            result: result.clone(),
            last_message: None,
            said: Default::default(),
            unstarted: None,
            ending: result.get("failure").map(|f| f["ending"].clone()),
        };
        ensure!(
            (out.outcome == "failed") == out.ending.is_some(),
            "inconsistent ending"
        );
        // The command accepts an arbitrary ending object. Reject bad results
        // here, where finish can still settle the turn as a command crash.
        if out.ending.is_some() {
            ensure!(
                result["failure"]["turn_id"] == self.id,
                "failure belongs to another turn"
            );
        }
        bus.check(
            "evt.bridge.turn.v3",
            &out.end_event(&self.turn, bus.hub.clock().now())?,
        )?;
        Ok(out)
    }
}

async fn write_control(
    input: &mut (impl tokio::io::AsyncWrite + Unpin),
    reply: &Value,
) -> std::io::Result<()> {
    let write = async {
        input.write_all(format!("{reply}\n").as_bytes()).await?;
        input.flush().await
    };
    // An exiting turn may close stdin before we finish reading its result.
    match write.await {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

async fn run_command(
    mut child: tokio::process::Child,
    job: &Job,
    handler: &Handler,
    starts: Starts,
) -> Result<(Value, Option<tokio::fs::File>)> {
    let Starts {
        mut control,
        early,
        waits,
        ..
    } = starts;
    drop(waits);
    let mut input = child.stdin.take().unwrap();
    for line in &early {
        write_control(&mut input, line).await?;
    }
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut decoder = output::Output::default();
    let mut result = None;
    loop {
        let frame = {
            // Sending control replies must not cancel a pending spool write.
            let read = decoder.read(&mut output, result.is_some());
            tokio::pin!(read);
            loop {
                tokio::select! {
                    Some(reply) = control.recv() => {
                        write_control(&mut input, &reply).await?;
                    }
                    frame = &mut read => break frame?,
                }
            }
        };
        let Some((value, last_message)) = frame else {
            break;
        };
        if let Some(warning) = value.get("warning") {
            handler.warning(warning).await?;
        } else {
            result = Some((value, last_message));
        }
    }
    drop(input);
    if !child.wait().await?.success() {
        return Err(Failed::new(result.as_ref().map(|(said, _)| said)).into());
    }
    let (result, last_message) = result.context("no result")?;
    check_result(job, handler, &result)?;
    Ok((result, last_message))
}

fn check_result(job: &Job, handler: &Handler, result: &Value) -> Result<()> {
    let args = [&["--request", "turn.json"], job.flags()].concat();
    let contract = if job.request.get("mend").is_some() {
        "cmd.roles.turn.v5"
    } else {
        "cmd.roles.turn.v3"
    };
    handler.bus.check(
        contract,
        &json!({"args":args,"request":job.request,"exit":0,"result":result}),
    )
}

/// The result of a played command, whose other lines go where the endpoint takes them. As
/// with a real one, nothing may follow the result.
pub(super) async fn take_played(said: Vec<Value>, job: &Job, handler: &Handler) -> Result<Value> {
    let mut result = None;
    for line in said {
        ensure!(result.is_none(), "output after result");
        if line.get("prepared").is_some() {
            let reply = handler.prepared(&line).await;
            ensure!(reply.get("accepted").is_some(), "not prepared: {reply}");
        } else {
            result = Some(line);
        }
    }
    let result = result.context("no result")?;
    check_result(job, handler, &result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_failure_requires_its_own_turn_and_a_valid_ending() {
        let bus = Bus::test_bus();
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({
                "host":"host-a","runtime":"codex","family":"gpt","account":"login","model":"model-a"
            }),
            text: String::new(),
        };
        let clock = bus.hub.clock();
        let (env, body) = Draft::new("note.assign", json!({})).stamp("coordinator", clock.as_ref());
        let msg = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let job = Job::new(&cfg, &Value::Null, 1, &msg, 1, clock.now());
        let mut result = json!({"outcome":"failed","failure":{"turn_id":job.id,
                "ending":{"kind":"crashed","exit":1},"why":"runtime exited",
                "progress":"tested","note":{"seq":1,"kind":"assign","from":"controller"}}});
        let end = job
            .outcome(&bus, &result)
            .unwrap()
            .end_event(&job.turn, clock.now())
            .unwrap();
        assert_eq!(end["progress"], "tested");
        assert_eq!(end["note"], result["failure"]["note"]);
        assert_eq!(end["error"], "runtime exited");
        result["failure"]["turn_id"] = json!("20261219T120000Z-host-a-desk-1");
        assert!(job.outcome(&bus, &result).is_err());
        result["failure"]["turn_id"] = json!(job.id);
        result["failure"]["ending"] = json!({"kind":"unknown"});
        assert!(job.outcome(&bus, &result).is_err());

        let mut blocked = json!({"outcome":"blocked","why":"no checkout"});
        let end = job
            .outcome(&bus, &blocked)
            .unwrap()
            .end_event(&job.turn, clock.now())
            .unwrap();
        assert_eq!(end["error"], "no checkout");
        blocked["record"] = json!({
            "id":"other","seat":{"kind":"control","name":"other"},"outcome":"clean","can_write":true,
            "trigger":[],"actions":[{"kind":"status","at":"20261219T120000Z"}],
            "summary":"stopped","error":"no checkout","files_changed":2,
            "thinking":{"kind":"summary","runtime":"codex","text":"checked"},
            "runbook":{"key":"controller.runbook","revision":7}
        });
        let end = job
            .outcome(&bus, &blocked)
            .unwrap()
            .end_event(&job.turn, clock.now())
            .unwrap();
        for key in [
            "trigger",
            "actions",
            "summary",
            "error",
            "files_changed",
            "thinking",
            "runbook",
        ] {
            assert_eq!(end[key], blocked["record"][key], "{key}");
        }
        assert_eq!(end["id"], job.id);
        assert_eq!(end["seat"], cfg.seat());
        assert_eq!(end["outcome"], "blocked");
        assert_eq!(end["can_write"], false);
        blocked["record"]["files_changed"] = json!(-1);
        assert!(job.outcome(&bus, &blocked).is_err());
    }

    #[test]
    fn a_refused_ending_is_checked_and_carries_its_message() {
        let bus = Bus::test_bus();
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({
                "host":"host-a","runtime":"codex","family":"gpt","account":"login","model":"model-a"
            }),
            text: String::new(),
        };
        let clock = bus.hub.clock();
        let (env, body) = Draft::new("note.assign", json!({})).stamp("coordinator", clock.as_ref());
        let msg = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let job = Job::new(&cfg, &Value::Null, 1, &msg, 1, clock.now());
        let why = "provider refused: content policy";
        let ending = json!({"kind":"refused","why":why});
        let record = json!({"phase":"failed","id":job.id,"host":"host-a","seat":cfg.seat(),
            "started_at":job.turn["started_at"],"ended_at":utc_stamp(clock.now()),"notes":[],
            "family":"gpt","can_write":false,"outcome":"failed","ending":ending});
        let mut result = json!({"outcome":"failed","messages":[],"record":record,
            "failure":{"turn_id":job.id,"why":why,"ending":ending}});
        let args = ["--request", "turn.json", "--json"];
        bus.check(
            "cmd.roles.turn.v3",
            &json!({"args":args,"request":job.request,"exit":0,"result":result}),
        )
        .unwrap();
        let end = job
            .outcome(&bus, &result)
            .unwrap()
            .end_event(&job.turn, clock.now())
            .unwrap();
        assert_eq!(end["phase"], "failed");
        assert_eq!(end["outcome"], "failed");
        assert_eq!(end["ending"], ending);
        assert_eq!(end["error"], why);
        for bad in [
            json!({"kind":"refused"}),
            json!({"kind":"refused","why":""}),
        ] {
            result["failure"]["ending"] = bad;
            assert!(job.outcome(&bus, &result).is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_decision_can_race_the_turn_closing_stdin() {
        let (mut input, reader) = tokio::io::duplex(128);
        drop(reader);
        write_control(&mut input, &json!({"decision":{"action":"end"}}))
            .await
            .unwrap();
    }

    #[test]
    fn a_start_failure_keeps_the_step_and_os_error_without_local_paths() {
        #[derive(Debug)]
        struct WithPath {
            path: String,
            inner: std::io::Error,
        }
        impl std::fmt::Display for WithPath {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{} at path {}", self.inner, self.path)
            }
        }
        impl std::error::Error for WithPath {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.inner)
            }
        }
        let secret = ["/", "var", "/host-secret/req.tmp"].concat();
        let wrapped = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            WithPath {
                path: secret.clone(),
                inner: std::io::Error::from_raw_os_error(libc::EACCES),
            },
        );
        let err: anyhow::Error = NotStarted::new("request file", wrapped).into();
        let out = TurnOut::crashed(&err);
        let text = out.diagnostics["error"].as_str().unwrap();
        assert!(
            text.starts_with("the turn's command did not start"),
            "{text}"
        );
        assert!(text.contains("request file"), "{text}");
        assert!(
            text.contains(&format!("os error {}", libc::EACCES)),
            "{text}"
        );
        assert!(!text.contains(&secret), "{text}");

        // Without an OS error code, the step and error kind stay and the path does not.
        let plain = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("cannot create {secret}"),
        );
        let err: anyhow::Error = NotStarted::new("request file", plain).into();
        let out = TurnOut::crashed(&err);
        let text = out.diagnostics["error"].as_str().unwrap();
        assert!(
            text.starts_with("the turn's command did not start"),
            "{text}"
        );
        assert!(text.contains("request file"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
        assert!(!text.contains(&secret), "{text}");
    }

    /// hgl-ai#8587: the reason that roles gives is in the end of the turn, in the words of the
    /// log. Without one the end states none, and no reader counts it as the same one again.
    #[test]
    fn a_failed_command_states_the_error_that_it_printed() {
        let bus = Bus::test_bus();
        let now = bus.hub.clock().now();
        let turn = json!({"started_at":"20261231T183000Z",
            "start":{"phase":"started","id":"20261231T183000Z-host-a-review-1","host":"host-a",
                "seat":{"kind":"worker","role":"review","repo":"demo","issue":12},
                "task":{"repo":"demo","issue":12},"binding":1,"family":null,"can_write":false,
                "started_at":"20261231T183000Z","notes":[{"id":"note-1","seq":1}]}});
        let end = |said: Option<Value>| {
            let error = anyhow::Error::from(Failed::new(said.as_ref()));
            let end = TurnOut::crashed(&error).end_event(&turn, now).unwrap();
            bus.check("evt.bridge.turn.v3", &end).unwrap();
            assert_eq!(end["ending"], json!({"kind":"crashed"}));
            (error.to_string(), end.get("error").cloned())
        };
        let (logged, stated) = end(Some(json!({"error":"no room\nfor the tree"})));
        assert_eq!(logged, r"roles turn failed: no room\nfor the tree");
        assert_eq!(stated, Some(json!(logged)));

        // Multibyte text is bounded by characters, not UTF-8 bytes, to match the event schema.
        let prefix = Failed::TEXT.chars().count() + ": ".chars().count();
        for count in [300, Failed::MAX_CHARS - prefix] {
            let accents = "é".repeat(count);
            let (logged, stated) = end(Some(json!({"error":accents})));
            assert_eq!(logged, format!("{}: {accents}", Failed::TEXT));
            assert_eq!(stated, Some(json!(logged)));
        }
        let over = "é".repeat(Failed::MAX_CHARS - prefix + 1);
        let (logged, stated) = end(Some(json!({"error":over})));
        assert_eq!(logged.chars().count(), Failed::MAX_CHARS, "{logged}");
        assert!(logged.ends_with('…'), "{logged}");
        assert_eq!(stated, Some(json!(logged)));

        // A secret is masked before the text is cut, also where the cut is within it.
        let secret = format!("ghp_{}", "a1".repeat(18));
        for before in [0, 470, 490] {
            let text = format!("{} token={secret} {}", "x".repeat(before), "é".repeat(600));
            let (logged, stated) = end(Some(json!({"error":text})));
            assert!(!logged.contains("ghp_"), "{logged}");
            assert!(!logged.contains("token="), "{logged}");
            assert_eq!(logged.chars().count(), Failed::MAX_CHARS, "{logged}");
            assert!(logged.ends_with('…'), "{logged}");
            assert_eq!(stated, Some(json!(logged)));
        }

        for said in [
            None,
            Some(json!({"outcome":"clean"})),
            Some(json!({"error":7})),
            Some(json!({"error":" \n"})),
        ] {
            assert_eq!(end(said), ("roles turn failed".into(), None));
        }
    }

    fn not_started(code: i32) -> NotStarted {
        NotStarted::new("spawn", std::io::Error::from_raw_os_error(code))
    }

    /// hgl-ai#7576: a start that finds no file or process left waits, in whatever seat, and
    /// health says so meanwhile, with the limit that the last try found reached.
    #[tokio::test]
    async fn a_start_without_a_file_or_process_left_is_tried_again() {
        let mut bus = Bus::test_bus();
        let link = outage::Link::new(bus.hub.clone(), Default::default());
        bus.link = Some(link.clone());
        let clock = kit::ScriptedClock::at_epoch();
        let (_control, rx) = mpsc::channel(4);
        let mut starts = Starts::new(&bus, "turn-1", rx);
        starts.clock = Arc::new(clock.clone());
        assert!(link.room_check().is_none());
        let limit = kit::nofile::in_force().unwrap();
        let files = if limit == libc::RLIM_INFINITY {
            "the bridge's limit on open files".to_owned()
        } else {
            format!("the bridge's limit of {limit} open files")
        };
        let limits = [
            (libc::EMFILE, files.as_str()),
            (libc::ENFILE, "the host's limit on open files"),
            (libc::EAGAIN, "the limit on processes"),
        ];
        for (code, limit) in limits {
            let mut again = std::pin::pin!(starts.again(not_started(code)));
            assert!(futures::poll!(&mut again).is_pending(), "{code}");
            let line = link.room_check().unwrap().line();
            assert!(
                line.starts_with("warn") && line.contains("1 turn"),
                "{line}"
            );
            assert!(line.contains(limit), "{line}");
            assert_eq!(line.matches("is reached").count(), 1, "{line}");
            clock.advance(chrono::Duration::seconds(START_AGAIN_S));
            again.await.unwrap();
        }
        // Turns that wait for different limits are each named.
        let other = link.no_room(outage::Lack::Files);
        let line = link.room_check().unwrap().line();
        assert!(
            line.contains(&files) && line.contains("on processes"),
            "{line}"
        );
        drop(other);
        // Another cause ends the turn, with the reason.
        let error = starts.again(not_started(libc::ENOENT)).await.unwrap_err();
        let out = TurnOut::crashed(&error);
        assert!(
            out.diagnostics["error"]
                .as_str()
                .unwrap()
                .contains("os error 2")
        );
        drop(starts);
        assert!(link.room_check().is_none());
    }

    #[tokio::test]
    async fn a_turn_that_waits_to_start_ends_when_asked_and_at_a_stop() {
        let mut bus = Bus::test_bus();
        let link = outage::Link::new(bus.hub.clone(), Default::default());
        bus.link = Some(link.clone());
        let (control, rx) = mpsc::channel(4);
        let mut starts = Starts::new(&bus, "turn-1", rx);
        starts.clock = Arc::new(kit::ScriptedClock::at_epoch());
        let go_on = json!({"decision":{"action":"go-on","after_secs":60},"reason":"wait"});
        let end = json!({"decision":{"action":"end"},"reason":"the seat moved"});
        control.send(go_on.clone()).await.unwrap();
        control.send(end).await.unwrap();
        let asked = starts.again(not_started(libc::EMFILE)).await.unwrap_err();
        // What is not an end is for the command, once it runs.
        assert_eq!(starts.early, [go_on]);

        // The stop comes during the wait, and holds for one that begins after it.
        let stop = {
            let mut again = std::pin::pin!(starts.again(not_started(libc::EMFILE)));
            assert!(futures::poll!(&mut again).is_pending());
            link.stop();
            again.await.unwrap_err()
        };
        assert_eq!(stop.downcast_ref(), Some(&EndedFirst::Stop));
        let later = starts.again(not_started(libc::EAGAIN)).await.unwrap_err();
        assert_eq!(later.downcast_ref(), Some(&EndedFirst::Stop));

        let turn = json!({"started_at":"20261231T183000Z",
            "start":{"phase":"started","id":"20261231T183000Z-host-a-review-1","host":"host-a",
                "seat":{"kind":"worker","role":"review","repo":"demo","issue":12},
                "task":{"repo":"demo","issue":12},"binding":1,"family":null,"can_write":false,
                "started_at":"20261231T183000Z","notes":[{"id":"note-1","seq":1}]}});
        let undo = || give_back::Undo {
            asks: vec![json!({"id":"ask-a"})],
            ..Default::default()
        };
        // Only a stop gives the turn back.
        let out = TurnOut::ended_first(stop.downcast_ref().unwrap(), undo());
        assert_eq!(out.unstarted, Some(undo()));
        {
            let out = TurnOut::ended_first(asked.downcast_ref().unwrap(), undo());
            assert!(out.unstarted.is_none());
            let end = out.end_event(&turn, bus.hub.clock().now()).unwrap();
            bus.check("evt.bridge.turn.v3", &end).unwrap();
            let ending = json!({"kind":"controller-ended","reason":"the seat moved"});
            assert_eq!(end["ending"], ending);
            // No reason that a reader could count as the same one again.
            assert!(end.get("error").is_none());
        }
    }

    crate::integration_items!("src_role_service_tests.rs");
}
