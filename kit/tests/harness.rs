//! The harness on units that break their contracts, the command tests and the command
//! player.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hgl_ai_kit::command::{Command, Done, Failure, Invocation};
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::{Ctx, Draft, Handled, Message, Service, Unit};
use serde_json::json;

hgl_ai_kit::command_player_test!();

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn contracts() -> Vec<PathBuf> {
    vec![manifest().join("tests/fixtures/contracts")]
}

fn unit_toml(text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kit-harness-{}", hgl_ai_kit::hub::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("unit.toml"), text).unwrap();
    dir.join("unit.toml")
}

/// Accepts everything, and publishes what it has no contract for.
struct Careless;

#[async_trait]
impl Unit for Careless {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        let said = Draft::new("evt.careless.said", json!({ "of": m.env.id })).id(&m.env.id);
        ctx.hub.publish(said).await.unwrap();
        Handled::Done
    }
}

#[tokio::test]
async fn a_unit_that_breaks_its_contracts_is_found() {
    let toml =
        unit_toml("name = \"careless\"\nconsumes = [\"evt.feed.say.v1\", \"evt.nothing.v1\"]\n");
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("careless", "v1", hub)
            .boot("b")
            .consume(&["evt.feed.>"])
            .start(Careless)
    })
    .await;
    let all = report.findings.join("\n");
    assert!(
        all.contains("names evt.nothing.v1, which is not under contracts/"),
        "{all}"
    );
    assert!(all.contains("bad/1.json: Done"), "{all}");
    assert!(
        all.contains("publishes evt.careless.said.v1, which unit.toml does not name"),
        "{all}"
    );
    assert!(all.contains("no contract evt.careless.said.v1"), "{all}");
}

#[tokio::test]
async fn a_unit_that_reads_none_of_what_it_consumes_is_found() {
    let toml = unit_toml("name = \"deaf\"\nconsumes = [\"evt.feed.say.v1\"]\n");
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("deaf", "v1", hub).boot("b").start(Careless)
    })
    .await;
    assert_eq!(
        report.findings,
        ["deaf consumes evt.feed.say.v1 but reads no subject of it"]
    );
}

struct Echo;

impl Command for Echo {
    fn unit(&self) -> &str {
        "echo"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, inv: &Invocation) -> Result<Done, Failure> {
        let text = inv.request.as_ref().and_then(|r| r["text"].as_str());
        match text.filter(|t| !t.is_empty()) {
            Some(t) if inv.args.iter().any(|a| a == "--loud") => Ok(Done::new(
                json!({ "said": t.to_uppercase() }),
                t.to_uppercase(),
            )),
            Some(t) => Ok(Done::new(json!({ "said": t }), t)),
            None => Err(Failure::failed("nothing to say")),
        }
    }
}

#[test]
fn the_command_tests() {
    let toml = unit_toml("name = \"echo\"\nprovides = [\"cmd.echo.say.v1\"]\n");
    let report = contract::command(&contracts(), &toml, &Echo);
    report.assert_clean();
    assert_eq!(report.played.len(), 4);
}

/// The stand-in is a real process, so it is of the integration tier.
#[cfg(feature = "integration")]
#[test]
fn the_command_player_answers_from_its_examples() {
    use hgl_ai_kit::testing::command_player::CommandPlayer;
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = std::env::temp_dir().join(format!("kit-player-{}", hgl_ai_kit::hub::new_id()));
    let player = CommandPlayer::new(&contracts(), "cmd.echo.say.v1", &dir).unwrap();
    let run = |args: &[&str]| {
        let mut child = Command::new(player.program())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"text":"hi"}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(
        run(&["say", "--loud", "--json", "--request", "-"]),
        (Some(0), "{\"said\":\"HI\"}\n".into())
    );
    assert_eq!(run(&["shout", "--json"]).0, Some(1));
    player.answer("1.json").unwrap();
    assert_eq!(run(&["shout"]), (Some(0), "{\"said\":\"hi\"}\n".into()));
    let runs = player.runs();
    assert_eq!(
        runs[0],
        json!({ "args": ["say", "--loud"], "request": { "text": "hi" } })
    );
    assert_eq!(runs.len(), 3);
    std::fs::remove_dir_all(dir).unwrap();
}
