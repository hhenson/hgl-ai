//! `cmd.bridge.relay.v2` for a control seat's run (hgl-ai#3671): the turn's endpoint passes
//! its reads and requests to the bridge and gives the answer back as it is. The bridge
//! checks the role again and stamps what it sends. Its address and token stay here.
use crate::{
    Env,
    job::Job,
    limits::{Limits, RELAY_ANSWER},
    prepared::{Bridge, exchange},
    redact::single_line,
};
use hgl_ai_kit::command::MAX_REQUEST_BYTES;
use serde_json::Value;
use std::{future::Future, io};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};

const MAX_REPLY: u64 = MAX_REQUEST_BYTES as u64 * 7 + 128 * 1024;
/// What every control seat may send.
const ANY: [&str; 2] = ["req.builder.log", "req.tester.log"];
/// What the controller may send as well.
const CONTROLLER: [&str; 4] = [
    "req.rules.set",
    "req.builder.again",
    "req.tester.again",
    "req.coordinator.again",
];

/// Why an operation does not pass, if it does not.
fn refusal(control: bool, role: &str, operation: &str, value: &Value) -> Option<String> {
    if !control {
        return Some(format!(
            "the role {role} may not {operation}: only a control seat reaches the hub from its turn"
        ));
    }
    if operation != "send" {
        return None;
    }
    let kind = value["kind"].as_str().unwrap_or_default();
    if ANY.contains(&kind) || (role == "controller" && CONTROLLER.contains(&kind)) {
        return None;
    }
    let why = match kind.split('.').next() {
        Some("evt") => ": an event goes out with `hgl-ai note send`",
        Some("note") => ": a turn sends no note to another seat",
        Some("override") => ": only the operator sends an override",
        _ => "",
    };
    Some(format!("the role {role} may not send {kind}{why}"))
}

/// The commands of a run that has the relay, for its prompt.
pub fn commands(role: &str) -> String {
    let mut text = format!(
        "Commands that reach the hub from this turn\n{}",
        include_str!("../skills/control.md")
    );
    if role == "controller" {
        text += include_str!("../skills/controller.md");
    }
    text + include_str!("../skills/relay.md")
}

/// Pass one operation of the turn on. `Ok(None)` is a `send` that may be with its unit and
/// has no answer: the caller closes the connection without a line, since an `error` would
/// say that nothing was sent, and only the bridge knows the id that `unknown` gives.
pub async fn pass(
    bridge: Option<&Bridge>,
    job: &Job,
    operation: &str,
    value: &Value,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(why) = refusal(job.control(), &job.role, operation, value) {
        return Err(why);
    }
    let bridge = bridge.ok_or("this turn has no bridge to pass it to")?;
    let connect = TcpStream::connect(bridge.address);
    ask(&bridge.env, connect, &bridge.token, operation, value).await
}

async fn ask<S: AsyncRead + AsyncWrite + Unpin>(
    env: &Env,
    connect: impl Future<Output = io::Result<S>>,
    token: &str,
    operation: &str,
    value: &Value,
) -> Result<Option<Vec<u8>>, String> {
    let limits = Limits::read(env);
    let mut written = false;
    let answer = timeout(limits.get(&RELAY_ANSWER), async {
        exchange(
            connect.await?,
            token,
            (operation, value),
            MAX_REPLY,
            &mut written,
        )
        .await
    })
    .await;
    let why = match answer {
        Ok(Ok(line)) if line.ends_with(b"\n") => return Ok(Some(line)),
        Ok(Ok(_)) => "it gave no whole line".to_owned(),
        Ok(Err(e)) => single_line(&e.to_string(), 200),
        Err(_) => format!("none came in time, {}", limits.shown(&RELAY_ANSWER)),
    };
    if !written {
        return Err(format!(
            "the bridge was not reached, and nothing was sent: {why}"
        ));
    }
    if operation == "send" {
        tracing::warn!("a request of the run has no answer of the bridge: {why}");
        return Ok(None);
    }
    Err(format!("the bridge did not answer: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, duplex},
        time::Instant,
    };

    const LOG: &str = "req.builder.log";

    fn refused(control: bool, role: &str, kind: &str) -> Option<String> {
        refusal(control, role, "send", &json!({"kind":kind,"body":{}}))
    }

    #[test]
    fn each_role_passes_what_its_row_has_and_nothing_else() {
        let only_controller = [
            "req.rules.set",
            "req.builder.again",
            "req.tester.again",
            "req.coordinator.again",
        ];
        for role in ["controller", "architect", "designer", "triage"] {
            for operation in ["read", "list"] {
                assert_eq!(refusal(true, role, operation, &json!({})), None);
            }
            for kind in [LOG, "req.tester.log"] {
                assert_eq!(refused(true, role, kind), None);
            }
            for kind in only_controller {
                let passes = refused(true, role, kind).is_none();
                assert_eq!(passes, role == "controller", "{role} {kind}");
            }
            for (kind, why) in [
                ("evt.roles.done", "`hgl-ai note send`"),
                ("note.report", "no note to another seat"),
                ("override.forge", "only the operator"),
                ("req.builder.run", "may not send req.builder.run"),
                ("req.bridge.run", "may not send"),
                ("req.state.override", "may not send"),
                ("req.builder.log.v1", "may not send"),
                ("", "may not send"),
            ] {
                let got = refused(true, role, kind).unwrap();
                assert!(got.contains(why) && got.contains(role), "{kind}: {got}");
            }
            assert!(refusal(true, role, "send", &json!({"kind":[LOG]})).is_some());
        }
        // A worker passes nothing, whatever its role is called.
        for role in ["implementor", "reviewer", "pin-updater", "controller"] {
            for operation in ["read", "list"] {
                let got = refusal(false, role, operation, &json!({})).unwrap();
                assert!(got.contains(&format!("{role} may not {operation}")));
            }
            for kind in only_controller.into_iter().chain(ANY) {
                assert!(refused(false, role, kind).is_some());
            }
        }
    }

    #[test]
    fn the_prompt_names_the_commands_of_the_row() {
        for (role, more) in [("controller", true), ("architect", false)] {
            let text = commands(role);
            for command in ["hgl-ai status", "hgl-ai build log", "hgl-ai test log"] {
                assert!(text.contains(command), "{role}: {text}");
            }
            for command in ["rules set", "build again", "test again"] {
                assert_eq!(text.contains(command), more, "{role}: {command}");
            }
        }
    }

    /// Ask a played bridge at the other end of a pipe that holds `room` bytes.
    async fn played<F: Future<Output = ()>>(
        room: usize,
        operation: &str,
        bridge: impl FnOnce(DuplexStream) -> F,
    ) -> Result<Option<String>, String> {
        let state = tempfile::tempdir().unwrap();
        let env = Env::from([("XDG_STATE_HOME".into(), state.path().into())]);
        let (theirs, ours) = duplex(room);
        let value = json!({"kind":LOG,"body":{}});
        let asked = ask(&env, async { Ok(ours) }, "secret", operation, &value);
        let (got, ()) = tokio::join!(asked, bridge(theirs));
        got.map(|line| line.map(|l| String::from_utf8(l).unwrap()))
    }

    async fn line(bridge: &mut DuplexStream) -> Value {
        let mut line = String::new();
        BufReader::new(bridge).read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn the_answer_comes_back_as_it_is_and_the_request_has_the_bridge_s_token() {
        // Neither its order nor its spaces nor a field that nobody knows is changed.
        let answer = "{ \"unknown\":\"req-1\", \"error\":\"no answer\",\"new\":1e2 }\n";
        for operation in ["read", "list", "send"] {
            let got = played(4096, operation, |mut bridge| async move {
                let asked = json!({"kind":LOG,"body":{}});
                assert_eq!(
                    line(&mut bridge).await,
                    json!({"token":"secret",operation:asked})
                );
                bridge.write_all(answer.as_bytes()).await.unwrap();
            });
            assert_eq!(got.await.unwrap().as_deref(), Some(answer));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_send_that_was_written_ends_without_a_line() {
        for operation in ["read", "list", "send"] {
            let unanswered = |got: Result<Option<String>, String>, why: &str| match got {
                Ok(None) => assert_eq!(operation, "send"),
                Err(e) => {
                    assert_ne!(operation, "send", "{e}");
                    assert!(e.contains("did not answer") && e.contains(why), "{e}");
                }
                Ok(Some(line)) => panic!("{line}"),
            };
            // It closes, with nothing or in the middle of its line.
            for part in ["", "{\"ok\":"] {
                let closes = played(4096, operation, |mut bridge| async move {
                    line(&mut bridge).await;
                    bridge.write_all(part.as_bytes()).await.unwrap();
                });
                unanswered(closes.await, "no whole line");
            }
            // It is slower than the wait, which is longer than its own 60 s.
            let start = Instant::now();
            let slow = played(4096, operation, |mut bridge| async move {
                line(&mut bridge).await;
                tokio::time::sleep(Duration::from_secs(74)).await;
                bridge.write_all(b"{").await.unwrap();
                tokio::time::sleep(Duration::from_secs(600)).await;
            });
            unanswered(slow.await, "[roles] relay_answer is 75s");
            assert_eq!(start.elapsed(), Duration::from_secs(674));

            // It never had the whole line: it closes first, or does not read on.
            for closes in [true, false] {
                let got = played(16, operation, |bridge| async move {
                    if !closes {
                        tokio::time::sleep(Duration::from_secs(600)).await;
                    }
                    drop(bridge);
                });
                let why = got.await.unwrap_err();
                assert!(why.contains("nothing was sent"), "{operation}: {why}");
            }
        }
    }

    #[tokio::test]
    async fn a_bridge_that_takes_no_connection_was_sent_nothing() {
        let state = tempfile::tempdir().unwrap();
        let env = Env::from([("XDG_STATE_HOME".into(), state.path().into())]);
        for operation in ["read", "list", "send"] {
            let none = async { Err::<DuplexStream, _>(io::ErrorKind::ConnectionRefused.into()) };
            let got = ask(&env, none, "secret", operation, &json!({})).await;
            let why = got.unwrap_err();
            assert!(why.contains("nothing was sent"), "{why}");
            assert!(!why.contains("secret"), "{why}");
        }
    }
}
