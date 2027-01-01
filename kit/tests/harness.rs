//! The harness on units that break their contracts, the command tests and the command
//! player.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hgl_ai_kit::command::{self, Command, Done};
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::{Fixtures, OPERATOR, Player};
use hgl_ai_kit::{
    Changed, Ctx, Draft, Handled, Message, Override, Reply, Service, Unit, WayOutcome,
};
use serde_json::json;

#[path = "../src/testing/data.rs"]
mod data;

hgl_ai_kit::command_player_test!();

fn contracts() -> Vec<PathBuf> {
    data::sample_contracts()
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
        // Of an id of its own: the event it read has that id in the stream.
        let id = format!("said-{}", m.env.id);
        let said = Draft::new("evt.careless.said", json!({ "of": m.env.id })).id(id);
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

/// What the player gives is input, also under the unit's own sender: a unit can consume
/// a kind that it provides. The same message published by the unit is checked.
#[tokio::test]
async fn a_message_given_under_the_units_own_sender_is_input() {
    let toml = unit_toml("name = \"feed\"\nconsumes = [\"evt.feed.say.v1\"]\n");
    let unit = hgl_ai_kit::testing::player::UnitToml::load(&toml).unwrap();
    let mut player = Player::new(&contracts()).unwrap();
    let (ok, _) = player.contracts.examples("evt.feed.say.v1").unwrap();
    let mut example = ok[0].value.clone();
    example["env"]["sender"] = json!("feed");
    player.give(&example, false).unwrap();
    let findings = player.check_published(&unit);
    assert!(findings.is_empty(), "{findings:?}");
    let said = Draft::new("evt.feed.say", example["body"].clone()).id("own");
    player.connect("feed").publish(said).await.unwrap();
    let findings = player.check_published(&unit);
    assert_eq!(
        findings,
        ["feed publishes evt.feed.say.v1, which unit.toml does not name"]
    );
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
/// Marks an `x` item, as `override.marker.v1` says, and refuses another; as `lax`, marks
/// any.
#[derive(Default)]
struct Marker {
    lax: bool,
}

#[async_trait]
impl Unit for Marker {
    async fn way(&self, _: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        let item = ov.item.id.as_deref().unwrap_or_default();
        if !self.lax && !item.starts_with('x') {
            return WayOutcome::Refused(format!("{item} is not an x item"));
        }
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
        .start(Marker::default())
        .await
        .unwrap();
    let body = json!({ "way": "mark", "item": { "id": "x" }, "reason": "why" });
    let id = player.ask("marker", "override", body.clone()).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    // The reply names what was set aside, also when it is asked again.
    let marks = json!([format!("{id} from {OPERATOR} for why")]);
    let done = Reply::value(json!({ "set_aside": marks }));
    let reply = player.reply(&id).unwrap();
    assert_eq!(Reply::of(&reply.body).unwrap(), (id.clone(), done.clone()));
    let again = json!({
        "env": { "id": id, "kind": "req.marker.override", "v": 1, "time": "20261218T000000Z",
                 "sender": OPERATOR, "until": "20261218T010000Z", "reply": "_INBOX.operator.again" },
        "body": body,
    });
    let again = serde_json::to_vec(&again).unwrap();
    player.hub.inject("req.marker.override", again);
    running
        .wait(|s| s.answered.iter().filter(|a| **a == id).count() == 2)
        .await;
    let reply = player.hub.take_reply("_INBOX.operator.again").unwrap();
    assert_eq!(
        Reply::of(&reply.body).unwrap(),
        (id.clone(), done.repeated())
    );
    let record = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.subject == "evt.marker.override")
        .unwrap()
        .decode()
        .unwrap()
        .body;
    assert_eq!(record["set_aside"], marks);
    running.stop().await.unwrap();
}

/// Refuses each override of its way.
struct Refuser;

#[async_trait]
impl Unit for Refuser {
    async fn way(&self, _: &Ctx, _: &Message, _: &Override) -> WayOutcome {
        WayOutcome::Refused("not today".into())
    }
}

const MARKER: &str = "name = \"marker\"\nprovides = [\"override.marker.v1\"]\n";

/// The examples of a unit's ways out are asked on its `req.<unit>.override`: each `ok`
/// one is done and each `bad` one refused, with a reply to it. A `skip` that names no
/// message held here is the kit's to refuse.
#[tokio::test]
async fn the_examples_of_a_units_ways_out_are_asked() {
    let toml = unit_toml(MARKER);
    let start = |ways: &'static [&'static str], lax: bool| {
        move |hub| {
            Service::new("marker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .ways(ways)
                .start(Marker { lax })
        }
    };
    let report = contract::service(&contracts(), &toml, start(&["mark"], false)).await;
    report.assert_clean();
    for played in ["ok/mark.json", "ok/skip.json", "bad/unknown-way.json"] {
        assert!(
            report.played.iter().any(|p| p.ends_with(played)),
            "{played}: {:?}",
            report.played
        );
    }
    // One that runs none of its declared ways refuses each.
    let report = contract::service(&contracts(), &toml, start(&[], false)).await;
    let all = report.findings.join("\n");
    assert!(all.contains("ok/mark.json: Reply"), "{all}");
    assert!(all.contains("mark is not a way of marker"), "{all}");
    assert_eq!(report.findings.len(), 1, "{all}");
    // One that marks what its contract refuses is found on each bad example, also on two
    // that share an id: each is a request of its own, which the unit's way is given.
    let report = contract::service(&contracts(), &toml, start(&["mark"], true)).await;
    let all = report.findings.join("\n");
    for bad in ["bad/mark-item-y.json: Reply", "bad/mark-item-z.json: Reply"] {
        assert!(all.contains(bad), "{bad}: {all}");
    }
    assert_eq!(report.findings.len(), 2, "{all}");
}

/// Puts off each override of its way.
struct Later;

#[async_trait]
impl Unit for Later {
    async fn way_or_later(&self, _: &Ctx, _: &Message, _: &Override) -> Option<WayOutcome> {
        None
    }
}

/// A way that answers not yet does not hold the contract test: its `ok` example is taken,
/// and each `bad` one that it puts off, in place of refusing it, is found.
#[tokio::test]
async fn a_way_that_is_put_off_is_taken_only_for_an_ok_example() {
    let toml = unit_toml(MARKER);
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("marker", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .ways(&["mark"])
            .start(Later)
    })
    .await;
    let all = report.findings.join("\n");
    assert!(report.played.iter().any(|p| p.ends_with("ok/mark.json")));
    for bad in ["bad/mark-item-y.json", "bad/mark-item-z.json"] {
        let found = format!("{bad}: not refused, but put off");
        assert!(all.contains(&found), "{bad}: {all}");
    }
    assert_eq!(report.findings.len(), 2, "{all}");
}

/// A service that refuses every valid example of its ways out is found.
#[tokio::test]
async fn a_service_that_refuses_its_ways_out_is_found() {
    let toml = unit_toml(MARKER);
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("marker", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .ways(&["mark"])
            .start(Refuser)
    })
    .await;
    let all = report.findings.join("\n");
    assert!(all.contains("ok/mark.json: Reply"), "{all}");
    assert!(all.contains("not today"), "{all}");
    assert_eq!(report.findings.len(), 1, "{all}");
}

const MARKER_V2: &str = "name = \"marker\"\nprovides = [\"override.marker.v2\"]\n";

/// A unit that provides `override.marker.v2` passes its contract test when it reads v2;
/// read at v1 only, it refuses the examples of v2.
#[tokio::test]
async fn a_unit_providing_override_v2_passes_its_contract_test() {
    let toml = unit_toml(MARKER_V2);
    let start = |versions: &'static [u32]| {
        move |hub| {
            Service::new("marker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .ways(&["mark"])
                .override_versions(versions)
                .start(Marker::default())
        }
    };
    let report = contract::service(&contracts(), &toml, start(&[2])).await;
    report.assert_clean();
    for played in ["ok/mark.json", "bad/no-reason.json"] {
        assert!(
            report.played.iter().any(|p| p.ends_with(played)),
            "{played}: {:?}",
            report.played
        );
    }
    let report = contract::service(&contracts(), &toml, start(&[1])).await;
    let all = report.findings.join("\n");
    assert!(all.contains("ok/mark.json: Reply"), "{all}");
    assert!(
        all.contains("v2 is not read here: the kit reads v1"),
        "{all}"
    );
    assert_eq!(report.findings.len(), 1, "{all}");
}

/// An override of a version the unit does not read is refused, and says which it reads;
/// one of the version it reads is given to the unit's way.
#[tokio::test]
async fn an_override_of_a_version_the_unit_does_not_provide_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let mut running = Service::new("marker", "v1", player.connect("marker"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .ways(&["mark"])
        .override_versions(&[2])
        .start(Marker::default())
        .await
        .unwrap();
    let ask = |id: &str, v: u32| {
        let request = json!({
            "env": {
                "id": id, "kind": "req.marker.override", "v": v, "time": "20261218T000000Z",
                "sender": OPERATOR, "until": "20261218T010000Z",
                "reply": format!("_INBOX.{OPERATOR}.{id}"),
            },
            "body": { "way": "mark", "item": { "id": "x" }, "reason": "why" },
        });
        player
            .hub
            .inject("req.marker.override", serde_json::to_vec(&request).unwrap());
    };
    for (id, v) in [("v1-1", 1), ("v3-1", 3)] {
        ask(id, v);
        running.wait(|s| s.answered.iter().any(|a| a == id)).await;
        let (_, reply) = Reply::of(&player.reply(id).unwrap().body).unwrap();
        assert_eq!(reply.state, hgl_ai_kit::way::State::Refused);
        let reason = reply.reason.unwrap_or_default();
        assert!(
            reason.contains(&format!("v{v} is not read here: the kit reads v2")),
            "{reason}"
        );
    }
    ask("v2-1", 2);
    running
        .wait(|s| s.answered.iter().any(|a| a == "v2-1"))
        .await;
    let (_, reply) = Reply::of(&player.reply("v2-1").unwrap().body).unwrap();
    assert_eq!(reply.state, hgl_ai_kit::way::State::Done);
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

#[test]
fn process_parsing_supplies_the_environment_and_keeps_command_input_separate() {
    use std::io::Read as _;

    struct Ask;
    impl Command for Ask {
        fn unit(&self) -> &str {
            "ask"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
            unreachable!()
        }
        fn run_with_io(
            &self,
            ctx: &command::Ctx,
            stdin: &mut dyn std::io::BufRead,
            out: &mut dyn std::io::Write,
        ) -> anyhow::Result<Done> {
            assert_eq!(ctx.args, ["ask"]);
            // Do not print the environment on failure.
            assert!(ctx.env == std::env::vars_os().collect());
            command::write_line(out, ctx.request.as_ref().unwrap())?;
            let answer = command::read_bounded(stdin, "answer", 3)?;
            Ok(Done::new(json!({"answer":answer}), ""))
        }
    }

    let args = ["ask", "--request", "-", "--json"].map(String::from);
    let request = br#"{"question":"ready?"}"#;
    assert!(
        command::parse(&args, &mut &request[..])
            .unwrap()
            .env
            .is_empty()
    );
    let ask = |input: &mut dyn std::io::Read| {
        let parsed = command::parse_process(&args, &mut &request[..]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = command::run_parsed(&Ask, &args, parsed, input, &mut out, &mut err);
        (code, out, err)
    };
    let (code, out, err) = ask(&mut b"yes more".as_slice().take(3));
    assert_eq!(code, command::EXIT_OK);
    assert!(err.is_empty());
    assert_eq!(out, b"{\"question\":\"ready?\"}\n{\"answer\":\"yes\"}\n");

    let (code, out, err) = ask(&mut b"yes more".as_slice());
    assert_eq!(code, command::EXIT_FAIL);
    assert_eq!(err, b"ask: answer is over the 3 byte limit\n");
    assert_eq!(
        out,
        b"{\"question\":\"ready?\"}\n{\"error\":\"answer is over the 3 byte limit\"}\n"
    );

    let (code, out, err) = ask(&mut Closed);
    assert_eq!(code, command::EXIT_FAIL);
    assert!(err.starts_with(b"ask: reading answer: "));
    assert!(out.starts_with(b"{\"question\":\"ready?\"}\n{\"error\":\"reading answer: "));
}

#[test]
fn a_unit_can_map_parse_errors_by_verb_before_dispatch() {
    for verb in ["where", "run", "usage"] {
        let (flag, reason) = if verb == "where" {
            ("--request=-", "reading JSON from -")
        } else {
            ("--host-file", "--host-file needs a file")
        };
        let args = [verb, "--json", flag].map(String::from);
        let mut input = std::io::empty();
        let parsed = command::parse_process(&args, &mut input).map_err(|e| match verb {
            "where" => command::Usage(format!("{e:#}\nusage: where")).into(),
            _ => command::WithValue::new(e, json!({"verb":verb})).into(),
        });
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = command::run_parsed(&Echo, &args, parsed, &mut input, &mut out, &mut err);
        assert!(err.starts_with(format!("echo: {reason}").as_bytes()));
        if verb == "where" {
            assert_eq!(code, command::EXIT_USAGE);
            assert!(err.starts_with(b"echo: reading JSON from -: EOF"));
            assert!(err.ends_with(b"usage: where\n"));
            assert!(out.is_empty());
        } else {
            assert_eq!(code, command::EXIT_FAIL);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
                json!({"verb":verb, "error":reason})
            );
        }
    }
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
    assert!(all.contains("bad/2.json: /request/text"), "{all}");
}

/// A different result and a different refusal status are allowed. Only the
/// result with the wrong type fails.
struct Wrong;

impl Command for Wrong {
    fn unit(&self) -> &str {
        "echo"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<Done> {
        if ctx.request.as_ref().unwrap()["text"] == "" {
            return Err(command::NotReady("offline".into()).into());
        }
        if ctx.args.iter().any(|a| a == "--loud") {
            return Ok(Done::new(json!({"said": 1}), ""));
        }
        Ok(Done::new(json!({"said": "something else"}), ""))
    }
}

#[test]
fn a_command_that_prints_or_exits_otherwise_is_found() {
    let toml = unit_toml("name = \"echo\"\nprovides = [\"cmd.echo.say.v1\"]\n");
    let report = contract::command(&contracts(), &toml, &Wrong);
    assert_eq!(report.findings.len(), 1, "{report:?}");
    assert!(
        report.findings[0].contains("ok/2.json: /result/said"),
        "{report:?}"
    );
}

#[test]
fn a_unit_can_check_one_record_and_compare_it_to_an_example() {
    let mut run = json!({"args":["say"], "exit":0, "result":{"said":"hi","more":1}});
    let example = json!({"args":["say"], "exit":0, "result":{"said":"hi"}});
    assert!(contract::within(&example, &run));
    run["result"]["said"] = "hello".into();
    assert!(!contract::within(&example, &run));
    assert!(contract::check(&contracts(), "cmd.echo.say.v1", &run).is_empty());
    run["exit"] = 10.into();
    assert!(!contract::check(&contracts(), "cmd.echo.say.v1", &run).is_empty());
}

const PROMPT: &str = "name = \"prompt\"\nprovides = [\"cmd.prompt.ask.v1\"]\n";

struct Prompt;

impl Command for Prompt {
    fn unit(&self) -> &str {
        "prompt"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn words(&self, id: &str) -> Vec<String> {
        assert_eq!(id, "cmd.prompt.ask.v1");
        vec!["prompt".into(), "ask".into()]
    }
    fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
        unreachable!()
    }
    fn run_with_io(
        &self,
        ctx: &command::Ctx,
        stdin: &mut dyn std::io::BufRead,
        out: &mut dyn std::io::Write,
    ) -> anyhow::Result<Done> {
        assert_eq!(ctx.args[..2], ["prompt", "ask"]);
        if ctx.args[2] == "--invalid-option" {
            assert!(ctx.env.is_empty());
            return Err(
                command::Usage("invalid --invalid-option\nUsage: prompt ask".into()).into(),
            );
        }
        assert!(ctx.json);
        // v2 seats::adapter injects PATH and HOME only.
        assert_eq!(ctx.env.len(), 2);
        assert_eq!(ctx.env[std::ffi::OsStr::new("PATH")], "tools");
        assert_eq!(ctx.env[std::ffi::OsStr::new("HOME")], "user");
        let (file, number, answer) = match &ctx.args[2..] {
            [flag, file] if flag == "--binding" => (file.as_str(), 2, "no"),
            [arg] => (arg.strip_prefix("--binding=").unwrap(), 1, "yes"),
            args => panic!("{args:?}"),
        };
        assert!(Path::new(file).starts_with(std::env::temp_dir()));
        let binding: serde_json::Value = serde_json::from_slice(&std::fs::read(file)?)?;
        assert_eq!(binding, json!({"number":number}));
        let question = ctx.request.as_ref().unwrap();
        assert_eq!(question, &json!({"question":"ready?"}));
        command::write_line(out, question)?;
        let mut input = String::new();
        stdin.read_line(&mut input)?;
        assert_eq!(input, format!("{answer}\n"));
        Ok(Done::new(json!({"answer":answer}), answer))
    }
}

#[test]
fn a_run_gets_the_words_files_environment_and_input_and_keeps_the_original_args() {
    let report = contract::command(&contracts(), &unit_toml(PROMPT), &Prompt);
    report.assert_clean();
    assert_eq!(report.played.len(), 5); // health, both flag forms, usage and bad result
    assert!(report.played.iter().any(|f| f.ends_with("bad/result.json")));
    assert_eq!(report.not_run.len(), 2);
    assert!(report.not_run[0].ends_with("ok/absent.json"));
    assert!(report.not_run[1].ends_with("ok/conversation.json"));
}

struct Closed;
impl std::io::Read for Closed {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

impl std::io::Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

/// v2 closed_stdout::invalid_option_preserves_the_parse_exit_status.
#[test]
fn invalid_option_preserves_the_parse_exit_status() {
    let mut args = vec!["prompt".into(), "ask".into(), "--invalid-option".into()];
    for _ in 0..2 {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            command::run(&Prompt, &args, &mut std::io::empty(), &mut out, &mut err),
            2
        );
        assert!(String::from_utf8(err).unwrap().contains("--invalid-option"));
        assert_eq!(
            command::run(&Prompt, &args, &mut std::io::empty(), &mut out, &mut Closed),
            2
        );
        assert!(out.is_empty());
        args.push("--json".into());
    }
}

struct Stream(bool);

impl Command for Stream {
    fn unit(&self) -> &str {
        "stream"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
        Ok(Done::new(json!({"done":true}), "done"))
    }
    fn run_with_io(
        &self,
        ctx: &command::Ctx,
        _: &mut dyn std::io::BufRead,
        out: &mut dyn std::io::Write,
    ) -> anyhow::Result<Done> {
        if self.0 {
            writeln!(out, "unexpected text")?;
        } else {
            command::write_line(out, &json!({"progress":1}))?;
        }
        self.run(ctx)
    }
}

#[test]
fn a_failed_result_write_reports_the_command_outcome_and_cause() {
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for (request, outcome) in [(r#"{"text":"hello"}"#, "succeeded"), ("{}", "failed")] {
        for json in [false, true] {
            let mut args = vec!["--request".into(), "-".into()];
            if json {
                args.push("--json".into());
            }
            let mut err = Vec::new();
            let code = command::run(&Echo, &args, &mut request.as_bytes(), &mut Full, &mut err);
            assert_eq!(code, command::EXIT_FAIL);
            let err = String::from_utf8(err).unwrap();
            if !json && outcome == "failed" {
                assert_eq!(err, "echo: nothing to say\n");
            } else {
                assert!(
                    err.contains(outcome) && err.contains("disk full"),
                    "{err:?}"
                );
            }
        }
    }
}

#[test]
fn a_closed_output_ends_a_line_quietly_but_keeps_a_failed_result_failed() {
    for args in [vec![], vec!["--json".into()]] {
        let mut err = Vec::new();
        let mut input = std::io::empty();
        // A direct write and a buffered flush can each see the closed reader.
        let mut buffered = std::io::BufWriter::new(Closed);
        for out in [&mut Closed as &mut dyn std::io::Write, &mut buffered] {
            let code = command::run(&Stream(false), &args, &mut input, out, &mut err);
            assert_eq!(code, command::EXIT_OK);
            assert!(err.is_empty());
        }

        let failure =
            command::WithValue::new(command::NotReady("blocked".into()), json!({})).text("blocked");
        let code = command::run_parsed(
            &Echo,
            &args,
            Err(failure.into()),
            &mut input,
            &mut Closed,
            &mut err,
        );
        assert_eq!(code, command::EXIT_NOT_READY);
        assert_eq!(err, b"echo: not ready: blocked\n");
    }

    let args = ["--json".into()];
    let mut err = Vec::new();
    let code = command::run(&Echo, &args, &mut std::io::empty(), &mut Closed, &mut err);
    assert_eq!(code, command::EXIT_FAIL);
    assert_eq!(err, b"echo: nothing to say\n");
}

#[test]
fn a_line_is_flushed_before_the_result_with_and_without_json() {
    for json in [false, true] {
        let mut out = std::io::BufWriter::new(Vec::new());
        let args = if json { vec!["--json".into()] } else { vec![] };
        let code = command::run(
            &Stream(false),
            &args,
            &mut std::io::empty(),
            &mut out,
            &mut std::io::sink(),
        );
        assert_eq!(code, 0);
        assert_eq!(out.get_ref(), b"{\"progress\":1}\n");
        assert_eq!(
            out.buffer(),
            if json {
                &b"{\"done\":true}\n"[..]
            } else {
                b"done\n"
            }
        );
    }
}

#[test]
fn non_json_lines_are_a_finding() {
    let report = contract::command(&contracts(), &unit_toml(PROMPT), &Stream(true));
    assert_eq!(report.findings.len(), 4, "{report:?}");
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.contains("invalid JSON line"))
    );
}

/// One fixed success per verb, whatever provider or state the example describes.
struct Seat {
    answers: std::collections::BTreeMap<String, serde_json::Value>,
    lax: bool,
}

impl Command for Seat {
    fn unit(&self) -> &str {
        "seat"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn words(&self, id: &str) -> Vec<String> {
        vec![id.split('.').nth(2).unwrap().into()]
    }
    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<Done> {
        let verb = &ctx.args[0];
        if !self.lax {
            if ctx.args.iter().any(|a| a == "--bogus") {
                return Err(command::Usage("Usage: forget --request FILE".into()).into());
            }
            if let Some(req) = &ctx.request {
                let valid = match verb.as_str() {
                    "accepts" => req["model"].is_string(),
                    "forget" => req["binding"]["seat"].is_object(),
                    "import" => req["binding"].is_object() && req["level"] != "task-only",
                    "login" => matches!(req["by"].as_str(), Some("device" | "pasted")),
                    "where" => req["account"].is_string() && req["binding"]["number"].is_number(),
                    _ => true,
                };
                anyhow::ensure!(valid, "invalid request");
            }
        }
        Ok(Done::new(self.answers[verb].clone(), ""))
    }
}

#[test]
fn seat_plays_every_complete_example_and_finds_only_bad_inputs_on_success() {
    use hgl_ai_kit::testing::player::Contracts;
    let roots = [data::contracts()];
    let contracts = Contracts::open(&roots).unwrap();
    let ids: Vec<_> = contracts
        .ids()
        .filter(|id| id.starts_with("cmd.seat."))
        .collect();
    let toml = unit_toml(&format!("name = \"seat\"\nprovides = {ids:?}\n"));
    let mut seat = Seat {
        answers: Default::default(),
        lax: false,
    };
    let (mut playable, mut incomplete) = (Vec::new(), Vec::new());
    for &id in &ids {
        let (ok, bad) = contracts.examples(id).unwrap();
        for example in ok.iter().chain(&bad) {
            // A file that the arguments name but the example does not hold.
            let missing = ["binding", "request"].iter().any(|part| {
                let named = json!(format!("--{part}"));
                let args = example.value["args"].as_array();
                args.is_some_and(|args| args.contains(&named)) && example.value.get(part).is_none()
            });
            let list = if missing {
                &mut incomplete
            } else {
                &mut playable
            };
            list.push(example.file.clone());
        }
        let success = ok.iter().find(|e| e.value["exit"] == 0).unwrap();
        seat.answers
            .insert(seat.words(id).remove(0), success.value["result"].clone());
    }

    let report = contract::command(&roots, &toml, &seat);
    report.assert_clean();
    let files = |names: &[String]| -> Vec<PathBuf> {
        let mut files: Vec<_> = names
            .iter()
            .filter(|f| f.ends_with(".json"))
            .map(PathBuf::from)
            .collect();
        files.sort();
        files
    };
    playable.sort();
    incomplete.sort();
    assert_eq!(files(&report.played), playable);
    assert_eq!(files(&report.not_run), incomplete);
    assert!(!incomplete.is_empty());
    seat.lax = true;
    let report = contract::command(&roots, &toml, &seat);
    // Success also fails on the ok usage error, since forget needs a request on success.
    let expected = [
        "accepts.v1.examples/bad/without-model.json",
        "forget.v1.examples/bad/seat-as-written-name.json",
        "forget.v1.examples/ok/usage-error.json",
        "import.v1.examples/bad/task-only.json",
        "import.v1.examples/bad/without-binding.json",
        "login.v1.examples/bad/unknown-way.json",
        "where.v1.examples/bad/binding-without-number.json",
        "where.v1.examples/bad/without-account.json",
    ];
    assert_eq!(report.findings.len(), expected.len(), "{report:?}");
    for file in expected {
        assert!(
            report.findings.iter().any(|f| f.contains(file)),
            "{file}: {report:?}"
        );
    }
}

/// The stand-in is a real process, so it is of the integration tier.
#[cfg(feature = "integration")]
#[test]
fn the_command_player_answers_from_its_examples() {
    use hgl_ai_kit::testing::command_player::CommandPlayer;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let dir = std::env::temp_dir().join(format!("kit-player-{}", hgl_ai_kit::hub::new_id()));
    let player = CommandPlayer::new(&contracts(), "cmd.echo.say.v1", &dir).unwrap();
    let start = |player: &CommandPlayer, args: &[&str]| {
        Command::new(player.program())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let mut child = start(&player, args);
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

    let player =
        CommandPlayer::new(&contracts(), "cmd.prompt.ask.v1", &dir.join("prompt")).unwrap();
    player.words(&["prompt", "ask"]).unwrap();
    let request = dir.join("actual.json");
    let binding = dir.join("other.json");
    std::fs::write(&request, r#"{"question":"ready?"}"#).unwrap();
    std::fs::write(&binding, r#"{"number":2}"#).unwrap();
    let file = format!("--binding={}", binding.display());
    let args = [
        "--json",
        "prompt",
        "ask",
        "--host-file=h.toml",
        "--request",
        request.to_str().unwrap(),
        &file,
    ];
    let mut child = start(&player, &args);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // The caller waits for a prompt. The player waits for one line, even with stdin open.
    assert_eq!(lines.next().unwrap().unwrap(), r#"{"question":"ready?"}"#);
    writeln!(child.stdin.as_mut().unwrap(), "actual input").unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), r#"{"answer":"no"}"#);
    assert!(child.wait().unwrap().success());
    assert_eq!(
        player.runs(),
        [json!({
            "args": [], "request":{"question":"ready?"}, "binding":{"number":2}, "input":"actual input"
        })]
    );
    for bad in [&args[3..], &args[..6]] {
        let output = start(&player, bad).wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
    }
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

struct Router {
    refuse_pass: bool,
}

#[async_trait]
impl Unit for Router {
    async fn request_host(
        &self,
        ctx: &Ctx,
        m: &Message,
    ) -> hgl_ai_kit::hub::Result<Option<String>> {
        assert_eq!(ctx.hub.identity(), "service.router.played-host");
        assert!(m.env.host.is_none());
        Ok(m.body["owner"].as_str().map(str::to_owned))
    }

    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        let Some(owner) = m.body["owner"].as_str() else {
            return Reply::refused("no owner");
        };
        assert_eq!(ctx.hub.identity(), format!("service.router.{owner}"));
        assert_eq!(m.env.host.as_deref(), Some(owner));
        assert_eq!(m.env.sender, "operator");
        if owner == "host-b" && self.refuse_pass {
            return Reply::refused("destination refused");
        }
        Reply::done()
    }
}

#[tokio::test]
async fn the_player_judges_the_answer_of_the_named_or_chosen_instance() {
    let toml = unit_toml("name = \"router\"\nprovides = [\"req.router.run.v1\"]\n");
    for (refuse_pass, cut) in [(false, false), (true, false), (false, true)] {
        let prepare = |player: &mut Player| {
            if cut {
                // named.json is answered first. Stop at the reply to pass.json.
                player.hub.cut("reply.router.run", 1);
            }
        };
        let report = contract::service_with(&contracts(), &toml, prepare, |hub| {
            Service::new("router", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .history(1)
                .start(Router { refuse_pass })
        })
        .await;
        if cut {
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.contains("pass.json: no reply")),
                "{report:?}"
            );
        } else if refuse_pass {
            assert_eq!(report.findings.len(), 1, "{report:?}");
            assert!(
                report.findings[0].contains("pass.json")
                    && report.findings[0].contains("destination refused")
            );
        } else {
            report.assert_clean();
        }
    }
}

/// Reads the keeper's shelf and asks the keeper to count, for each thing it is told, in
/// the count's major version `v`; and answers its own `ping`, or, as `refuses`, refuses
/// every one.
struct Asker {
    refuses: bool,
    v: u32,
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
        let count = Draft::new("req.keeper.count", json!({ "n": 1 }))
            .id(&m.env.id)
            .v(self.v);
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
                .start(Asker {
                    refuses: false,
                    v: 1,
                })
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
                .start(Asker { refuses, v: 1 })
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

/// The harness's run of an [`Asker`] of `toml`, asking the count in its version `v`.
async fn asked(toml: &str, v: u32) -> contract::Report {
    let toml = unit_toml(toml);
    contract::service(&contracts(), &toml, |hub| {
        Service::new("asker", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .consume(&["evt.feed.say"])
            .start(Asker { refuses: false, v })
    })
    .await
}

/// A request that no reader can read, `v` 0, is refused as it is sent, so the unit's wait
/// on it does not go on without end on a clock that stands still.
#[tokio::test]
async fn a_request_that_no_reader_reads_is_refused_as_it_is_sent() {
    let report = asked(ASKER, 0).await;
    let all = report.findings.join("\n");
    assert!(all.contains("the unit is stuck"), "{all}");
    assert!(all.contains("req.keeper.count cannot be read"), "{all}");
    assert!(all.contains("env.v 0"), "{all}");
}

/// A request that the hub lets the unit send, to a unit that its `consumes` names no
/// request of, has no taker here: it fails as it is sent, and is a finding.
#[tokio::test]
async fn a_request_to_an_undeclared_dependency_is_a_finding() {
    let undeclared =
        "name = \"asker\"\nconsumes = [\"evt.feed.say.v1\", \"doc.keeper.shelf.v1\"]\n";
    let report = asked(undeclared, 1).await;
    let all = report.findings.join("\n");
    assert!(all.contains("the unit is stuck"), "{all}");
    assert!(all.contains(r#"NoRoute(\"req.keeper.count\")"#), "{all}");
    assert!(
        all.contains("asker asks req.keeper.count, but unit.toml consumes no request of that unit"),
        "{all}"
    );
}

/// A request that the player's stand-in cannot read is a finding of its own, as one that
/// it cannot answer is, and ends a wait on the unit.
#[tokio::test]
async fn a_request_that_the_player_cannot_read_is_a_finding() {
    let player = Player::new(&contracts()).unwrap();
    let toml = unit_toml(ASKER);
    let unit = hgl_ai_kit::testing::player::UnitToml::load(&toml).unwrap();
    let answering = player.answer_requests(&unit).await;
    player
        .hub
        .inject("req.keeper.count", b"{\"env\": {}, \"body\": {}}".to_vec());
    answering.failed().await;
    let findings = answering.findings();
    assert!(
        findings[0].starts_with("req.keeper.count at REQ/1: the kit cannot read it"),
        "{findings:?}"
    );
}

/// An example given is fetched by its id at the place that it was given, as one
/// published is; one with no envelope is still given.
#[tokio::test]
async fn an_example_given_is_fetched_by_its_id() {
    let mut player = Player::new(&contracts()).unwrap();
    let (ok, bad) = player.contracts.examples("evt.feed.say.v1").unwrap();
    let given = player
        .give_example("evt.feed.say.v1", &ok[0].value, true)
        .unwrap();
    let reader = player.connect("reader");
    let id = given.id.unwrap();
    let fetched = reader.fetch(&id).await.unwrap().expect("fetched by its id");
    assert_eq!((fetched.env.id, fetched.place), (id, given.place));
    let note = json!({
        "env": { "id": "", "kind": "note.assign", "v": 1, "time": "20261218T000000Z",
                 "sender": "coordinator" },
        "body": {},
    });
    let (id, place) = player.give(&note, false).unwrap();
    assert_eq!(reader.fetch(&id).await.unwrap().unwrap().place, place);
    let raw = player
        .give_raw("evt.feed.say.v1", &json!("not a message"))
        .unwrap();
    let stored = player.hub.stored().into_iter().find(|s| s.place == raw);
    assert!(stored.unwrap().decode().is_err());
    assert!(!bad.is_empty());
}

const COUNTER: &str = "name = \"asker\"\nconsumes = [\"evt.feed.say.v1\", \"doc.keeper.shelf.v1\", \"req.keeper.count.v1\"]\n";

/// Reads the shelf at `main`, and asks the keeper to count: it needs the count done, with
/// its value, and refuses a thing it is told where it is not.
struct Counter;

#[async_trait]
impl Unit for Counter {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        if m.body["text"].as_str().is_none_or(str::is_empty) {
            return Handled::Refused("no text".into());
        }
        if !matches!(ctx.hub.doc_get("doc.keeper.shelf.main").await, Ok(Some(_))) {
            return Handled::Stuck("no shelf".into());
        }
        let until = ctx.hub.clock().now() + chrono::Duration::hours(1);
        let count = Draft::new("req.keeper.count", json!({ "n": 1 })).id(&m.env.id);
        let Ok(hgl_ai_kit::Answer::Reply(reply)) = ctx.hub.request(count, until).await else {
            return Handled::Stuck("no reply".into());
        };
        match hgl_ai_kit::Reply::of(&reply.body) {
            Some((_, r))
                if r.state == hgl_ai_kit::State::Done
                    && r.value.as_ref().is_some_and(|v| v["n"].is_u64()) =>
            {
                Handled::Done
            }
            other => Handled::Refused(format!("no count: {other:?}")),
        }
    }
}

async fn count_with(fixtures: Fixtures) -> contract::Report {
    let toml = unit_toml(COUNTER);
    contract::service_with(
        &contracts(),
        &toml,
        |player| player.fixtures = fixtures,
        |hub| {
            Service::new("asker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .consume(&["evt.feed.say"])
                .start(Counter)
        },
    )
    .await
}

fn shelf_at_main() -> Fixtures {
    Fixtures::new().doc("doc.keeper.shelf.v1", "main", json!({ "of": "e1" }))
}

/// A caller that needs a completed value gets the reply that its fixture gives, and not
/// the `accepted` that every request gets without one.
#[tokio::test]
async fn a_caller_that_needs_a_completed_reply_is_given_one() {
    let accepted = count_with(shelf_at_main()).await;
    let all = accepted.findings.join("\n");
    assert!(
        all.contains("ok/1.json: Refused(\"no count: Some(("),
        "{all}"
    );
    assert_eq!(accepted.findings.len(), 1, "{all}");
    let counted = Fixtures::new()
        .doc("doc.keeper.shelf.v1", "main", json!({ "of": "e1" }))
        .reply("req.keeper.count.v1", Reply::value(json!({ "n": 3 })));
    count_with(counted).await.assert_clean();
    // The keeper's refusal is a reply too, and this caller refuses a thing on it.
    let refused = shelf_at_main().reply("req.keeper.count.v1", Reply::refused("no count today"));
    let all = count_with(refused).await.findings.join("\n");
    assert!(all.contains("ok/1.json: Refused(\"no count"), "{all}");
    assert!(all.contains("no count today"), "{all}");
}

/// Without a fixture a document is its `ok` example under its file name, where the
/// fixtures give the key that the unit reads.
#[tokio::test]
async fn a_document_is_given_under_the_key_that_a_fixture_names() {
    let all = count_with(Fixtures::new()).await.findings.join("\n");
    assert!(all.contains("the unit is stuck"), "{all}");
    assert!(all.contains("no shelf"), "{all}");
}

/// A fixture that is not what the unit consumes, a document that is not its contract's
/// or a reply that is not `reply.v1` is a finding.
#[tokio::test]
async fn a_fixture_that_is_not_what_it_says_is_a_finding() {
    let fixtures = shelf_at_main()
        .doc("doc.keeper.shelf.v1", "empty", json!({ "of": "" }))
        .bad_doc("doc.keeper.shelf.v1", "fine", json!({ "of": "e1" }))
        .doc("doc.keeper.other.v1", "k", json!({}))
        .reply("req.keeper.count.v1", Reply::refused(""))
        .reply("req.keeper.other.v1", Reply::accepted());
    let all = count_with(fixtures).await.findings.join("\n");
    for expected in [
        "fixture doc.keeper.shelf.v1 at empty: ",
        "fixture doc.keeper.shelf.v1 at fine: a bad document passes",
        "unit.toml does not consume a document doc.keeper.other.v1",
        "fixture reply to req.keeper.count.v1: reply.v1: ",
        "unit.toml does not consume a request req.keeper.other.v1",
    ] {
        assert!(all.contains(expected), "{expected}: {all}");
    }
}

/// A unit's reader of the shelf: it reads the document by its name, as the unit does.
async fn read_shelf(hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String) -> Result<(), String> {
    let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
    match doc.as_ref().and_then(|d| d.value["of"].as_str()) {
        Some(of) if !of.is_empty() => Ok(()),
        _ => Err(format!("{name} has no `of`")),
    }
}

/// Each good document that a unit consumes goes through its reader and is accepted, and
/// each bad one is refused.
#[tokio::test]
async fn good_and_bad_documents_go_through_the_reader() {
    let toml = unit_toml(COUNTER);
    let report = contract::documents(&contracts(), &toml, read_shelf).await;
    report.assert_clean();
    let played = report.played.join("\n");
    assert!(played.contains("shelf.v1.examples/ok/1.json"), "{played}");
    assert!(played.contains("shelf.v1.examples/bad/1.json"), "{played}");
    // A reader that takes anything reads the bad one; one that refuses everything, the good.
    let any = |_, _| async { Ok(()) };
    let all = contract::documents(&contracts(), &toml, any)
        .await
        .findings
        .join("\n");
    assert!(
        all.contains("bad/1.json: the unit reads doc.keeper.shelf.bad-1"),
        "{all}"
    );
    let none = |_, name: String| async move { Err::<(), _>(format!("{name} refused")) };
    let all = contract::documents(&contracts(), &toml, none)
        .await
        .findings
        .join("\n");
    assert!(
        all.contains("ok/1.json: the unit refuses doc.keeper.shelf.1"),
        "{all}"
    );
}

/// The documents are the fixtures', under their keys, where a contract has any.
#[tokio::test]
async fn the_documents_of_the_fixtures_are_read_under_their_keys() {
    let toml = unit_toml(COUNTER);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&seen);
    let read = move |hub, name: String| {
        let record = std::sync::Arc::clone(&record);
        async move {
            record.lock().unwrap().push(name.clone());
            read_shelf(hub, name).await
        }
    };
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| {
            player.fixtures = Fixtures::new()
                .doc("doc.keeper.shelf.v1", "main", json!({ "of": "e1" }))
                .doc("doc.keeper.shelf.v1", "side", json!({ "of": "e2" }))
                .bad_doc("doc.keeper.shelf.v1", "broken", json!({ "of": 3 }));
        },
        read,
    )
    .await;
    report.assert_clean();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    // The contract's own examples are read beside them, under their file names.
    assert_eq!(
        seen,
        [
            "doc.keeper.shelf.1",
            "doc.keeper.shelf.bad-1",
            "doc.keeper.shelf.broken",
            "doc.keeper.shelf.main",
            "doc.keeper.shelf.side"
        ]
    );
}

const LIMITS: &str = "name = \"asker\"\nconsumes = [\"doc.keeper.limits.v1\"]\n";

const LIMITS_ID: &str = "doc.keeper.limits.v1";

/// The reader of the one document that is its contract's own name: it takes that name
/// and no other, and a value with a limit.
async fn read_limits_value(
    hub: std::sync::Arc<dyn hgl_ai_kit::Hub>,
    name: String,
) -> Result<(), String> {
    if name != "doc.keeper.limits" {
        return Err(format!("{name} is not doc.keeper.limits"));
    }
    let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
    let value = doc.map(|d| d.value).unwrap_or_default();
    match value["limit"].as_u64() {
        Some(n) if n >= 1 => Ok(()),
        _ => Err(format!("no limit in {value}")),
    }
}

/// The examples of a contract that is one document under its own name are that document,
/// read one at a time; with no key given they are under their file names, which this
/// reader refuses on the name.
#[tokio::test]
async fn the_examples_of_a_singleton_are_its_own_name() {
    let toml = unit_toml(LIMITS);
    let keyed = |player: &mut Player| player.fixtures = Fixtures::new().key(LIMITS_ID, "");
    let report = contract::documents_with(&contracts(), &toml, keyed, read_limits_value).await;
    report.assert_clean();
    let played = report.played.join("\n");
    for example in ["ok/1.json", "ok/2.json", "bad/1.json"] {
        assert!(
            played.contains(&format!("limits.v1.examples/{example}")),
            "{played}"
        );
    }
    let all = contract::documents(&contracts(), &toml, read_limits_value)
        .await
        .findings
        .join("\n");
    assert!(
        all.contains("ok/1.json: the unit refuses doc.keeper.limits.1: "),
        "{all}"
    );
    assert!(all.contains("is not doc.keeper.limits"), "{all}");
}

/// A good and a bad fixture of the one name are each read alone, and each takes the place
/// of the example of its goodness that has the name.
#[tokio::test]
async fn a_fixture_of_a_singleton_takes_the_place_of_its_examples() {
    let toml = unit_toml(LIMITS);
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| {
            player.fixtures = Fixtures::new()
                .key(LIMITS_ID, "")
                .doc(LIMITS_ID, "", json!({ "limit": 5 }))
                .bad_doc(LIMITS_ID, "", json!({ "limit": 0 }));
        },
        read_limits_value,
    )
    .await;
    report.assert_clean();
    let played = report.played.join("\n");
    assert_eq!(
        played.matches("fixture doc.keeper.limits.v1 at ").count(),
        2,
        "{played}"
    );
    assert!(!played.contains("examples/"), "{played}");
}

const TASK: &str = "name = \"asker\"\nconsumes = [\"doc.keeper.task.v1\"]\n";
const TASK_ID: &str = "doc.keeper.task.v1";

/// The reader of a document keyed `<repo>.<n>`: the key is in its name, and the value
/// must say the same and have a task number.
async fn read_task(hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String) -> Result<(), String> {
    let key = name.strip_prefix("doc.keeper.task.").ok_or("not a task")?;
    let (repo, n) = key.split_once('.').ok_or("no `<repo>.<n>` key")?;
    let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
    let value = doc.map(|d| d.value).unwrap_or_default();
    if value["repo"] != repo || value["n"].as_u64().map(|v| v.to_string()).as_deref() != Some(n) {
        return Err(format!("{key} is not the key of {value}"));
    }
    match value["n"].as_u64() {
        Some(n) if n >= 1 => Ok(()),
        _ => Err(format!("no task number in {value}")),
    }
}

fn task_key(value: &serde_json::Value) -> String {
    format!(
        "{}.{}",
        value["repo"].as_str().unwrap_or("none"),
        value["n"]
    )
}

/// A contract keyed by a field of its value is written under that key, and its file names
/// are not keys.
#[tokio::test]
async fn the_examples_of_a_structured_key_are_under_the_key_of_their_value() {
    let toml = unit_toml(TASK);
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| player.fixtures = Fixtures::new().key_of(TASK_ID, task_key),
        read_task,
    )
    .await;
    report.assert_clean();
    assert_eq!(report.played.len(), 2, "{:?}", report.played);
    let all = contract::documents(&contracts(), &toml, read_task)
        .await
        .findings
        .join("\n");
    assert!(
        all.contains("ok/1.json: the unit refuses doc.keeper.task.1: no `<repo>.<n>` key"),
        "{all}"
    );
}

/// A key that is not a document's is a finding, and not a document.
#[tokio::test]
async fn a_key_that_is_not_a_document_name_is_a_finding() {
    let toml = unit_toml(TASK);
    let spaced = |_: &serde_json::Value| "a key with spaces".to_owned();
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| player.fixtures = Fixtures::new().key_of(TASK_ID, spaced),
        read_task,
    )
    .await;
    let all = report.findings.join("\n");
    assert!(all.contains("ok/1.json: doc.keeper.task."), "{all}");
    assert!(all.contains("is not a document name"), "{all}");
    assert!(report.played.is_empty());
    // A key for a contract the unit does not consume is a finding too.
    let toml = unit_toml(COUNTER);
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| player.fixtures = Fixtures::new().key(TASK_ID, ""),
        read_shelf,
    )
    .await;
    let all = report.findings.join("\n");
    assert!(
        all.contains("fixture key of doc.keeper.task.v1: unit.toml does not consume"),
        "{all}"
    );
}

/// A bad fixture of the key of an example does not take the example's place: the good
/// example is still read, and still given to the service.
#[tokio::test]
async fn a_bad_fixture_leaves_the_good_example_in_place() {
    let toml = unit_toml(COUNTER);
    let report = contract::documents_with(
        &contracts(),
        &toml,
        |player| {
            player.fixtures =
                Fixtures::new().bad_doc("doc.keeper.shelf.v1", "1", json!({ "of": 3 }));
        },
        read_shelf,
    )
    .await;
    report.assert_clean();
    let played = report.played.join("\n");
    assert!(played.contains("shelf.v1.examples/ok/1.json"), "{played}");
    assert!(
        played.contains("fixture doc.keeper.shelf.v1 at 1"),
        "{played}"
    );
    // The asker reads the shelf at 1, which only the good example gives.
    let toml = unit_toml(ASKER);
    let report = contract::service_with(
        &contracts(),
        &toml,
        |player| {
            player.fixtures =
                Fixtures::new().bad_doc("doc.keeper.shelf.v1", "1", json!({ "of": 3 }));
        },
        |hub| {
            Service::new("asker", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .started(chrono::DateTime::UNIX_EPOCH)
                .consume(&["evt.feed.say"])
                .start(Asker {
                    refuses: false,
                    v: 1,
                })
        },
    )
    .await;
    report.assert_clean();
}

fn unit_of_asker(consumes: &[&str]) -> hgl_ai_kit::testing::player::UnitToml {
    hgl_ai_kit::testing::player::UnitToml {
        name: "asker".into(),
        consumes: consumes.iter().map(|c| (*c).to_owned()).collect(),
        ..Default::default()
    }
}

/// A service is given one value for each name: the good fixtures of a contract and not its
/// examples, the later of two of one key, and the first of examples that share a key.
#[tokio::test]
async fn a_service_is_given_one_value_for_each_document() {
    let written = |player: &Player| -> Vec<(String, serde_json::Value)> {
        player
            .hub
            .writes()
            .into_iter()
            .map(|w| (w.name, w.value))
            .collect()
    };
    // Fixtures are given in place of the examples, and the later of one key wins.
    let mut player = Player::new(&contracts()).unwrap();
    player.fixtures = Fixtures::new()
        .doc("doc.keeper.shelf.v1", "main", json!({ "of": "first" }))
        .doc("doc.keeper.shelf.v1", "main", json!({ "of": "second" }))
        .doc("doc.keeper.shelf.v1", "side", json!({ "of": "e2" }));
    let unit = unit_of_asker(&["doc.keeper.shelf.v1"]);
    assert_eq!(player.supply_docs(&unit).await, Vec::<String>::new());
    let names: Vec<_> = written(&player).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["doc.keeper.shelf.main", "doc.keeper.shelf.side"]);
    assert_eq!(written(&player)[0].1["of"], "second");
    // Examples that share a key are one document: the first.
    let mut player = Player::new(&contracts()).unwrap();
    player.fixtures = Fixtures::new().key(LIMITS_ID, "");
    let unit = unit_of_asker(&[LIMITS_ID]);
    assert_eq!(player.supply_docs(&unit).await, Vec::<String>::new());
    let writes = written(&player);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].0, "doc.keeper.limits");
    assert_eq!(writes[0].1["limit"], 2);
}

/// Each case is the only document: a sibling written for another case is not listed.
#[tokio::test]
async fn each_document_is_read_with_no_other() {
    let toml = unit_toml("name = \"asker\"\nconsumes = [\"doc.keeper.shelf.v1\"]\n");
    let alone = |hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String| async move {
        let keys = hub
            .doc_keys("doc.keeper.shelf.")
            .await
            .map_err(|e| e.to_string())?;
        match keys == [name.clone()] {
            true => read_shelf(hub, name).await,
            false => Err(format!("not alone: {keys:?}")),
        }
    };
    contract::documents(&contracts(), &toml, alone)
        .await
        .assert_clean();
}

/// A good document has a field that the reader does not know, and a reader that refuses
/// it is found.
#[tokio::test]
async fn a_good_document_has_a_field_that_a_reader_does_not_know() {
    let toml = unit_toml(COUNTER);
    let unknown = hgl_ai_kit::testing::player::UNKNOWN;
    let strict = move |hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String| async move {
        let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
        match doc.as_ref().is_some_and(|d| d.value.get(unknown).is_some()) {
            true => Err("an unknown field".into()),
            false => read_shelf(hub, name).await,
        }
    };
    let all = contract::documents(&contracts(), &toml, strict)
        .await
        .findings
        .join("\n");
    assert!(
        all.contains("ok/1.json: the unit refuses doc.keeper.shelf.1: an unknown field"),
        "{all}"
    );
    // The bad one is refused as it is, and a reader that ignores the field is clean.
    assert!(!all.contains("bad/1.json"), "{all}");
    contract::documents(&contracts(), &toml, read_shelf)
        .await
        .assert_clean();
}

/// A reader that reads what its unit.toml does not consume is refused by the hub and
/// found, whatever it does with the refusal.
#[tokio::test]
async fn an_undeclared_read_is_a_finding() {
    let toml = unit_toml(COUNTER);
    let sloppy = |hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String| async move {
        // The refusal is dropped, as a unit that falls back to a default would.
        drop(hub.doc_get("doc.keeper.mine.1").await);
        drop(hub.doc_keys("doc.keeper.").await);
        read_shelf(hub, name).await
    };
    let report = contract::documents(&contracts(), &toml, sloppy).await;
    let all = report.findings.join("\n");
    assert!(
        all.contains("asker reads doc.keeper.mine.1, which unit.toml does not consume"),
        "{all}"
    );
    assert!(
        all.contains("asker reads doc.keeper.>, which unit.toml does not consume"),
        "{all}"
    );
    assert_eq!(report.findings.len(), 2, "{all}");
    // A read that its own unit names, or the `consumes` name, is not one.
    let own = |hub: std::sync::Arc<dyn hgl_ai_kit::Hub>, name: String| async move {
        let keys = hub
            .doc_keys("doc.keeper.shelf.")
            .await
            .map_err(|e| e.to_string())?;
        assert!(!keys.is_empty());
        drop(
            hub.doc_get("doc.asker.mine")
                .await
                .map_err(|e| e.to_string())?,
        );
        read_shelf(hub, name).await
    };
    contract::documents(&contracts(), &toml, own)
        .await
        .assert_clean();
}

/// A service that consumes more of the hub than its unit.toml names does not start.
#[tokio::test]
async fn a_service_that_reads_beyond_its_consumes_is_found() {
    let toml = unit_toml("name = \"wide\"\nconsumes = [\"evt.feed.say.v1\"]\n");
    let report = contract::service(&contracts(), &toml, |hub| {
        Service::new("wide", "v1", hub)
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .consume(&["evt.feed.>"])
            .start(Careless)
    })
    .await;
    let all = report.findings.join("\n");
    assert!(
        all.contains("wide did not start: the hub refused evt.feed.>"),
        "{all}"
    );
    assert!(
        all.contains("wide reads evt.feed.>, which unit.toml does not consume"),
        "{all}"
    );
}

const READER: &str = "name = \"reader\"\nconsumes = [\"file.reader.limits.v1\"]\n";

/// A unit's reader of the file `file.reader.limits.v1`, as the value that it reads as.
fn read_limits(value: &serde_json::Value) -> Result<(), String> {
    match value["limit"].as_u64() {
        Some(n) if n >= 1 => Ok(()),
        _ => Err(format!("no limit in {value}")),
    }
}

/// Each consumed file example goes through the reader: an `ok` one is read, with a field
/// the reader does not know, and a `bad` one refused.
#[test]
fn each_file_example_goes_through_the_reader() {
    let toml = unit_toml(READER);
    let seen = std::cell::RefCell::new(Vec::new());
    let report = contract::files(&contracts(), &toml, |id, v| {
        seen.borrow_mut().push((id.to_owned(), v.clone()));
        read_limits(v)
    });
    report.assert_clean();
    assert_eq!(report.played.len(), 2, "{:?}", report.played);
    let seen = seen.into_inner();
    assert!(seen.iter().all(|(id, _)| id == "file.reader.limits.v1"));
    let unknown = hgl_ai_kit::testing::player::UNKNOWN;
    assert!(
        seen.iter().any(|(_, v)| v.get(unknown).is_some()),
        "{seen:?}"
    );
    assert!(seen.iter().any(|(_, v)| v["limit"] == 0), "{seen:?}");
    // A reader that refuses what it does not know, takes nothing that is bad, or none.
    let strict = contract::files(&contracts(), &toml, |_, v| match v.get(unknown) {
        Some(_) => Err("unknown field".into()),
        None => read_limits(v),
    });
    let all = strict.findings.join("\n");
    assert!(
        all.contains("ok/1.json: the unit refuses it: unknown field"),
        "{all}"
    );
    let lax = contract::files(&contracts(), &toml, |_, _| Ok(()));
    assert!(
        lax.findings
            .join("\n")
            .contains("bad/1.json: the unit reads it")
    );
    let none = contract::files(&contracts(), &toml, |_, _| Err("no".into()));
    assert!(
        none.findings
            .join("\n")
            .contains("ok/1.json: the unit refuses it: no")
    );
}

/// A unit that consumes no file has nothing to play, which `assert_clean` does not pass.
#[test]
fn a_unit_with_no_file_has_nothing_played() {
    let toml = unit_toml(COUNTER);
    let report = contract::files(&contracts(), &toml, |_, _| Ok(()));
    assert!(report.findings.is_empty() && report.played.is_empty());
    assert!(std::panic::catch_unwind(|| report.assert_clean()).is_err());
}

/// Takes notes for each seat that the shelf names, by an inbox that it opens as the shelf
/// changes, and reads their envelopes alone.
struct Rooms(tokio::task::JoinHandle<()>, Opening);

/// Where a task of the unit's own opens an inbox for a note that it has taken: `true` from
/// the note until the inbox is open. The task opens it only once a health check waits.
#[derive(Clone, Default)]
struct Opening(std::sync::Arc<(tokio::sync::watch::Sender<bool>, tokio::sync::Notify)>);

#[async_trait]
impl Unit for Rooms {
    async fn checks(&self, _: &Ctx) -> Vec<hgl_ai_kit::Check> {
        let (opening, asked) = &*self.1.0;
        let mut open = opening.subscribe();
        if *open.borrow_and_update() {
            asked.notify_one();
            open.wait_for(|opening| !opening).await.unwrap();
        }
        Vec::new()
    }
}

impl Drop for Rooms {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `term`: it refuses each note instead. One that the kit cannot read, it refuses anyway.
async fn rooms(
    hub: std::sync::Arc<dyn hgl_ai_kit::Hub>,
    term: bool,
) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Running> {
    use futures::StreamExt as _;
    let mut shelf = hub.doc_watch("doc.keeper.shelf.main").await?;
    let reader = hub.clone();
    let task = tokio::spawn(async move {
        let mut inboxes = futures::stream::SelectAll::new();
        let mut open = std::collections::BTreeSet::new();
        loop {
            tokio::select! {
                doc = shelf.next() => {
                    for seat in doc.unwrap().unwrap().value["of"].as_str().unwrap().split(' ') {
                        let seat = seat.to_owned();
                        if open.insert(seat.clone()) {
                            let to = hgl_ai_kit::Seat::Control { name: seat.clone() };
                            let Ok(inbox) = reader.note_inbox(&seat, &to).await else {
                                return;
                            };
                            inboxes.push(inbox.deliveries);
                        }
                    }
                }
                Some(d) = inboxes.next() => {
                    let d = d.unwrap();
                    match term || d.message.is_err() {
                        true => d.term().await.unwrap(),
                        false => d.ack().await.unwrap(),
                    }
                }
            }
        }
    });
    with_task(hub, task, Opening::default()).await
}

/// A service whose task of its own reads the notes.
async fn with_task(
    hub: std::sync::Arc<dyn hgl_ai_kit::Hub>,
    task: tokio::task::JoinHandle<()>,
    opening: Opening,
) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Running> {
    Service::new("rooms", "v1", hub)
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .start(Rooms(task, opening))
        .await
}

/// The examples of `note.build.v1` are to a worker, by its parts.
const ROOMS: &str = "name = \"rooms\"\nconsumes = [\"envelope.v1\", \"note.assign.v1\", \"note.build.v1\", \"doc.keeper.shelf.v1\"]\n";

fn shelf(seats: &str) -> Fixtures {
    Fixtures::new().doc("doc.keeper.shelf.v1", "main", json!({ "of": seats }))
}

/// A unit that names `envelope.v1` takes notes by inboxes that it opens as it runs: each
/// is given a note, and the examples of the notes that it names are taken. Its manifest
/// alone grants the reads, and nothing is said of a note's body (hgl-ai#2540).
#[tokio::test]
async fn a_unit_takes_notes_by_their_envelopes_in_inboxes_of_its_own() {
    let mut roots = contracts();
    roots.push(data::contracts().join("roles"));
    let run = async |term| {
        let toml = unit_toml(ROOMS);
        let prepare = |p: &mut Player| p.fixtures = shelf("desk den");
        contract::service_with(&roots, &toml, prepare, |hub| rooms(hub, term)).await
    };
    let report = run(false).await;
    report.assert_clean();
    let played = report.played.join("\n");
    for from in [
        "envelope.v1 to control.den",
        "envelope.v1 to control.desk",
        "note.assign.v1.examples/ok/",
        "note.build.v1.examples/ok/build-before-named-tests.json",
    ] {
        assert!(played.contains(from), "{from}: {played}");
    }
    let bad = |p: &String| p.contains("note.assign.v1.examples/bad/");
    assert!(report.not_run.iter().any(bad) && !report.played.iter().any(bad));
    let all = run(true).await.findings.join("\n");
    assert!(
        all.contains("envelope.v1 to control.den: rooms refuses a note"),
        "{all}"
    );
}

fn manifest(consumes: &str) -> hgl_ai_kit::testing::player::UnitToml {
    let toml = unit_toml(&format!("name = \"rooms\"\nconsumes = [{consumes}]\n"));
    hgl_ai_kit::testing::player::UnitToml::load(&toml).unwrap()
}

/// A seat that comes later, as by a change of the rules, is read under the same manifest.
#[tokio::test]
async fn an_inbox_opened_later_is_read_by_the_manifest() {
    let mut player = Player::new(&contracts()).unwrap();
    let unit = manifest("\"envelope.v1\", \"doc.keeper.shelf.v1\"");
    player.limit_reads(&unit);
    player.fixtures = shelf("hall");
    assert!(player.supply_docs(&unit).await.is_empty());
    let running = rooms(player.connect("rooms"), false).await.unwrap();
    let hub = player.hub.clone();
    let open = async |n| {
        let opened = |h: &MemoryHub| h.note_readers("rooms").len() == n;
        hub.until(|h| opened(h) || !h.refused_reads().is_empty())
            .await;
        assert!(opened(&hub), "{:?}", hub.refused_reads());
    };
    open(1).await;
    let keeper = player.connect(&player.identity("keeper"));
    let doc = keeper.doc_get("doc.keeper.shelf.main").await.unwrap();
    let revision = doc.unwrap().revision;
    let next = json!({ "of": "hall loft" });
    keeper
        .doc_update("doc.keeper.shelf.main", next, revision)
        .await
        .unwrap();
    open(2).await;
    // By its name and by its key, whoever the note was to before.
    let worker = json!({ "kind": "worker", "role": "impl", "repo": "r", "issue": 1 });
    let note = json!({
        "env": { "id": "", "kind": "note.note", "v": 1, "time": "20261218T000000Z",
                 "sender": "operator", "to_parts": worker },
        "body": {},
    });
    let readers = hub.note_readers("rooms");
    for seat in ["loft", "control.loft"] {
        player.seat = seat.into();
        let (_, place) = player.give(&note, true).unwrap();
        hub.until(|h| !h.events(&place).is_empty()).await;
        assert_eq!(hub.events(&place), [hgl_ai_kit::hub::memory::Ev::Ack]);
        let given = readers.iter().map(|r| hub.given(r, &place));
        assert_eq!(given.collect::<Vec<_>>(), [0, 1]);
    }
    assert!(player.refused_reads(&unit).is_empty());
    running.stop().await.unwrap();
}

/// A manifest with neither `envelope.v1` nor a note opens no inbox.
#[tokio::test]
async fn an_inbox_that_the_manifest_does_not_declare_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let unit = manifest("\"doc.keeper.shelf.v1\"");
    player.limit_reads(&unit);
    let seat = hgl_ai_kit::Seat::Control {
        name: "hall".into(),
    };
    let opened = player.connect("rooms").note_inbox("hall", &seat).await;
    assert!(matches!(opened, Err(hgl_ai_kit::HubError::Denied { .. })));
    let refused = player.refused_reads(&unit);
    assert!(refused[0].contains("rooms reads note.control.hall"));
}

/// The contract test of a unit that names `envelope.v1`, whose task has the hub.
async fn notes_of<T>(
    task: impl FnOnce(std::sync::Arc<dyn hgl_ai_kit::Hub>) -> T,
) -> contract::Report
where
    T: Future<Output = ()> + Send + 'static,
{
    notes_with(Opening::default(), task).await
}

async fn notes_with<T>(
    opening: Opening,
    task: impl FnOnce(std::sync::Arc<dyn hgl_ai_kit::Hub>) -> T,
) -> contract::Report
where
    T: Future<Output = ()> + Send + 'static,
{
    let toml = unit_toml("name = \"rooms\"\nconsumes = [\"envelope.v1\"]\n");
    contract::service(&contracts(), &toml, |hub| {
        let task = tokio::spawn(task(hub.clone()));
        with_task(hub, task, opening)
    })
    .await
}

/// Take the next note of an inbox.
async fn take(notes: &mut hgl_ai_kit::hub::Deliveries) {
    use futures::StreamExt as _;
    notes.next().await.unwrap().unwrap().ack().await.unwrap();
}

#[track_caller]
fn assert_given(report: &contract::Report, to: &[&str]) {
    report.assert_clean();
    let notes = report.played.iter().filter_map(|p| p.split_once(" to "));
    let mut notes: Vec<_> = notes.map(|(_, seat)| seat).collect();
    notes.sort();
    assert_eq!(notes, to, "{report:?}");
}

fn control(name: &str) -> hgl_ai_kit::Seat {
    hgl_ai_kit::Seat::Control { name: name.into() }
}

/// An inbox that the last note has the unit open is given one too, where the unit's health
/// waits for it to be open.
#[tokio::test]
async fn an_inbox_opened_by_the_last_note_is_played() {
    let opening = Opening::default();
    let state = opening.clone();
    let report = notes_with(opening, |hub| async move {
        let mut desk = hub.note_inbox("desk", &control("desk")).await.unwrap();
        take(&mut desk.deliveries).await;
        let (opening, asked) = &*state.0;
        opening.send_replace(true);
        asked.notified().await;
        let mut loft = hub.note_inbox("loft", &control("loft")).await.unwrap();
        opening.send_replace(false);
        take(&mut loft.deliveries).await;
        std::future::pending().await
    })
    .await;
    assert_given(&report, &["control.desk", "control.loft"]);
}

/// Each open inbox has its note at once: the unit may read them in any order.
#[tokio::test]
async fn inboxes_are_read_in_an_order_of_the_units_own() {
    let report = notes_of(|hub| async move {
        let mut desk = hub.note_inbox("desk", &control("desk")).await.unwrap();
        let mut loft = hub.note_inbox("loft", &control("loft")).await.unwrap();
        take(&mut loft.deliveries).await;
        // One that opens while desk's note waits.
        let mut attic = hub.note_inbox("attic", &control("attic")).await.unwrap();
        take(&mut attic.deliveries).await;
        take(&mut desk.deliveries).await;
        std::future::pending().await
    })
    .await;
    assert_given(&report, &["control.attic", "control.desk", "control.loft"]);
}

/// An inbox that is closed is not open for a stream of events by its durable name.
#[tokio::test]
async fn a_stream_of_events_is_no_open_inbox() {
    let report = notes_of(|hub| async move {
        let desk = hub.note_inbox("desk", &control("desk")).await.unwrap();
        let events = hub.consume("desk", &["evt.rooms.>".into()]).await;
        drop(desk);
        let mut loft = hub.note_inbox("loft", &control("loft")).await.unwrap();
        take(&mut loft.deliveries).await;
        std::future::pending::<()>().await;
        drop(events);
    })
    .await;
    assert_given(&report, &["control.loft"]);
}

/// An inbox that is not read has taken nothing, though another reader has its note; and
/// one that the unit closes is waited for no more.
#[tokio::test]
async fn an_inbox_closed_before_it_takes_its_note_is_not_played() {
    use futures::StreamExt as _;
    let report = notes_of(|hub| async move {
        let den = hub.note_inbox("den", &control("den")).await.unwrap();
        let mut all = hub.consume("rest", &["note.>".into()]).await.unwrap();
        // Den's own note, by the other reader.
        all.next().await.unwrap().unwrap().ack().await.unwrap();
        tokio::task::yield_now().await;
        drop(den);
        while let Some(d) = all.next().await {
            d.unwrap().ack().await.unwrap();
        }
    })
    .await;
    report.assert_clean();
    let notes: Vec<_> = report
        .played
        .iter()
        .filter(|p| p.contains(" to "))
        .collect();
    assert_eq!(notes, ["envelope.v1 to played-to"]);
}

/// An inbox of a wildcard is given the note of a seat that it reads; one that reads no
/// seat's is a finding.
#[tokio::test]
async fn a_wildcard_inbox_is_given_a_seat_that_it_reads() {
    use futures::StreamExt as _;
    use hgl_ai_kit::SeatKind::{Control, Topic, Worker};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static UNREAD: AtomicUsize = AtomicUsize::new(0);
    let unread = &UNREAD;
    let run = async |filters: Vec<String>| {
        notes_of(|hub| async move {
            let mut notes = hub.consume("notes", &filters).await.unwrap();
            while let Some(d) = notes.next().await {
                let d = d.unwrap();
                unread.fetch_add(d.message.is_err().into(), Relaxed);
                d.ack().await.unwrap();
            }
        })
        .await
    };
    for (filters, seat) in [
        (Worker.note_filters(), "worker.impl.played.1"),
        (Topic.note_filters(), "topic.played-to.played.1"),
        (Control.note_filters(), "played-to"),
        (vec!["note.control.*".into()], "control.played-to"),
        (
            vec!["note.worker.review.>".into()],
            "worker.review.played.1",
        ),
    ] {
        let report = run(filters).await;
        report.assert_clean();
        let from = format!("envelope.v1 to {seat}");
        assert!(report.played.contains(&from), "{from}: {report:?}");
    }
    let findings = run(vec!["note.a.b".into()]).await.findings;
    assert_eq!(
        findings,
        ["rooms reads notes by [\"note.a.b\"], which no seat's notes match"]
    );
    assert_eq!(unread.load(Relaxed), 0);
}

/// A wildcard beside a seat's own inbox ends each note for itself alone, as one for the
/// notes of seats that are gone does: no refusal by either. What the seat's own inbox ends
/// is one, and the examples go to it, not to the wildcard (hgl-ai#2540).
#[tokio::test]
async fn a_note_is_refused_by_the_inbox_of_its_seat_alone() {
    use futures::StreamExt as _;
    let mut roots = contracts();
    roots.push(data::contracts().join("roles"));
    let toml = unit_toml("name = \"rooms\"\nconsumes = [\"envelope.v1\", \"note.assign.v1\"]\n");
    let run = async |refused: &'static str, fixture: bool| {
        let prepare = |player: &mut Player| {
            if fixture {
                player.seat = "desk".into();
            }
        };
        contract::service_with(&roots, &toml, prepare, |hub| {
            let reader = hub.clone();
            let task = tokio::spawn(async move {
                let desk = reader.note_inbox("desk", &control("desk")).await.unwrap();
                let all = reader.consume("all", &["note.control.*".into()]).await;
                let (mut desk, mut all) = (desk.deliveries, all.unwrap());
                loop {
                    let (d, end) = tokio::select! {
                        d = all.next() => (d.unwrap().unwrap(), true),
                        d = desk.next() => {
                            let d = d.unwrap().unwrap();
                            let end = d.message.as_ref().unwrap().env.kind == refused;
                            (d, end)
                        }
                    };
                    match end {
                        true => d.term().await.unwrap(),
                        false => d.ack().await.unwrap(),
                    }
                }
            });
            with_task(hub, task, Opening::default())
        })
        .await
    };
    let report = run("", false).await;
    report.assert_clean();
    let mut played = report.played.iter();
    assert!(
        played.any(|p| p == "envelope.v1 to control.played-to"),
        "{report:?}"
    );
    let findings = run("note.x-kit-unread", false).await.findings;
    let own = "envelope.v1 to control.desk: rooms refuses a note it takes by its envelope";
    assert_eq!(findings, [own]);
    let example = |f: &String| f.contains("note.assign.v1.examples/ok/") && f.contains("refuses");
    for fixture in [false, true] {
        let findings = run("note.assign", fixture).await.findings;
        assert!(
            !findings.is_empty() && findings.iter().all(example),
            "{findings:?}"
        );
    }
}

/// Durables of a unit, each of the filters it names, that `end` or acknowledge each note:
/// `(durable, filters, end)`. `served` is what a fixture names as the seat that it serves.
async fn durables(
    served: Option<&'static str>,
    each: Vec<(&'static str, Vec<&'static str>, bool)>,
) -> contract::Report {
    use futures::StreamExt as _;
    let mut roots = contracts();
    roots.push(data::contracts().join("roles"));
    let toml = unit_toml("name = \"rooms\"\nconsumes = [\"envelope.v1\"]\n");
    let prepare = |p: &mut Player| {
        if let Some(seat) = served {
            p.seat = seat.into();
        }
    };
    contract::service_with(&roots, &toml, prepare, |hub| {
        let reader = hub.clone();
        let task = tokio::spawn(async move {
            let mut all = Vec::new();
            for (durable, filters, end) in each {
                let filters: Vec<String> = filters.into_iter().map(String::from).collect();
                let mut notes = reader.consume(durable, &filters).await.unwrap();
                all.push(tokio::spawn(async move {
                    while let Some(d) = notes.next().await {
                        let d = d.unwrap();
                        match end {
                            true => d.term().await.unwrap(),
                            false => d.ack().await.unwrap(),
                        }
                    }
                }));
            }
            futures::future::join_all(all).await;
        });
        with_task(hub, task, Opening::default())
    })
    .await
}

/// hgl-ai#3271: on one durable of an exact seat and a wildcard, the seat that a filter names
/// is the one that is played, in either order of the filters, and what the unit does with its
/// note is judged: the made-up seat of the wildcard has no refusal to find.
#[tokio::test]
async fn an_exact_seat_is_played_before_the_made_up_one_of_a_wildcard() {
    let own = "envelope.v1 to control.desk: rooms refuses a note it takes by its envelope";
    for filters in [
        vec!["note.worker.*.*.*", "note.control.desk"],
        vec!["note.control.desk", "note.worker.*.*.*"],
    ] {
        let acked = durables(None, vec![("mixed", filters.clone(), false)]).await;
        acked.assert_clean();
        let played = acked.played.join("\n");
        assert!(played.contains("envelope.v1 to control.desk"), "{played}");
        assert!(!played.contains("worker"), "{played}");
        let ended = durables(None, vec![("mixed", filters.clone(), true)]).await;
        assert_eq!(ended.findings, [own], "{filters:?}");
    }
}

#[tokio::test]
async fn only_the_most_specific_inbox_serves_the_named_seat() {
    for filter in ["note.control.desk", "note.control.*"] {
        for seat in ["desk", "control.desk"] {
            let run = async |end| {
                durables(
                    Some(seat),
                    vec![("all", vec!["note.>"], true), ("desk", vec![filter], end)],
                )
                .await
            };
            let report = run(false).await;
            assert_given(&report, &["control.desk", "played-to"]);
            assert_eq!(
                run(true).await.findings,
                ["envelope.v1 to control.desk: rooms refuses a note it takes by its envelope"]
            );
        }
    }
}

/// hgl-ai#3271: a fixture names a seat that the unit serves on a wildcard durable; its note
/// is played to it, and the unit ending it is found. An observer's own durable, of other
/// seats' notes, may end its copy.
#[tokio::test]
async fn a_served_seat_on_a_wildcard_durable_is_judged() {
    let own = "envelope.v1 to control.desk: rooms refuses a note it takes by its envelope";
    let observer = ("late", vec!["note.worker.*.*.*"], true);
    let wild = |end| ("wild", vec!["note.control.*"], end);
    let acked = durables(Some("control.desk"), vec![wild(false), observer.clone()]).await;
    acked.assert_clean();
    assert!(
        acked
            .played
            .iter()
            .any(|p| p == "envelope.v1 to control.desk"),
        "{acked:?}"
    );
    let ended = durables(Some("control.desk"), vec![wild(true), observer]).await;
    assert_eq!(ended.findings, [own]);
    // Named by no fixture, the wildcard's seat is made up, and ending it is no refusal.
    durables(None, vec![wild(true)]).await.assert_clean();
}

/// A note that a unit also provides is no less one that it must read.
#[tokio::test]
async fn a_note_that_a_unit_provides_and_does_not_read_is_found() {
    let mut roots = contracts();
    roots.push(data::contracts().join("roles"));
    let toml = unit_toml(
        "name = \"rooms\"\nprovides = [\"note.assign.v1\"]\nconsumes = [\"note.assign.v1\"]\n",
    );
    let start = |hub| with_task(hub, tokio::spawn(async {}), Opening::default());
    let report = contract::service(&roots, &toml, start).await;
    let found = "rooms consumes note.assign.v1 but reads no subject of it";
    assert!(report.findings.iter().any(|f| f == found), "{report:?}");
}

/// Only the version of the envelope that the player gives notes by grants their reads.
#[test]
fn another_version_of_the_envelope_reads_no_note() {
    use hgl_ai_kit::testing::player::reads_of;
    assert_eq!(reads_of(&manifest("\"envelope.v1\"")), ["note.>"]);
    assert!(reads_of(&manifest("\"envelope.v2\"")).is_empty());
}

/// A unit that consumes `alive.v1` is given its examples under the names that their
/// values have, reads those of every unit, and no other document of theirs.
#[tokio::test]
async fn the_signs_of_life_of_every_unit_are_read() {
    let toml = unit_toml("name = \"page\"\nconsumes = [\"alive.v1\"]\n");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&seen);
    let report = contract::documents(&contracts(), &toml, move |hub, name| {
        record.lock().unwrap().push(name.clone());
        async move {
            let doc = hub.doc_get(&name).await.map_err(|e| e.to_string())?;
            let value = doc.ok_or("none")?.value;
            let sign: hgl_ai_kit::Alive =
                serde_json::from_value(value).map_err(|e| e.to_string())?;
            let at = hgl_ai_kit::clock::parse_stamp(&sign.at).is_some();
            (at && sign.every_s > 0 && sign.silent_after > 0)
                .then_some(())
                .ok_or("bad".into())
        }
    })
    .await;
    report.assert_clean();
    let seen = seen.lock().unwrap().clone();
    for name in [
        "doc.rules.alive.host-a",
        "doc.bridge.alive.host-b",
        "doc.played.alive.bad-no-unit",
    ] {
        assert!(seen.iter().any(|s| s == name), "{name}: {seen:?}");
    }
    let roots = contracts();
    let other = contract::documents(&roots, &toml, |hub, _| async move {
        let read = hub.doc_get("doc.rules.rules").await;
        read.map(drop).map_err(|e| e.to_string())
    });
    let all = other.await.findings.join("\n");
    assert!(all.contains("page reads doc.rules.rules"), "{all}");
}
