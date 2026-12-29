//! v2 RoleService::turn at the roles command boundary.
use super::*;
use crate::note_send::{ENDPOINT_ENV, Endpoint, Handler, TOKEN_ENV};
use sha2::{Digest, Sha256};
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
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
    /// The lock of the task's tree, for as long as the command runs.
    pub tree: Option<Arc<SeatLock>>,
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
    /// The command's result, whole. Null where it gave none.
    pub result: Value,
    pub said: note_send::Said,
}

impl TurnOut {
    pub fn failed(kind: &str) -> Self {
        Self {
            outcome: "failed".into(),
            ending: Some(json!({"kind":kind})),
            model_ran: false,
            diagnostics: Default::default(),
            result: Value::Null,
            said: Default::default(),
        }
    }

    /// The end of a turn that gave no result. Of the errors only that of a command that
    /// did not start is stated: another can quote what the command said.
    pub fn crashed(error: &anyhow::Error) -> Self {
        let mut out = Self::failed("crashed");
        if let Some(why) = error.downcast_ref::<NotStarted>() {
            let why: String = why.to_string().chars().take(512).collect();
            out.diagnostics.insert("error".into(), json!(why));
        }
        out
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

pub(super) async fn turn(
    program: PathBuf,
    job: Job,
    handler: Handler,
    rx: mpsc::Receiver<Value>,
) -> Result<TurnOut> {
    let endpoint = Endpoint::bind()
        .await
        .map_err(|e| NotStarted::new("endpoint", e))?;
    let (stop, stopped) = watch::channel(false);
    let run = async {
        let result = run_command(program, &job, &endpoint, &handler, rx).await;
        stop.send_replace(true);
        result
    };
    let (result, ()) = tokio::join!(run, endpoint.serve(stopped, &handler));
    let result = result?;
    finish_result(&job, &handler, result).await
}

/// Apply the command's result and deliver its messages through `handler`.
pub(super) async fn finish_result(job: &Job, handler: &Handler, result: Value) -> Result<TurnOut> {
    let (mut out, sends) = take(job, handler, &result).await?;
    if !sends {
        return Ok(out);
    }
    if job.turn["start"]["seat"]["kind"] == "worker"
        && let Some(message) = result["last_message"].as_str()
        && let Err(error) = archive_message(handler.bus.hub.as_ref(), &job.turn, message).await
    {
        tracing::warn!("closing message of {} could not be archived: {error}", job.id);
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
            if let Some(summary) = out.diagnostics.remove("summary") {
                failed.diagnostics.insert("summary".into(), summary);
            }
            // A close whose notes did not all go runs again; the task is
            // not over meanwhile.
            if closing.is_some() {
                failed.result["unsent"] = json!(true);
            }
            if let Some(unknown) = error.downcast_ref::<requests::Unknown>() {
                failed
                    .diagnostics
                    .insert("error".into(), json!(unknown.to_string()));
            }
            if let Some(unfit) = error.downcast_ref::<ways::Unfit>() {
                failed
                    .diagnostics
                    .insert("error".into(), json!(unfit.to_string()));
            }
            out = failed;
            break;
        }
    }
    out.said = handler.said();
    Ok(out)
}

/// Keep large messages in shared storage without growing the seat document or
/// the turn event. Write the first part last so readers only see complete archives.
async fn archive_message(hub: &dyn Hub, turn: &Value, message: &str) -> Result<()> {
    let id = turn["end_id"].as_str().context("missing turn end ID")?;
    ensure!(kit::hub::is_id(id), "invalid turn end ID");
    let key = format!("doc.bridge.turn-message.{id}");
    let mut rest = message;
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let end = rest.floor_char_boundary(rest.len().min(64 * 1024));
        let (part, tail) = rest.split_at(end);
        parts.push(part);
        rest = tail;
    }
    // The roles command's entire result is at most 4 MiB on the wire.
    ensure!(parts.len() <= 65, "closing message too large");
    for (index, text) in parts.iter().enumerate().rev() {
        let name = format!("{key}.{index}");
        let value = json!({"text":text,"parts":parts.len()});
        if let Err(error) = hub.doc_create(&name, value.clone()).await
            && hub.doc_get(&name).await?.is_none_or(|doc| doc.value != value)
        {
            return Err(error.into());
        }
    }
    Ok(())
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
    fn outcome(&self, bus: &Bus, result: &Value) -> Result<TurnOut> {
        // Only the bridge stamps identity, admission, outcome and timing.
        let mut diagnostics = serde_json::Map::new();
        for key in [
            "trigger",
            "actions",
            "summary",
            "error",
            "thinking",
            "files_changed",
            "runbook",
        ] {
            if let Some(value) = result["record"].get(key) {
                diagnostics.insert(key.into(), value.clone());
            }
        }
        for key in ["progress", "note"] {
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
            said: Default::default(),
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
    program: PathBuf,
    job: &Job,
    endpoint: &Endpoint,
    handler: &Handler,
    mut control: mpsc::Receiver<Value>,
) -> Result<Value> {
    // An older roles refuses a flag it does not know, and so cannot run a
    // bound turn that it would not prepare.
    let flags: &[&str] = if job.turn["binding"].is_u64() {
        &["--json", "--prepared-v1"]
    } else {
        &["--json"]
    };
    let file = tempfile::NamedTempFile::new().map_err(|e| NotStarted::new("request file", e))?;
    serde_json::to_writer(file.as_file(), &job.request)
        .map_err(|e| NotStarted::new("write request", e.into()))?;
    let mut child = Command::new(program)
        .args(["turn", "--request"])
        .arg(file.path())
        .args(flags)
        .env(ENDPOINT_ENV, endpoint.address())
        .env(TOKEN_ENV, endpoint.token())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| NotStarted::new("spawn", e))?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap().take(4 * 1024 * 1024 + 1));
    let mut line = Vec::new();
    let mut result = None;
    loop {
        tokio::select! {
            Some(reply)=control.recv() => {
                write_control(&mut input, &reply).await?;
            }
            read=output.read_until(b'\n',&mut line) => {
                if read?==0 {break}
                ensure!(result.is_none(),"output after result");
                let value:Value=serde_json::from_slice(&line)?;
                line.clear();
                if let Some(warning)=value.get("warning") {
                    handler.warning(warning).await?;
                } else {result=Some(value);}
            }
        }
    }
    drop(input);
    ensure!(
        output.get_ref().limit() > 0 && child.wait().await?.success(),
        "roles turn failed"
    );
    let result = result.context("no result")?;
    let args = [&["--request", "turn.json"], flags].concat();
    handler.bus.check(
        "cmd.roles.turn.v3",
        &json!({"args":args,"request":job.request,"exit":0,"result":result}),
    )?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_large_closing_message_is_archived_on_utf8_boundaries() {
        let player = kit::testing::player::Player::new(&[PathBuf::from("../../contracts")]).unwrap();
        let hub = player.connect(&player.identity("bridge"));
        let turn = json!({"end_id":"turn-end"});
        let head = "a".repeat(65535);
        let tail = "é\n\nSecond paragraph.";
        let message = format!("{head}{tail}");
        archive_message(hub.as_ref(), &turn, &message).await.unwrap();
        archive_message(hub.as_ref(), &turn, &message).await.unwrap();
        for (i, text) in [head.as_str(), tail].into_iter().enumerate() {
            let part = hub.doc_get(&format!("doc.bridge.turn-message.turn-end.{i}"))
                .await.unwrap().unwrap();
            assert_eq!(part.value, json!({"text":text,"parts":2}));
        }
    }

    #[test]
    fn a_command_failure_requires_its_own_turn_and_a_valid_ending() {
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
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
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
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
}
