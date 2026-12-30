//! `hgl-ai issue new` (`cmd.roles.issue.v1`, hgl-ai#4456): a worker proposes a follow-up
//! issue from its turn, and the architect a change to a layer (hgl-ai#3433, hgl-ai#5110). It is
//! one `req.forge.write` through the turn's relay, and the bridge checks it again and says in
//! the text who proposed it.
use crate::{
    ask::Flags,
    job,
    note_send::TurnSend,
    prepared::exchange,
    redact::{escape, redact},
    relay::{MAX_REPLY, WRITE},
};
use anyhow::{Context, Result, anyhow, ensure};
use hgl_ai_kit::{
    HubError, Reply, State,
    clock::parse_stamp,
    command::{Done, WithValue},
    hub::relay::RELAY_ENV,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    future::Future,
    io::{self, BufRead},
    net::SocketAddr,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};

/// The turn's ID. An adaptor gives `HGL_AI_TURN` a value of its own, as the marker of the
/// run's processes, so a command cannot take the turn from there.
pub const TURN_ENV: &str = "HGL_AI_TURN_ID";
/// The repository of a worker's task. `HGL_AI_SEAT` is a name to show, and nothing reads it.
pub const REPO_ENV: &str = "HGL_AI_TURN_REPO";
/// The layers of an architect's `note.distil` turn, as a JSON map from `--layer` name to
/// repository (or null where the layer cannot be used).
pub const LAYERS_ENV: &str = "HGL_AI_TURN_LAYERS";

enum Mode {
    Worker {
        repo: String,
    },
    Lines {
        layers: BTreeMap<String, Option<String>>,
    },
}

/// The turn that the command runs in.
struct Turn {
    address: SocketAddr,
    id: String,
    mode: Mode,
}

impl Turn {
    fn detect(env: &crate::Env) -> Result<Self> {
        let get = |key: &str| {
            env.get(OsStr::new(key))
                .and_then(|v| v.to_str())
                .filter(|v| !v.is_empty())
                .context("issue new needs a worker's turn that reaches its bridge")
        };
        let address: SocketAddr = get(RELAY_ENV)?
            .parse()
            .with_context(|| format!("{RELAY_ENV} is no address"))?;
        ensure!(
            address.ip().is_loopback(),
            "{RELAY_ENV} is no loopback address"
        );
        let id = get(TURN_ENV)?.into();
        let mode = match env
            .get(OsStr::new(LAYERS_ENV))
            .and_then(|v| v.to_str())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => {
                let layers: BTreeMap<String, Option<String>> = serde_json::from_str(raw)
                    .with_context(|| format!("{LAYERS_ENV} is invalid"))?;
                ensure!(!layers.is_empty(), "{LAYERS_ENV} names no layer");
                Mode::Lines { layers }
            }
            None => Mode::Worker {
                repo: get(REPO_ENV)?.into(),
            },
        };
        Ok(Self { address, id, mode })
    }
}

#[derive(Debug)]
struct Proposal {
    title: String,
    body: String,
    unit: Option<String>,
    layer: Option<String>,
}

fn parse(args: &[String], input: &mut dyn BufRead) -> Result<Proposal> {
    let known = ["--title", "--body", "--body-file", "--unit", "--layer"];
    let mut flags = Flags::read(args, &known, &[], input)?;
    let title = flags.get("--title").context("missing --title")?;
    let title = redact(title.trim());
    ensure!(
        !title.is_empty() && !title.contains(char::is_control),
        "a title is one line of text"
    );
    let body = flags.text("--body", "--body-file")?;
    let body = redact(&body.context("give one of --body and --body-file")?);
    ensure!(!body.trim().is_empty(), "an empty body");
    let unit = flags.get("--unit");
    // As file.unit.v1 has it: no reader takes a `unit:` label with another name.
    let name = |s: &String| job::matches(s, r"^[a-z][a-z0-9-]{0,31}$");
    ensure!(
        unit.as_ref().is_none_or(name),
        "--unit takes the name of one unit, without `unit:`: a small letter, then at most 31 small \
         letters, digits and `-`"
    );
    let layer = flags.get("--layer");
    if let Some(layer) = &layer {
        crate::lines::Layer::parse(layer).map_err(anyhow::Error::msg)?;
    }
    Ok(Proposal {
        title,
        body,
        unit,
        layer,
    })
}

/// The turn's start, by its ID, as the forge writes a time.
pub fn started(turn: &str) -> Option<String> {
    let at = turn.get(..16).filter(|_| job::turn_id(turn))?;
    parse_stamp(at)?;
    Some(format!(
        "{}-{}-{}T{}:{}:{}Z",
        &at[..4],
        &at[4..6],
        &at[6..8],
        &at[9..11],
        &at[11..13],
        &at[13..15]
    ))
}

/// The repository and the relay `send` request. The same command in the same turn gives the
/// same write, key and time included: the forge adaptor binds a key to the whole of it, and
/// never frees it. In a layer-lines turn the layer is in the key (same key whether `--layer`
/// names it or the sole note does), so the same text for two layers of one repository is two
/// writes.
fn write(turn: &Turn, p: &Proposal) -> Result<(String, Value)> {
    let first = started(&turn.id).with_context(|| format!("{TURN_ENV} is no turn's ID"))?;
    match &turn.mode {
        Mode::Worker { repo } => {
            ensure!(
                p.layer.is_none(),
                "--layer is only for the architect's turn for layer lines"
            );
            let all = json!([turn.id, repo, p.title, p.body, p.unit]).to_string();
            let key = format!("issue:{:x}", Sha256::digest(all));
            let labels: Vec<_> = p.unit.iter().map(|unit| format!("unit:{unit}")).collect();
            let body = json!({
                "op": "create_issue",
                "key": key,
                "repo": repo,
                "title": p.title,
                "body": p.body,
                "labels": labels,
                "first_attempt": first
            });
            Ok((repo.clone(), json!({"kind": WRITE, "body": body})))
        }
        Mode::Lines { layers } => {
            ensure!(
                p.unit.is_none(),
                "a task for a layer takes no label: leave out --unit"
            );
            let layer = match &p.layer {
                Some(layer) => layer.clone(),
                None if layers.len() == 1 => layers.keys().next().unwrap().clone(),
                None => {
                    let named = layers.keys().cloned().collect::<Vec<_>>().join(", ");
                    anyhow::bail!(
                        "missing --layer: name which layer this proposal is for ({named})"
                    );
                }
            };
            let repo = match layers.get(&layer) {
                Some(Some(repo)) => repo.clone(),
                Some(None) => {
                    anyhow::bail!("no task can be opened for layer `{layer}` in this turn");
                }
                None => {
                    anyhow::bail!("this turn has no note for layer `{layer}`");
                }
            };
            let all = json!([turn.id, layer, p.title, p.body]).to_string();
            let key = format!("issue:{:x}", Sha256::digest(all));
            let body = json!({
                "op": "create_issue",
                "key": key,
                "repo": repo,
                "title": p.title,
                "body": p.body,
                "labels": [],
                "first_attempt": first
            });
            Ok((repo, json!({"kind": WRITE, "layer": layer, "body": body})))
        }
    }
}

pub async fn send_in_turn(
    env: &crate::Env,
    args: &[String],
    input: &mut dyn BufRead,
) -> Result<Done> {
    let token = TurnSend::detect(env, "issue new")?.token();
    let turn = Turn::detect(env)?;
    let (repo, send) = write(&turn, &parse(args, input)?)?;
    let made = ask(TcpStream::connect(turn.address), token, &send).await?;
    let mut text = format!("{repo}#{}", made["number"]);
    if made.get("commented").is_some() {
        text += "\nAdded as a comment on the open task.";
    } else if made["created"] == false {
        text += "\nAn earlier try had made it, and nothing was written now.";
    }
    Ok(Done::new(made, text))
}

/// Exit 1. The result has the reason as it came, and only the terminal's text is escaped.
fn refused(why: &str) -> anyhow::Error {
    WithValue::new(anyhow!(escape(why)), json!({"error":why})).into()
}

/// Exit 10: whether the issue was made is not known here.
fn unanswered(why: &str, id: Option<&str>) -> anyhow::Error {
    let text = format!(
        "no answer came on the new issue: {why}. Run the same command again: in this turn it \
         makes no second issue"
    );
    let mut value = json!({"error":text});
    if let Some(id) = id {
        value["id"] = json!(id);
    }
    let error = HubError::Unreachable {
        url: "the turn's relay".into(),
        reason: escape(why),
    };
    WithValue::new(anyhow::Error::new(error).context(escape(&text)), value).into()
}

/// Send it, and wait for its answer. The role ends the wait: it gives the bridge's line, or
/// closes the connection where none came in time.
async fn ask<S: AsyncRead + AsyncWrite + Unpin>(
    connect: impl Future<Output = io::Result<S>>,
    token: &str,
    send: &Value,
) -> Result<Value> {
    let body = &send["body"];
    let mut written = false;
    let came = async {
        let stream = connect.await?;
        exchange(stream, token, ("send", send), MAX_REPLY, &mut written).await
    }
    .await;
    let line = match came {
        Ok(line) => line,
        Err(e) if written => return Err(unanswered(&e.to_string(), None)),
        Err(e) => {
            let why = format!("the turn's relay was not reached, and nothing was sent ({e})");
            return Err(unanswered(&why, None));
        }
    };
    if line.is_empty() {
        return Err(unanswered("the relay closed without one", None));
    }
    let reply: Value = serde_json::from_slice(&line).unwrap_or_default();
    if let Some(why) = reply["error"].as_str() {
        return Err(match reply["unknown"].as_str() {
            Some(id) => unanswered(why, Some(id)),
            None => refused(why),
        });
    }
    let Some((_, reply)) = Reply::of(&reply["ok"]) else {
        return Err(unanswered("the relay's line is no reply", None));
    };
    if reply.state == State::Refused {
        return Err(refused(&reply.with_reason().reason.unwrap_or_default()));
    }
    let made = reply.value.unwrap_or_default();
    let number = made["number"].as_u64().filter(|n| *n > 0);
    let commented = made.get("commented");
    if made["key"] != body["key"]
        || number.is_none()
        || commented.is_some_and(|c| c.as_u64() != number)
    {
        return Err(unanswered("the reply names no issue", None));
    }
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_UNREACHABLE, exit_code_for};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, duplex};

    const TURN: &str = "20261219T083000Z-host-a-impl-demo-12-1-1";

    fn proposal(args: &[&str]) -> Result<Proposal> {
        let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
        parse(&args, &mut "from the input".as_bytes())
    }

    fn written(turn: &str, args: &[&str]) -> Value {
        let turn = Turn {
            address: ([127, 0, 0, 1], 9).into(),
            id: turn.into(),
            mode: Mode::Worker {
                repo: "demo".into(),
            },
        };
        write(&turn, &proposal(args).unwrap()).unwrap().1["body"].clone()
    }

    fn for_layers(layers: &[(&str, Option<&str>)], args: &[&str]) -> Result<(String, Value)> {
        let map = layers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
            .collect();
        let turn = Turn {
            address: ([127, 0, 0, 1], 9).into(),
            id: TURN.into(),
            mode: Mode::Lines { layers: map },
        };
        write(&turn, &proposal(args)?)
    }

    #[test]
    fn the_write_has_the_task_s_repository_the_turn_s_start_and_one_label() {
        let args = ["--title", " A limit ", "--body-file", "-", "--unit=tester"];
        let body = written(TURN, &args);
        assert_eq!(
            body,
            json!({"op":"create_issue","key":body["key"],"repo":"demo","title":"A limit",
                "body":"from the input","labels":["unit:tester"],
                "first_attempt":"2026-12-19T08:30:00Z"})
        );
        let key = body["key"].as_str().unwrap();
        assert!(job::matches(key, "^issue:[0-9a-f]{64}$"), "{key}");
        let plain = written(TURN, &["--title", "A limit", "--body", "x"]);
        assert_eq!(plain["labels"], json!([]));
    }

    #[test]
    fn the_same_command_in_the_turn_is_the_same_write_and_any_other_is_not() {
        let args = ["--title", "A", "--body", "x", "--unit", "tester"];
        let first = written(TURN, &args);
        assert_eq!(first, written(TURN, &args));
        let later = "20261219T093000Z-host-a-impl-demo-12-1-2";
        for other in [
            written(later, &args),
            written(TURN, &["--title", "B", "--body", "x", "--unit", "tester"]),
            written(TURN, &["--title", "A", "--body", "y", "--unit", "tester"]),
            written(TURN, &["--title", "A", "--body", "x", "--unit", "builder"]),
            written(TURN, &args[..4]),
        ] {
            assert_ne!(first["key"], other["key"], "{other}");
        }
    }

    #[test]
    fn layer_flag_belongs_to_the_architect_s_turn_and_keys_each_layer_apart() {
        // Worker turn refuses --layer.
        let worker = Turn {
            address: ([127, 0, 0, 1], 9).into(),
            id: TURN.into(),
            mode: Mode::Worker {
                repo: "demo".into(),
            },
        };
        let p = proposal(&["--title", "A", "--body", "x", "--layer", "core"]).unwrap();
        assert!(
            write(&worker, &p)
                .unwrap_err()
                .to_string()
                .contains("--layer")
        );

        // Single layer: same write and key with or without --layer.
        let one = [("role:reviewer", Some("wrapper"))];
        let implicit = for_layers(&one, &["--title", "A", "--body", "x"]).unwrap();
        let explicit = for_layers(
            &one,
            &["--title", "A", "--body", "x", "--layer", "role:reviewer"],
        )
        .unwrap();
        assert_eq!(implicit, explicit);
        assert_eq!(implicit.0, "wrapper");
        assert_eq!(implicit.1["layer"], "role:reviewer");

        // Two layers in one repository: --layer is required, and same text gives two keys.
        let two = [
            ("core", Some("wrapper")),
            ("role:reviewer", Some("wrapper")),
            ("role:designer", None),
        ];
        assert!(
            for_layers(&two, &["--title", "A", "--body", "x"])
                .unwrap_err()
                .to_string()
                .contains("missing --layer")
        );
        let core = for_layers(&two, &["--title", "A", "--body", "x", "--layer", "core"]).unwrap();
        let rev = for_layers(
            &two,
            &["--title", "A", "--body", "x", "--layer", "role:reviewer"],
        )
        .unwrap();
        assert_ne!(core.1["body"]["key"], rev.1["body"]["key"]);

        // Refused: --unit, unknown layer, unusable layer, bad --layer syntax.
        for (args, why) in [
            (
                &[
                    "--title", "A", "--body", "x", "--layer", "core", "--unit", "roles",
                ][..],
                "--unit",
            ),
            (
                &["--title", "A", "--body", "x", "--layer", "project:demo"],
                "no note for layer",
            ),
            (
                &["--title", "A", "--body", "x", "--layer", "role:designer"],
                "no task can be opened",
            ),
            (
                &["--title", "A", "--body", "x", "--layer", "session"],
                "expected --layer",
            ),
        ] {
            let e = for_layers(&two, args).unwrap_err().to_string();
            assert!(e.contains(why), "{args:?}: {e}");
        }
    }

    #[test]
    fn a_bad_command_line_is_refused_before_anything_is_sent() {
        let whole = ["--title", "A", "--body", "x"];
        let long = "a".repeat(32);
        let longest = proposal(&[&whole[..], &["--unit", &long]].concat());
        assert_eq!(longest.unwrap().unit, Some(long));
        let long = "a".repeat(33);
        for (args, why) in [
            (&["--body", "x"][..], "missing --title"),
            (&["--title", " ", "--body", "x"], "one line"),
            (&["--title", "a\nb", "--body", "x"], "one line"),
            (&["--title", "A"], "give one of"),
            (&["--title", "A", "--body", " "], "an empty body"),
            (
                &[&whole[..], &["--body-file", "-"]].concat()[..],
                "give one of",
            ),
            (
                &[&whole[..], &["--unit", "unit:a"]].concat()[..],
                "one unit",
            ),
            (&[&whole[..], &["--unit", ""]].concat()[..], "one unit"),
            (
                &[&whole[..], &["--unit", "Tester"]].concat()[..],
                "one unit",
            ),
            (
                &[&whole[..], &["--unit", "seat_claude"]].concat()[..],
                "one unit",
            ),
            (&[&whole[..], &["--unit", "3d"]].concat()[..], "one unit"),
            (&[&whole[..], &["--unit", &long]].concat()[..], "one unit"),
            (
                &[&whole[..], &["--layer", "bad"]].concat()[..],
                "expected --layer",
            ),
            (
                &[&whole[..], &["--repo", "other"]].concat()[..],
                "unexpected",
            ),
            (
                &[&whole[..], &["--label", "ready"]].concat()[..],
                "unexpected",
            ),
            (&[&whole[..], &["--title", "B"]].concat()[..], "twice"),
        ] {
            let e = proposal(args).unwrap_err().to_string();
            assert!(e.contains(why), "{args:?}: {e}");
        }
        for bad in ["t", "20261319T083000Z-host-a-1", "20261219T083000Z"] {
            assert_eq!(started(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_worker_s_turn_with_a_relay_has_the_command() {
        let all = [
            (RELAY_ENV, "127.0.0.1:9"),
            (TURN_ENV, TURN),
            (REPO_ENV, "demo"),
        ];
        let env = |pairs: &[(&str, &str)]| -> crate::Env {
            let pair = |(k, v): &(&str, &str)| ((*k).into(), (*v).into());
            pairs.iter().map(pair).collect()
        };
        assert!(Turn::detect(&env(&all)).is_ok());
        for missing in 0..all.len() {
            let mut some = all.to_vec();
            some.remove(missing);
            let why = Turn::detect(&env(&some)).err().unwrap().to_string();
            assert!(why.contains("needs a worker's turn"), "{why}");
        }
        let layers = [
            (RELAY_ENV, "127.0.0.1:9"),
            (TURN_ENV, TURN),
            (LAYERS_ENV, r#"{"core":"wrapper"}"#),
        ];
        assert!(Turn::detect(&env(&layers)).is_ok());
        let mut away = all;
        away[0].1 = "192.0.2.1:9";
        assert!(Turn::detect(&env(&away)).is_err());
    }

    /// The outcome where the relay takes the request and gives `line`.
    async fn answered(line: &str) -> Result<Value> {
        let body = written(TURN, &["--title", "A", "--body", "x"]);
        let send = json!({"kind": WRITE, "body": body});
        let line = line.replace("KEY", body["key"].as_str().unwrap());
        let (theirs, ours) = duplex(4096);
        let relay = async {
            let mut theirs = BufReader::new(theirs);
            let mut asked = String::new();
            theirs.read_line(&mut asked).await.unwrap();
            theirs.write_all(line.as_bytes()).await.unwrap();
            serde_json::from_str::<Value>(&asked).unwrap()
        };
        let (made, asked) = tokio::join!(ask(async { Ok(ours) }, "secret", &send), relay);
        assert_eq!(asked, json!({"token":"secret","send":send}));
        made
    }

    #[tokio::test]
    async fn an_issue_a_refusal_and_no_answer_are_three_outcomes() {
        let made = answered(
            "{\"ok\":{\"id\":\"r1\",\"state\":\"done\",\"value\":{\"op\":\"create_issue\",\
             \"key\":\"KEY\",\"number\":13,\"created\":true}}}\n",
        );
        assert_eq!(made.await.unwrap()["number"], 13);

        let commented = answered(
            "{\"ok\":{\"id\":\"r1\",\"state\":\"done\",\"value\":{\
             \"key\":\"KEY\",\"number\":42,\"commented\":42}}}\n",
        )
        .await
        .unwrap();
        assert_eq!(
            (&commented["number"], &commented["commented"]),
            (&json!(42), &json!(42))
        );

        let whole = "the key is another sender's: \"a\\b\"\na new write takes a new key";
        for line in [
            json!({"error":whole}),
            json!({"ok":{"id":"r1","state":"refused","reason":whole}}),
        ] {
            let e = answered(&format!("{line}\n")).await.unwrap_err();
            assert_eq!(
                (exit_code_for(&e), e.to_string()),
                (EXIT_FAIL, escape(whole))
            );
            assert!(!e.to_string().contains('\n'));
            let value = &e.downcast_ref::<WithValue>().unwrap().value;
            assert_eq!(*value, json!({ "error": whole }));
        }

        for (line, id) in [
            ("", None),
            ("{\"ok\":", None),
            ("{\"ok\":{\"id\":\"r1\",\"state\":\"accepted\"}}\n", None),
            (
                "{\"ok\":{\"id\":\"r1\",\"state\":\"done\",\"value\":{\"key\":\"other\",\"number\":1}}}\n",
                None,
            ),
            (
                "{\"ok\":{\"id\":\"r1\",\"state\":\"done\",\"value\":{\"key\":\"KEY\",\"number\":42,\"commented\":43}}}\n",
                None,
            ),
            (
                "{\"error\":\"late\",\"unknown\":\"req-1\"}\n",
                Some("req-1"),
            ),
        ] {
            let e = answered(line).await.unwrap_err();
            assert_eq!(exit_code_for(&e), EXIT_UNREACHABLE, "{line}: {e}");
            let value = &e.downcast_ref::<WithValue>().unwrap().value;
            assert_eq!(value["id"].as_str(), id, "{line}");
            let why = value["error"].as_str().unwrap();
            assert!(why.contains("Run the same command again"), "{why}");
        }
    }

    #[tokio::test]
    async fn a_relay_that_takes_no_connection_was_sent_nothing() {
        let none = async { Err::<tokio::io::DuplexStream, _>(io::ErrorKind::NotFound.into()) };
        let e = ask(none, "secret", &json!({})).await.unwrap_err();
        assert_eq!(exit_code_for(&e), EXIT_UNREACHABLE);
        let why = e.to_string();
        assert!(
            why.contains("nothing was sent") && !why.contains("secret"),
            "{why}"
        );
    }
}
