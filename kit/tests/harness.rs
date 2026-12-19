//! The harness on units that break their contracts, the command tests and the command
//! player.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hgl_ai_kit::command::{self, Command, Done};
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::{OPERATOR, Player};
use hgl_ai_kit::{Changed, Ctx, Draft, Handled, Message, Override, Service, Unit, WayOutcome};
use serde_json::json;

hgl_ai_kit::command_player_test!();

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn contracts() -> Vec<PathBuf> {
    vec![
        contract::common(),
        manifest().join("tests/fixtures/contracts"),
    ]
}

/// A `unit.toml` in a directory of its own, which goes when the test is done with it.
struct UnitTomlFile(PathBuf);

impl std::ops::Deref for UnitTomlFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for UnitTomlFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            drop(std::fs::remove_dir_all(dir));
        }
    }
}

fn unit_toml(text: &str) -> UnitTomlFile {
    let dir = std::env::temp_dir().join(format!("kit-harness-{}", hgl_ai_kit::hub::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("unit.toml"), text).unwrap();
    UnitTomlFile(dir.join("unit.toml"))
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
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .consume(&["evt.feed.say"])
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

/// Keeps a record for itself, and one that another unit reads.
struct Keeper;

#[async_trait]
impl Unit for Keeper {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        let id = &m.env.id;
        for name in [
            format!("doc.keeper.mine.{id}"),
            format!("doc.keeper.shelf.{id}"),
        ] {
            // An id may come twice: written once.
            match ctx.hub.doc_create(&name, json!({ "of": id })).await {
                Ok(_) | Err(hgl_ai_kit::HubError::Conflict { .. }) => {}
                Err(e) => panic!("{e}"),
            }
        }
        Handled::Done
    }
}

/// units/README.md, rule 8: a record that a unit keeps for itself needs no contract; one
/// that a contract names is in `provides`.
#[tokio::test]
async fn a_record_of_its_own_needs_no_contract() {
    let toml = unit_toml("name = \"keeper\"\nconsumes = [\"evt.feed.say.v1\"]\n");
    let start = |hub| {
        Service::new("keeper", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .consume(&["evt.feed.say"])
            .start(Keeper)
    };
    let report = contract::service(&contracts(), &toml, start).await;
    let all = report.findings.join("\n");
    assert!(
        all.contains(", of doc.keeper.shelf.v1, which unit.toml does not provide"),
        "{all}"
    );
    assert!(!all.contains("doc.keeper.mine"), "{all}");
    let toml = unit_toml(
        "name = \"keeper\"\nconsumes = [\"evt.feed.say.v1\"]\nprovides = [\"doc.keeper.shelf.v1\"]\n",
    );
    let report = contract::service(&contracts(), &toml, start).await;
    assert!(
        report.findings.iter().all(|f| f.contains("bad/")),
        "{:?}",
        report.findings
    );
}

#[tokio::test]
async fn a_unit_that_reads_none_of_what_it_consumes_is_found() {
    let toml = unit_toml("name = \"deaf\"\nconsumes = [\"evt.feed.say.v1\"]\n");
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("deaf", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .start(Careless)
    })
    .await;
    assert_eq!(
        report.findings,
        ["deaf consumes evt.feed.say.v1 but reads no subject of it"]
    );
}

/// A unit with a way of its own, which names the request in what it changed.
struct Marker;

#[async_trait]
impl Unit for Marker {
    async fn way(&self, _: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        let mark = format!("{} from {} for {}", req.env.id, req.env.sender, ov.reason);
        WayOutcome::Done(Changed {
            set_aside: vec![mark],
            ..Changed::default()
        })
    }
}

#[tokio::test]
async fn a_way_of_the_unit_is_given_the_request() {
    let mut player = Player::new(&contracts()).unwrap();
    let mut running = Service::new("marker", "v1", player.connect("marker"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .ways(&["mark"])
        .start(Marker)
        .await
        .unwrap();
    let body = json!({ "way": "mark", "item": { "id": "x" }, "reason": "why" });
    let id = player.ask("marker", "override", body).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    let record = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.subject == "evt.marker.override")
        .unwrap()
        .decode()
        .unwrap()
        .body;
    assert_eq!(
        record["set_aside"],
        json!([format!("{id} from {OPERATOR} for why")])
    );
    running.stop().await.unwrap();
}

struct Echo;

impl Command for Echo {
    fn unit(&self) -> &str {
        "echo"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<Done> {
        let text = ctx.request.as_ref().and_then(|r| r["text"].as_str());
        match text.filter(|t| !t.is_empty()) {
            Some(t) if ctx.args.iter().any(|a| a == "--loud") => Ok(Done::new(
                json!({ "said": t.to_uppercase() }),
                t.to_uppercase(),
            )),
            Some(t) => Ok(Done::new(json!({ "said": t }), t)),
            None => anyhow::bail!("nothing to say"),
        }
    }
}

#[test]
fn the_command_tests() {
    let toml = unit_toml("name = \"echo\"\nprovides = [\"cmd.echo.say.v1\"]\n");
    let report = contract::command(&contracts(), &toml, &Echo);
    report.assert_clean();
    assert_eq!(report.played.len(), 6);
}

/// Accepts all that it is given.
struct Lax;

impl Command for Lax {
    fn unit(&self) -> &str {
        "echo"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
        Ok(Done::new(json!({ "said": "hi" }), "hi"))
    }
}

/// A bad example fails, also one whose example says `exit: 0`.
#[test]
fn a_command_that_accepts_a_bad_example_is_found() {
    let toml = unit_toml("name = \"echo\"\nprovides = [\"cmd.echo.say.v1\"]\n");
    let all = contract::command(&contracts(), &toml, &Lax)
        .findings
        .join("\n");
    assert!(all.contains("bad/2.json: a bad example exits 0"), "{all}");
}

/// Says the wrong thing, and cannot reach the hub when it should refuse its input.
struct Wrong;

impl Command for Wrong {
    fn unit(&self) -> &str {
        "echo"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<Done> {
        match ctx.request.as_ref().and_then(|r| r["text"].as_str()) {
            Some("") | None => Err(hgl_ai_kit::HubError::Unreachable {
                url: "nats://hub".into(),
                reason: "no route".into(),
            }
            .into()),
            Some(_) => Ok(Done::new(
                json!({ "said": "something else", "more": 1 }),
                "",
            )),
        }
    }
}

#[test]
fn a_command_that_prints_or_exits_otherwise_is_found() {
    let toml = unit_toml("name = \"echo\"\nprovides = [\"cmd.echo.say.v1\"]\n");
    let report = contract::command(&contracts(), &toml, &Wrong);
    let all = report.findings.join("\n");
    assert!(
        all.contains("bad/1.json: exit 10, where the example has 1"),
        "{all}"
    );
    // A bad one's result, where its example has one, is what it printed.
    assert!(all.contains(r#"bad/3.json: it printed {"error":"#), "{all}");
    assert!(
        all.contains(r#"ok/1.json: it printed {"more":1,"said":"something else"}, where the example has {"said":"hi"}"#),
        "{all}"
    );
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

/// The child of the closed-stdout tests: with `KIT_CLOSED` set, it is that probe.
#[test]
fn kit_closed_probe() {
    #[cfg(unix)]
    if let Some(mode) = std::env::var_os("KIT_CLOSED") {
        std::process::exit(closed::probe(mode.to_str().unwrap_or_default()));
    }
}

/// v2's `crates/hgl-ai/tests/closed_stdout.rs`, on a unit's command: a closed reader is
/// a normal end of a pipeline (hgl-ai#1318). The probe runs in a process of its own, so
/// no concurrent fork holds the read end open (hgl-ai#1772).
#[cfg(all(unix, feature = "integration"))]
mod closed_stdout {
    use std::process::Command;

    fn probe(mode: &str) -> std::process::Output {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "kit_closed_probe",
                "--exact",
                "--quiet",
                "--test-threads",
                "1",
            ])
            .env("KIT_CLOSED", mode)
            .output()
            .unwrap()
    }

    #[test]
    fn a_command_exits_successfully_without_a_panic() {
        let output = probe("stdout");
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    }

    #[test]
    fn a_closed_non_stdout_writer_returns_broken_pipe() {
        let output = probe("writer");
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}

#[cfg(unix)]
mod closed {
    use std::io::{self, Write};
    use std::os::fd::FromRawFd as _;

    /// A pipe whose read end is closed: its write end.
    fn closed_pipe() -> std::fs::File {
        let mut pipe = [0; 2];
        // SAFETY: pipe initializes two new file descriptors on success.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // SAFETY: pipe[0] is an open read descriptor owned by this process.
        assert_eq!(unsafe { libc::close(pipe[0]) }, 0);
        // SAFETY: pipe[1] is an open write descriptor owned by this process.
        unsafe { std::fs::File::from_raw_fd(pipe[1]) }
    }

    pub fn probe(mode: &str) -> i32 {
        let mut writer = closed_pipe();
        if mode == "writer" {
            return match writer.write_all(b"probe") {
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
                other => {
                    eprintln!("closed writer probe: {other:?}");
                    1
                }
            };
        }
        // The command's standard output is the closed pipe from here on.
        let _ = std::io::stdout().flush();
        use std::os::fd::AsRawFd as _;
        // SAFETY: both descriptors are open; 1 is this process's standard output.
        assert_eq!(unsafe { libc::dup2(writer.as_raw_fd(), 1) }, 1);
        let args = ["say", "--json", "--request", "-"].map(String::from);
        hgl_ai_kit::command::run(
            &super::Echo,
            &args,
            &mut &br#"{"text":"hi"}"#[..],
            &mut hgl_ai_kit::command::stdout().lock(),
            &mut io::stderr(),
        );
        hgl_ai_kit::println!("more");
        2
    }
}

/// Reads the keeper's shelf and asks the keeper to count, for each thing it is told; and
/// answers its own `ping`, or, as `refuses`, refuses every one.
struct Asker {
    refuses: bool,
}

#[async_trait]
impl Unit for Asker {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        if m.body["text"].as_str().is_none_or(str::is_empty) {
            return Handled::Refused("no text".into());
        }
        let shelf = ctx.hub.doc_get("doc.keeper.shelf.1").await;
        if !matches!(shelf, Ok(Some(_))) {
            return Handled::Stuck(format!("no shelf: {shelf:?}"));
        }
        let until = ctx.hub.clock().now() + chrono::Duration::hours(1);
        let count = Draft::new("req.keeper.count", json!({ "n": 1 })).id(&m.env.id);
        match ctx.hub.request(count, until).await {
            Ok(hgl_ai_kit::Answer::Reply(_)) => Handled::Done,
            other => Handled::Stuck(format!("no count: {other:?}")),
        }
    }

    async fn request(&self, _: &Ctx, m: &Message) -> hgl_ai_kit::Reply {
        match m.body["n"].as_u64() {
            Some(n) if n >= 1 && !self.refuses => hgl_ai_kit::Reply::value(json!(n)),
            _ => hgl_ai_kit::Reply::refused("not a ping"),
        }
    }
}

const ASKER: &str = "name = \"asker\"\nconsumes = [\"evt.feed.say.v1\", \"doc.keeper.shelf.v1\", \"req.keeper.count.v1\"]\nprovides = [\"req.asker.ping.v1\"]\n";

/// An answer that the player cannot give ends the run of a unit whose handler waits on
/// it: a finding, not a wait without end.
#[tokio::test]
async fn a_dependency_that_cannot_be_answered_is_a_finding() {
    let toml = unit_toml(ASKER);
    let report = contract::service_with(
        &contracts(),
        &toml,
        |player| player.hub.cut("reply.keeper.count", 0),
        |hub| {
            Service::new("asker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .consume(&["evt.feed.say"])
                .start(Asker { refuses: false })
        },
    )
    .await;
    let all = report.findings.join("\n");
    assert!(all.contains("req.keeper.count"), "{all}");
}

/// What the unit reads and asks of others is supplied and answered, and its own
/// requests are asked: each `ok` one answered, each `bad` one refused or unread.
#[tokio::test]
async fn a_unit_with_dependencies_is_supplied_and_answered() {
    for refuses in [false, true] {
        let toml = unit_toml(ASKER);
        let report = contract::service(&contracts(), &toml, |hub| {
            Service::new("asker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .consume(&["evt.feed.say"])
                .start(Asker { refuses })
        })
        .await;
        if refuses {
            let all = report.findings.join("\n");
            assert!(
                all.contains("req.asker.ping.v1.examples/ok/1.json: Reply"),
                "{all}"
            );
            assert_eq!(report.findings.len(), 1, "{all}");
        } else {
            report.assert_clean();
            assert!(
                report
                    .played
                    .iter()
                    .any(|p| p.ends_with("ping.v1.examples/bad/2.json"))
            );
        }
    }
}
