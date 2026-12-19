//! v2 RoleService::turn at the roles command boundary.
use super::*;
use crate::note_send::{ENDPOINT_ENV, Endpoint, Handler, TOKEN_ENV};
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
}

pub(super) struct TurnOut {
    pub outcome: String,
    pub ending: Option<Value>,
    pub model_ran: bool,
}

impl TurnOut {
    pub fn failed(kind: &str) -> Self {
        Self {
            outcome: "failed".into(),
            ending: Some(json!({"kind":kind})),
            model_ran: false,
        }
    }
}

pub(super) async fn turn(
    program: PathBuf,
    job: Job,
    handler: Handler,
    rx: mpsc::Receiver<Value>,
) -> Result<TurnOut> {
    let endpoint = Endpoint::bind().await?;
    let (stop, stopped) = watch::channel(false);
    let run = async {
        let result = run_command(program, &job, &endpoint, &handler, rx).await;
        stop.send_replace(true);
        result
    };
    let (result, ()) = tokio::join!(run, endpoint.serve(stopped, &handler));
    let result = result?;
    let mut out = job.outcome(&handler.bus, &result)?;
    for message in result["messages"].as_array().context("missing messages")? {
        if handler.send(message).await.is_err() {
            let mut failed = TurnOut::failed("crashed");
            failed.model_ran = out.model_ran;
            out = failed;
            break;
        }
    }
    Ok(out)
}

impl Job {
    fn outcome(&self, bus: &Bus, result: &Value) -> Result<TurnOut> {
        let out = TurnOut {
            outcome: result["outcome"]
                .as_str()
                .context("missing outcome")?
                .into(),
            model_ran: result.get("run").is_some(),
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
            bus.check(
                "evt.bridge.turn.v2",
                &out.end_event(&self.turn, bus.hub.clock().now())?,
            )?;
        }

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
    let file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(file.as_file(), &job.request)?;
    let mut child = Command::new(program)
        .args(["turn", "--request"])
        .arg(file.path())
        .arg("--json")
        .env(ENDPOINT_ENV, endpoint.address())
        .env(TOKEN_ENV, endpoint.token())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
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
    handler.bus.check(
        "cmd.roles.turn.v2",
        &json!({"args":["--request","turn.json","--json"],
        "request":job.request,"exit":0,"result":result}),
    )?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_failure_requires_its_own_turn_and_a_valid_ending() {
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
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
        let job = Job::new(&cfg, 1, &msg, 1, clock.now());
        let mut result = json!({"outcome":"failed","failure":{"turn_id":job.id,
                "ending":{"kind":"crashed","exit":1}}});
        assert!(job.outcome(&bus, &result).is_ok());
        result["failure"]["turn_id"] = json!("20261219T120000Z-host-a-desk-1");
        assert!(job.outcome(&bus, &result).is_err());
        result["failure"]["turn_id"] = json!(job.id);
        result["failure"]["ending"] = json!({"kind":"unknown"});
        assert!(job.outcome(&bus, &result).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_decision_can_race_the_turn_closing_stdin() {
        let (mut input, reader) = tokio::io::duplex(128);
        drop(reader);
        write_control(&mut input, &json!({"decision":{"action":"end"}}))
            .await
            .unwrap();
    }
}
