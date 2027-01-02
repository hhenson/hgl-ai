//! `cmd.bridge.relay.v2` for a run (hgl-ai#3671, hgl-ai#4456): the turn's endpoint passes
//! its reads and requests to the bridge and gives the answer back as it is. The bridge
//! checks the role again and stamps what it sends. Its address and token stay here.
use crate::{
    Env,
    deputy::ROLE,
    job::Job,
    limits::{BUNDLE_LEAST, BUNDLE_MOST, Limits, RELAY_ANSWER},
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

pub const MAX_REPLY: u64 = MAX_REQUEST_BYTES as u64 * 7 + 128 * 1024;
/// A search of the forge adaptor's copy of the issues.
pub const FIND: &str = "req.forge.find";
/// A search of the owner's threads, or a place in one.
pub const THREADS: &str = "req.owner.find";
/// A write on the forge. The bridge takes only a new issue of the task's repository from a
/// worker. Triage has [`WRITES`], and no other control seat has one.
pub const WRITE: &str = "req.forge.write";
/// What a worker may send. It reads and lists nothing. The builder and the tester give it
/// the logs of its own task alone (hgl-ai#4334).
const WORKER: [&str; 4] = ["req.builder.log", "req.tester.log", FIND, WRITE];
/// What every control seat may send. The architect's turn for a layer's lines may send
/// [`WRITE`] too, as [`crate::lines::send`] has it.
const ANY: [&str; 3] = ["req.builder.log", "req.tester.log", FIND];
/// What the controller may send as well.
const CONTROLLER: [&str; 4] = [
    "req.rules.set",
    "req.builder.again",
    "req.tester.again",
    "req.coordinator.again",
];
/// The writes that triage may ask for (hgl-ai#4555).
const WRITES: [&str; 5] = [
    "create_issue",
    "post_comment",
    "add_label",
    "remove_label",
    "close_issue",
];

/// Why a write of the pass over `repo` does not pass, if it does not.
fn write_refusal(repo: &str, body: &Value) -> Option<String> {
    let op = body["op"].as_str().unwrap_or("a write without op");
    if !WRITES.contains(&op) {
        let may = WRITES.join(", ");
        return Some(format!("the role triage may not {op}: it may {may}"));
    }
    (body["repo"].as_str() != Some(repo))
        .then(|| format!("the role triage may not {op} there: this pass writes to {repo} alone"))
}

/// Why an operation does not pass, if it does not. What a write asks for is
/// [`write_refusal`]'s.
fn refusal(
    control: bool,
    role: &str,
    repo: &str,
    operation: &str,
    value: &Value,
) -> Option<String> {
    if operation != "send" {
        return (!control).then(|| {
            format!(
                "the role {role} may not {operation}: only a control seat reads the hub from its turn"
            )
        });
    }
    let kind = value["kind"].as_str().unwrap_or_default();
    if !control {
        return (!WORKER.contains(&kind)).then(|| {
            format!(
                "the role {role} may not send {kind}: a worker's relay is for `hgl-ai build log`, \
                 `hgl-ai test log`, `hgl-ai issues find` and `hgl-ai issue new`"
            )
        });
    }
    if ANY.contains(&kind)
        || (role == "controller" && CONTROLLER.contains(&kind))
        || (role == ROLE && kind == THREADS)
    {
        return None;
    }
    if role == "triage" && kind == WRITE {
        return write_refusal(repo, &value["body"]);
    }
    let why = match kind.split('.').next() {
        Some("evt") if matches!(role, "controller" | ROLE) => ": its turn sends no event",
        Some("evt") => ": an event goes out with `hgl-ai note send`",
        Some("note") => ": a turn sends no note to another seat",
        Some("override") => ": only the operator sends an override",
        _ => "",
    };
    Some(format!("the role {role} may not send {kind}{why}"))
}

/// Why a run of a control seat's last turn on a task may not ask this: it reads and looks up
/// only, whatever the seat's row has (hgl-ai#3424).
fn closing_refusal(role: &str, operation: &str, value: &Value) -> Option<String> {
    let kind = value["kind"].as_str().unwrap_or_default();
    (operation == "send" && !ANY.contains(&kind)).then(|| {
        format!("the role {role} may not send {kind} in its last turn on a task: it only reads")
    })
}

/// The commands that [`closing_refusal`] leaves, for the prompt.
pub fn lookups() -> String {
    format!(
        "Commands that reach the hub from this turn\n{}{}{}",
        include_str!("../skills/control.md"),
        include_str!("../skills/issue-show.md"),
        include_str!("../skills/relay.md")
    )
}

/// The commands of a run that has the relay, for its prompt, and triage's rule on bundles.
pub fn commands(role: &str, limits: &Limits) -> String {
    let mut text = format!(
        "Commands that reach the hub from this turn\n{}{}",
        include_str!("../skills/control.md"),
        include_str!("../skills/issue-show.md")
    );
    if role == "controller" {
        text += include_str!("../skills/controller.md");
    }
    if role == "triage" {
        text += include_str!("../skills/triage-issues.md");
    }
    text += include_str!("../skills/relay.md");
    if role == "triage" {
        text += &bundles(limits);
    }
    text
}

/// ROLE-28 of v2's `docs/roles.md`, with the figures in force.
fn bundles(limits: &Limits) -> String {
    let mut text = include_str!("../skills/triage.md").to_owned();
    for (place, count) in [("{least}", &BUNDLE_LEAST), ("{most}", &BUNDLE_MOST)] {
        text = text.replace(place, &limits.count(count).to_string());
    }
    let figures = limits.counts();
    format!("Bundle related issues\n{text}- The figures in force: {figures}.\n")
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
    if job.has_lines() && operation == "send" && value["kind"] == WRITE {
        return crate::lines::send(bridge, job, value).await;
    }
    if let Some(why) = refusal(job.control(), &job.role, job.repo(), operation, value) {
        return Err(why);
    }
    if job.closes()
        && let Some(why) = closing_refusal(&job.role, operation, value)
    {
        return Err(why);
    }
    if job.reported()
        && let Some(why) = crate::main_failure::refusal(operation, value)
    {
        return Err(why);
    }
    let bridge = bridge.ok_or("this turn has no bridge to pass it to")?;
    own(bridge, operation, value).await
}

/// Parse the `value` of a `done` hub reply returned by the bridge relay (`{"ok": reply}`),
/// or return a single-line error reason.
pub(crate) fn reply_value(line: &[u8]) -> Result<Value, String> {
    let reply: Value =
        serde_json::from_slice(line).map_err(|_| "the answer is no JSON".to_owned())?;
    if let Some(why) = reply["error"].as_str() {
        return Err(single_line(why, 300));
    }
    let Some((_, parsed)) = hgl_ai_kit::Reply::of(&reply["ok"]) else {
        return Err("the answer is no reply".into());
    };
    if parsed.state == hgl_ai_kit::State::Refused {
        let why = parsed.with_reason().reason.unwrap_or_default();
        return Err(single_line(&why, 300));
    }
    if parsed.state != hgl_ai_kit::State::Done {
        return Err("the request did not finish".into());
    }
    parsed
        .value
        .ok_or_else(|| "the reply has no value".to_owned())
}

/// One operation of the role itself, which no row limits. The answer is as [`pass`] has it.
pub async fn own(
    bridge: &Bridge,
    operation: &str,
    value: &Value,
) -> Result<Option<Vec<u8>>, String> {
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
        io::{
            AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream,
            duplex,
        },
        time::Instant,
    };

    const LOG: &str = "req.builder.log";

    fn refused(control: bool, role: &str, kind: &str) -> Option<String> {
        refusal(
            control,
            role,
            "demo",
            "send",
            &json!({"kind":kind,"body":{}}),
        )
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
                assert_eq!(refusal(true, role, "demo", operation, &json!({})), None);
            }
            for kind in [LOG, "req.tester.log", "req.forge.find"] {
                assert_eq!(refused(true, role, kind), None);
            }
            let send = json!({"kind":WRITE,"body":{"op":"close_issue","repo":"demo"}});
            let got = refusal(true, role, "demo", "send", &send);
            let why = format!("the role {role} may not send req.forge.write");
            assert_eq!(got, (role != "triage").then_some(why));
            for kind in only_controller {
                let passes = refused(true, role, kind).is_none();
                assert_eq!(passes, role == "controller", "{role} {kind}");
            }
            let event = match role {
                "controller" => "sends no event",
                _ => "`hgl-ai note send`",
            };
            for (kind, why) in [
                ("evt.roles.done", event),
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
            assert!(refusal(true, role, "demo", "send", &json!({"kind":[LOG]})).is_some());
        }
        // A worker passes the two logs and the two of the forge, whatever its role is called.
        for role in [
            "implementor",
            "reviewer",
            "debugger",
            "test-writer",
            "pin-updater",
            "controller",
        ] {
            for operation in ["read", "list"] {
                let got = refusal(false, role, "demo", operation, &json!({})).unwrap();
                assert!(got.contains(&format!("{role} may not {operation}")));
            }
            for kind in [LOG, "req.tester.log", FIND, WRITE] {
                assert_eq!(refused(false, role, kind), None);
            }
            for kind in only_controller.into_iter().chain([
                "req.builder.log.v1",
                "req.tester.log.v1",
                "req.tester.run",
                "req.forge.read",
                "req.forge.write.v1",
                "req.builder.run",
                "evt.roles.done",
                "note.report",
                "override.forge",
                "",
            ]) {
                let got = refused(false, role, kind).unwrap();
                assert!(
                    got.contains(&format!("{role} may not send {kind}")),
                    "{got}"
                );
            }
            assert!(refusal(false, role, "demo", "send", &json!({"kind":[LOG]})).is_some());
        }
    }

    #[test]
    fn the_deputy_reads_and_searches_and_asks_for_nothing_else() {
        for operation in ["read", "list"] {
            assert_eq!(refusal(true, ROLE, "", operation, &json!({})), None);
        }
        for kind in [LOG, "req.tester.log", FIND, THREADS] {
            assert_eq!(refused(true, ROLE, kind), None);
        }
        for kind in CONTROLLER.into_iter().chain([
            WRITE,
            "req.builder.run",
            "req.tester.run",
            "req.owner.answer",
            "req.lander.land",
            "req.deploy.roll",
            "note.said",
            "override.forge",
            "",
        ]) {
            assert!(refused(true, ROLE, kind).is_some(), "{kind}");
        }
        assert!(
            refused(true, ROLE, "evt.roles.question")
                .unwrap()
                .contains("sends no event")
        );
        // The search of the threads is the deputy's alone.
        for role in ["controller", "architect", "designer", "triage"] {
            assert!(refused(true, role, THREADS).is_some(), "{role}");
        }
    }

    #[test]
    fn triage_asks_for_its_own_writes_alone() {
        let asked = |body: Value| {
            let send = json!({"kind":WRITE,"body":body});
            refusal(true, "triage", "demo", "send", &send)
        };
        for op in WRITES {
            assert_eq!(asked(json!({"op":op,"repo":"demo"})), None);
            for other in [json!("example-repo"), json!(["demo"]), Value::Null] {
                let why = asked(json!({"op":op,"repo":other})).unwrap();
                assert!(why.contains("writes to demo alone"), "{why}");
            }
        }
        for op in [
            "rename_label",
            "set_dependency",
            "remove_dependency",
            "merge",
        ] {
            let why = asked(json!({"op":op})).unwrap();
            assert!(why.contains(&format!("may not {op}")), "{why}");
        }
        for body in [json!({}), json!({"op":["close_issue"]}), Value::Null] {
            assert!(asked(body).unwrap().contains("a write without op"));
        }
    }

    #[test]
    fn a_last_turn_on_a_task_only_reads() {
        let refused = |kind: &str| closing_refusal("controller", "send", &json!({"kind":kind}));
        for kind in ANY {
            assert_eq!(refused(kind), None);
        }
        for kind in CONTROLLER.into_iter().chain([WRITE, ""]) {
            assert!(refused(kind).is_some(), "{kind}");
        }
        assert_eq!(closing_refusal("controller", "read", &json!({})), None);
        let text = lookups();
        assert!(text.contains("hgl-ai status"), "{text}");
        for command in ["rules set", "hold set", "build again", "coordinator again"] {
            assert!(!text.contains(command), "{command}: {text}");
        }
    }

    #[test]
    fn the_prompt_names_the_commands_of_the_row() {
        for text in [lookups(), commands("triage", &Limits::default())] {
            assert_eq!(text.matches("hgl-ai issues show").count(), 1, "{text}");
        }
        for (role, more) in [("controller", true), ("architect", false)] {
            let text = commands(role, &Limits::default());
            assert!(!text.contains("bundle"), "{role}: {text}");
            for command in [
                "hgl-ai status",
                "hgl-ai build log",
                "hgl-ai test log",
                "hgl-ai issues find",
                "hgl-ai issues show REPO#N",
            ] {
                assert!(text.contains(command), "{role}: {text}");
            }
            assert!(!text.contains("hgl-ai issues list"), "{role}: {text}");
            for command in ["rules set", "build again", "test again"] {
                assert_eq!(text.contains(command), more, "{role}: {command}");
            }
        }
    }

    #[test]
    fn triage_has_the_rule_on_bundles_with_the_figures_in_force() {
        let state = tempfile::tempdir().unwrap();
        let file = state.path().join("host.toml");
        let env = Env::from([
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), state.path().into()),
        ]);
        let told = |table: &str, figures: [&str; 2]| {
            std::fs::write(&file, format!("[roles]\n{table}\n")).unwrap();
            let text = commands("triage", &Limits::read(&env));
            assert!(text.contains("hgl-ai status") && !text.contains("rules set"));
            assert!(!text.contains(['{', '}']), "{text}");
            for part in figures {
                assert!(text.contains(part), "{part}: {text}");
            }
            text
        };
        told(
            "",
            [
                "Start with 4 to 8 issues",
                "bundle_least is 4, bundle_most is 8.",
            ],
        );
        let set = "bundle_least = 3\nbundle_most = 6";
        let figures = [
            "Start with 3 to 6 issues",
            "bundle_least is 3, bundle_most is 6",
        ];
        let text = told(set, figures);
        // Items 7 and 9 of the rule (hgl-ai#4523).
        for part in [
            "neither bundled nor given out alone: it waits",
            "A work place for the compiler takes one bundle",
            "the bundles that landed since the last pass",
            "loses the label `ready`",
            "with no closing word",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // The lander refuses a landing that closes a member (hgl-ai#4555).
        assert!(!text.contains("Closes #"), "{text}");
        let kept = told("bundle_most = 0", figures);
        assert!(kept.contains("the last good value; the host file is refused: bundle_most"));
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

    #[tokio::test(start_paused = true)]
    async fn a_forge_write_stalled_at_its_newline_has_no_definite_outcome() {
        let state = tempfile::tempdir().unwrap();
        let env = Env::from([("XDG_STATE_HOME".into(), state.path().into())]);
        let value = json!({
            "kind": WRITE,
            "body": {
                "op": "create_issue",
                "key": "layer-issue",
                "repo": "demo",
                "title": "Record the layer issue",
                "body": "The layer needs a follow-up.",
                "labels": [],
                "first_attempt": "2026-12-26T12:00:00Z"
            }
        });
        let object = json!({"token":"secret","send":value}).to_string();
        let (mut bridge, stream) = duplex(object.len());

        let reply = ask(&env, async { Ok(stream) }, "secret", "send", &value)
            .await
            .unwrap();
        assert_eq!(reply, None);

        let mut received = Vec::new();
        bridge.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.as_slice(), object.as_bytes());
    }
}
