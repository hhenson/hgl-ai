//! Contract tests for `units/owner/` against `contracts/`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use hgl_ai_kit::{
    Hub, Reply, Seat,
    testing::{contract, hub_process::OwnedDir, player::Fixtures, player::Player, schema::Schemas},
};
use hgl_ai_owner::{
    command::{self, Cmd},
    import::mark_id,
    model::Thread,
    schema, service,
    settings::Live,
    store::Opened,
    way,
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 13] = [
    "common", "owner", "roles", "release", "rules", "bridge", "state", "forge", "usage", "lander",
    "deploy", "builder", "tester",
];
const WITHDRAW: &str = "roles/evt.roles.question.v1.examples/ok/withdraw.json";
/// Both units' examples open one thread, and both versions' answer it: each has a run.
const ROLES_ASK: &str = "roles/evt.roles.question.v1.examples/ok/";
const RELEASE_ASKS: &str = "release/evt.release.question.v1.examples/ok/";
const V1: &str = "owner/req.owner.answer.v1.examples/ok/";
const V2: &str = "owner/req.owner.answer.v2.examples/ok/";
/// It goes on with a search: `after` is what this unit gave, and no example gives it. The unit
/// tests go on with a search.
const NEXT: &str = "owner/req.owner.find.v1.examples/ok/decisions-next.json";

/// The good example of what the unit does not do yet: a button for a rule, which it refuses as
/// it comes.
const LATER: [&str; 1] = ["act-rule"];

fn is_later(name: &str) -> bool {
    let example = name.strip_prefix(V2);
    let example = example.and_then(|name| name.strip_suffix(".json"));
    example.is_some_and(|name| LATER.contains(&name))
}

/// The kit's player reads a directory: the contracts and the unit's manifest in one, less
/// the files whose names begin as one of `without`.
fn staged(without: &[&str], unit: &str) -> OwnedDir {
    let dir = OwnedDir::new("owner-contracts").unwrap();
    for (name, text) in CONTRACTS.iter() {
        let owner = name.split('/').next().unwrap();
        let left_out = without.iter().any(|start| name.starts_with(start));
        if !UNITS.contains(&owner) || left_out || is_later(name) {
            continue;
        }
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("unit.toml"), unit).unwrap();
    dir
}

fn roots(staged: &Path) -> Vec<PathBuf> {
    UNITS.map(|name| staged.join("contracts").join(name)).into()
}

/// The threads that the examples of the owner's words name and no example opens.
async fn seed(hub: &dyn Hub) {
    let threads = [
        ("q-0badc0de", "question"),
        ("q-feedf00d", "question"),
        ("c-89ab4567", "conversation"),
        // An example of `evt.rules.changed` names it.
        ("q-48e3329e", "question"),
        ("c-39470001", "conversation"),
        // The examples of a proposal are of this one.
        ("c-39640001", "conversation"),
        // An example puts an old decision into it, and then another brings it in: so it is
        // an open one of v2 until then.
        ("q-39480001", "question"),
    ];
    for (id, kind) in threads {
        // The deputy's examples are of its own thread.
        let seat = match id {
            "c-39470001" | "c-39640001" => "deputy",
            _ => "seat-a",
        };
        let mut record = json!({
            "id": id, "kind": kind, "title": "Of an example", "state": "open", "seat": seat,
            "created_at": "20261127T100000Z", "updated_at": "20261127T100000Z", "seq": 0,
        });
        let decision = |id: &str| {
            json!({ "id": id, "at": "20261127T100000Z", "by": "operator",
            "line": "Of an example" })
        };
        match id {
            // The examples of a decision are of this one's, and replace that one's.
            "c-39470001" => {
                record["decisions"] = json!([decision("dec-3947-0002"), decision("dec-3947-0003")]);
                record["messages"] = json!([{ "id": "req-3947-0003", "sender": "owner",
                    "at": "20261127T100000Z", "body": "Every two weeks, please." }]);
            }
            "c-39640001" => {
                record["messages"] = json!([{ "id": "req-3964-0001", "sender": "owner",
                    "at": "20261223T160000Z", "body": "A release every two weeks." }]);
            }
            "q-39480001" => {
                record["title"] = json!("Keep the old log format?");
                record["created_at"] = json!("20261130T080000Z");
                record["messages"] = json!([{ "id": mark_id(id), "sender": "operator",
                    "at": "20261127T100000Z", "body": "This is v2's." }]);
            }
            "q-0badc0de" => record["decisions"] = json!([decision("dec-3947-0001")]),
            _ => {}
        }
        let opened = Opened {
            by: match id {
                "q-39480001" => format!("import:{id}"),
                _ => format!("opened-{id}"),
            },
            seat: Seat::Control { name: seat.into() },
            deputy: seat == "deputy",
            about: None,
            ask: None,
            import: None,
            ended: false,
            release: None,
        };
        let opened = serde_json::to_value(opened).unwrap();
        for (name, value) in [("opened", opened), ("thread", record)] {
            let name = format!("doc.owner.{name}.{id}");
            hub.doc_create(&name, value).await.unwrap();
        }
    }
}

/// Every good example is taken and every bad one refused, and all that the unit writes
/// matches its contract.
async fn play(dir: &OwnedDir) {
    let prepare = |player: &mut Player| {
        let tap = json!({ "asked": "tap", "alone": "tap" });
        let rules = json!({ "seat": [
                { "name": "seat-ctl", "role": "controller", "account": "claude-a",
                    "model": "model-b" },
                { "name": "architect", "role": "architect", "account": "claude-a",
                    "model": "model-b" }],
            // A decision waits: done, it would replace the one that another example replaces.
            "powers": { "task": tap, "priority": tap, "decision": tap, "rule": tap, "again": tap,
                "end_run": tap, "land": tap, "deploy": tap,
                "pass": { "asked": "at_once", "alone": "at_once" } },
            // As the example of a tap has it on the card.
            "tasks_in_hand": 6,
            // The examples of the owner's words choose of this menu.
            "deputy": { "host": "host-a", "default": "quick", "models": {
                "quick": { "model": "model-a", "accounts": ["claude-a"] },
                "deep": { "model": "model-b", "accounts": ["claude-a"] } } } });
        let filed = json!({ "op": "create_issue", "key": "k", "number": 40, "created": true });
        let set = json!({ "state": "changed", "revision": 7 });
        // What the examples of a landing and of a roll name.
        let pull = json!({ "repo": "demo", "number": 16, "folded": { "place": 1, "id": "evt-1" },
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445" });
        let host = json!({ "running_version": "1", "updated_at": "20261218T031000Z",
            "units": { "owner": { "installed": "9f8e7d6c5b4a39281706f5e4d3c2b1a098765432",
                "last_round": "", "state": "idle", "failed": {}, "seconds": {},
                "since_us": 0 } } });
        player.fixtures = Fixtures::new()
            .doc("doc.rules.v2", "rules", rules)
            .doc("doc.state.pr.v1", "demo.16", pull)
            .doc("doc.deploy.host.v1", "host-a", host)
            .reply("req.forge.write.v2", Reply::value(filed))
            .reply("req.rules.set.v1", Reply::value(set));
    };
    let start = |hub: Arc<dyn Hub>| async move {
        seed(hub.as_ref()).await;
        service::start(hub, Arc::new(Live::default())).await
    };
    let unit = dir.path().join("unit.toml");
    let report = contract::service_with(&roots(dir.path()), &unit, prepare, start).await;
    report.assert_clean();
}

/// The questions' `withdraw` example closes the thread that the answer's examples are of,
/// and every event is played before the requests: so it has a run of its own.
#[tokio::test]
async fn the_owners_words() {
    for other in [V1, V2] {
        let without = [WITHDRAW, NEXT, RELEASE_ASKS, other];
        play(&staged(&without, include_str!("../unit.toml"))).await;
    }
}

/// The unit's manifest without its requests.
fn events_alone() -> String {
    let mut unit = include_str!("../unit.toml").to_owned();
    for id in ["answer.v1", "answer.v2", "find.v1", "import.v1"] {
        let request = format!("\"req.owner.{id}\",");
        assert!(unit.contains(&request), "{request}");
        unit = unit.replace(&request, "");
    }
    unit
}

#[tokio::test]
async fn the_agents_words() {
    play(&staged(&[RELEASE_ASKS], &events_alone())).await;
}

#[tokio::test]
async fn the_release_units_words() {
    play(&staged(&[ROLES_ASK], &events_alone())).await;
}

#[test]
fn the_thread_examples_are_read_and_written_as_the_contract_has_them() {
    let id = "doc.owner.thread.v1";
    let (mut ok, mut bad) = (0, 0);
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("owner/doc.owner.thread.v1.examples/") else {
            continue;
        };
        let mut value: Value = serde_json::from_str(text).unwrap();
        let read = serde_json::from_value::<Thread>(value.clone());
        if rest.starts_with("ok/") {
            assert!(schema::accepts(id, &value), "{name}");
            // A field that it does not know is not written again.
            let fields = value.as_object_mut().unwrap();
            fields.remove("a_field_a_later_version_adds");
            assert_eq!(
                serde_json::to_value(read.unwrap()).unwrap(),
                value,
                "{name}"
            );
            ok += 1;
        } else {
            assert!(!schema::accepts(id, &value), "{name}");
            bad += 1;
        }
    }
    assert!(ok > 0 && bad > 0);
}

/// Before the contract has an example of it: the row that a message asked for is not lost when
/// the record is written again.
#[test]
fn the_row_that_a_message_asked_for_is_read_and_written() {
    let value = json!({
        "id": "c-0123abcd", "kind": "conversation", "title": "A model", "state": "open",
        "seat": "deputy", "created_at": "20261223T160000Z", "updated_at": "20261223T160000Z",
        "messages": [{ "id": "r-1", "sender": "owner", "at": "20261223T160000Z",
            "body": "Shortly?", "asked_model": "quick" }],
        "seq": 1,
    });
    assert!(schema::accepts("doc.owner.thread.v1", &value));
    let read: Thread = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(read.messages[0].asked_model.as_deref(), Some("quick"));
    assert_eq!(serde_json::to_value(read).unwrap(), value);
}

/// The kit and the unit read `find-result.v1` alike, with its references into other files.
#[test]
fn the_results_examples_are_read_as_the_contract_has_them() {
    let id = "find-result.v1";
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir.path().join(format!("contracts/owner/{id}.schema.json"));
    let mut seen = [0, 0];
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("owner/find-result.v1.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let ok = rest.starts_with("ok/");
        assert_eq!(schema::accepts(id, &value), ok, "{name}");
        assert_eq!(schemas.validate(&schema, &value).is_empty(), ok, "{name}");
        seen[usize::from(ok)] += 1;
    }
    assert!(seen[0] > 0 && seen[1] > 0);
}

/// The kit and the unit read `note.answer.v1` alike, including `closed` without `by`.
#[test]
fn the_note_answer_examples_are_read_as_the_contract_has_them() {
    let id = "note.answer.v1";
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir.path().join(format!("contracts/roles/{id}.schema.json"));
    let mut seen = [0, 0];
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("roles/note.answer.v1.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let body = &value["body"];
        let ok = rest.starts_with("ok/");
        assert_eq!(schema::accepts(id, body), ok, "{name}");
        assert_eq!(schemas.validate(&schema, body).is_empty(), ok, "{name}");
        seen[usize::from(ok)] += 1;
    }
    assert!(seen[0] > 0 && seen[1] > 0);
}

/// The commands ask what `req.owner.find.v1` allows.
#[test]
fn the_search_commands_match_their_contract() {
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/owner/req.owner.find.v1.schema.json");
    let c = "c-89ab4567";
    let at = ["20261222T090000Z", "20261223T000000Z"];
    for (args, expected) in [
        (&["thread", "find"][..], json!({})),
        (
            &["find", "two weeks", "cadence", "\"a b\""],
            json!({ "words": "\"two weeks\" cadence \"a b\"" }),
        ),
        (
            &[
                "find",
                "--from",
                at[0],
                "--to",
                at[1],
                "--project",
                "demo",
                "zone",
                "--project",
                "other",
                "--changed",
                "end_run",
                "--via",
                "page",
                "--decided",
                "--limit",
                "7",
                "--after",
                "n-1",
            ],
            json!({ "words": "zone", "from": at[0], "to": at[1], "projects": ["demo", "other"],
                "changes": ["end_run"], "via": "page", "decided": true, "limit": 7,
                "after": "n-1" }),
        ),
        (&["find", "--around", at[0]], json!({ "around": at[0] })),
        (
            &["thread", "show", c, "--at", "r-1"],
            json!({ "thread": c, "message": "r-1" }),
        ),
        (
            &["show", c, "--at", "r-1", "--before", "0", "--after", "3"],
            json!({ "thread": c, "message": "r-1", "before": 0, "after": 3 }),
        ),
    ] {
        let Cmd::Find(order) = command::parse(args).unwrap() else {
            panic!("{args:?}")
        };
        assert_eq!(*order.body(), expected);
        let errors = schemas.validate(&schema, order.body());
        assert!(errors.is_empty(), "{args:?}: {errors:?}");
    }
    for bad in [
        &["find", "--from", "yesterday"][..],
        &["find", "--from", "2026-02-30"],
        &["find", "--to", "2026-2-3"],
        &["find", "--changed", "what"],
        &["find", "--via", "email"],
        &["find", "--limit", "0"],
        &["find", "--limit", "some"],
        &["find", "--after", ""],
        &["find", "--from", at[0], "--from", at[0]],
        &["find", "--project", "a/b"],
        &["find", ""],
        &["find", "--open"],
        &["import"],
        &["import", "--dry-run"],
        &["import", "/dev/null", "/dev/null"],
        &["import", "/dev/null", "--force"],
        &["show", c, "r-1"],
        &["show", c, "--before", "3"],
        &["show", c, "--at", "r 1"],
        &["show", "7", "--at", "r-1"],
    ] {
        let why = command::parse(bad).unwrap_err();
        assert!(
            why.downcast_ref::<hgl_ai_kit::command::Usage>().is_some(),
            "{bad:?}: {why}"
        );
    }
}

#[test]
fn the_ways_match_their_contract() {
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/owner/override.owner.v1.schema.json");
    for (way, item) in [
        ("close", "q-0123abcd"),
        ("skip", "evt-1"),
        ("unskip", "evt-1"),
    ] {
        let args = [way, item, "--thread", "q-0123abcd", "--reason", "it waits"];
        let order = way::parse(&args).unwrap();
        let errors = schemas.validate(&schema, order.body());
        assert!(errors.is_empty(), "{way}: {errors:?}");
    }
    for bad in [
        &["close"][..],
        &["close", "q-0123abcd"],
        &["close", "q-0123abcd", "--reason", " "],
        &["close", "evt-1", "--reason", "r"],
        &["skip", "evt 1", "--reason", "r"],
        &["skip", "evt-1", "--thread", "x", "--reason", "r"],
        &["answer", "q-0123abcd", "--reason", "r"],
        &["skip", "evt-1", "--reason", "r", "--reason", "r"],
        &["skip", "evt-1", "--reason", "r", "--id", "a b"],
        &["skip", "evt-1", "--reason"],
        &["skip", "evt-1", "--reason", "r", "--now", "1"],
    ] {
        assert!(way::parse(bad).is_err(), "{bad:?}");
    }
}

/// The owner's tap as the operator relays it is of the second version.
#[test]
fn the_taps_match_their_contract() {
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/owner/req.owner.answer.v2.schema.json");
    for verb in ["accept", "decline"] {
        let args = ["thread", verb, "c-89ab4567", "prop-1"];
        let Cmd::Order(order) = command::parse(&args).unwrap() else {
            panic!("{verb}")
        };
        let expected = json!({ "id": "c-89ab4567", "type": verb, "proposal": "prop-1",
            "user": "owner", "relayed": true });
        assert_eq!(*order.body(), expected);
        let errors = schemas.validate(&schema, order.body());
        assert!(errors.is_empty(), "{verb}: {errors:?}");
        assert!(command::parse(&["thread", verb, "c-89ab4567"]).is_err());
        // The value that the card showed goes with an accept alone, and null is one.
        for (shown, value) in [("null", Value::Null), ("6", json!(6))] {
            let args = [&args[..], &["--shown", shown]].concat();
            match command::parse(&args) {
                Ok(Cmd::Order(order)) if verb == "accept" => {
                    assert_eq!(order.body().get("shown"), Some(&value));
                    let errors = schemas.validate(&schema, order.body());
                    assert!(errors.is_empty(), "{shown}: {errors:?}");
                }
                other => assert!(verb == "decline" && other.is_err(), "{other:?}"),
            }
        }
        assert!(command::parse(&[&args[..], &["--shown", "six"]].concat()).is_err());
    }
}

/// The operator's commands ask what `req.owner.answer.v1` allows, marked as relayed.
#[test]
fn the_commands_match_their_contract() {
    let body = |args: &[&str]| match command::parse(args).unwrap() {
        Cmd::Order(order) => order.body().clone(),
        other => panic!("{other:?}"),
    };
    let dir = staged(&[], "");
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir
        .path()
        .join("contracts/owner/req.owner.answer.v1.schema.json");
    let q = "q-0123abcd";
    for (args, expected) in [
        (
            &["thread", "answer", q, "option", "b", "--note", "n"][..],
            json!({ "id": q, "type": "answer", "choice": "option", "option": "b", "note": "n",
                "user": "owner", "relayed": true }),
        ),
        (
            &[
                "answer", q, "other", "--body", "Neither", "--handle", "HPH", "--id", "r-1",
            ],
            json!({ "id": q, "type": "answer", "choice": "other", "text": "Neither",
                "user": "owner", "handle": "HPH", "relayed": true }),
        ),
        (
            &["say", q, "--body", "Go on", "--user", "github:o"],
            json!({ "id": q, "type": "owner_message", "body": "Go on", "user": "github:o",
                "relayed": true }),
        ),
        (
            &[
                "start", "--title", "T", "--body", "B", "--seat", "seat-ctl", "--issue", "demo#1",
            ],
            json!({ "type": "start", "title": "T", "body": "B", "seat": "seat-ctl",
                "issue": "demo#1", "user": "owner", "relayed": true }),
        ),
        (
            &["close", "c-89ab4567"],
            json!({ "id": "c-89ab4567", "type": "close", "user": "owner", "relayed": true }),
        ),
        (
            &[
                "decide",
                q,
                "--line",
                "Weekly.",
                "--issue",
                "demo#1",
                "--replaces",
                "c-89ab4567/d-1",
                "--message",
                "r-1",
            ],
            json!({ "id": q, "type": "decide", "line": "Weekly.", "issue": "demo#1",
                "replaces": { "thread": "c-89ab4567", "id": "d-1" }, "message": "r-1",
                "user": "owner", "relayed": true }),
        ),
        (
            &["thread", "correct", q, "d-1", "--issue", "demo#2"],
            json!({ "id": q, "type": "correct", "decision": "d-1", "issue": "demo#2",
                "user": "owner", "relayed": true }),
        ),
        (
            &["strike", q, "d-1"],
            json!({ "id": q, "type": "strike", "decision": "d-1", "user": "owner",
                "relayed": true }),
        ),
    ] {
        let body = body(args);
        assert_eq!(body, expected);
        let errors = schemas.validate(&schema, &body);
        assert!(errors.is_empty(), "{args:?}: {errors:?}");
    }
    for bad in [
        &["thread"][..],
        &["answer", q],
        &["answer", q, "option"],
        &["answer", q, "accept", "b"],
        &["answer", q, "other"],
        &["answer", q, "accept", "--body", "b"],
        &["answer", "c-89ab4567", "accept"],
        &["answer", q, "accept", "--handle", "H@P"],
        &["say", q],
        &["start", "--title", "T"],
        &["close", q],
        &["close", "c-89ab4567", "--body", "b"],
        &["show", "7"],
        &["list", "--kind", "note"],
        &["reply", q, "--body", "b"],
        &["withdraw", q],
        &["decide", q],
        &["decide", q, "--line", "a\nb"],
        &["decide", q, "--line", "a", "--replaces", "d-1"],
        &["decide", q, "--line", "a", "--issue", "demo"],
        &["correct", q, "d-1"],
        &["correct", q, "--line", "a"],
        &["strike", q],
        &["strike", q, "d-1", "--line", "a"],
        &["record", "--of", "owner"],
        &["record", "--body-file", "/dev/null", "--left-out"],
        &["record", "--of", "owner", "--body-file", "/dev/null"],
        &[
            "record",
            "--of",
            "owner",
            "--body",
            "Words that others can read.",
        ],
        &[
            "record",
            "--of",
            "seat-a",
            "--body-file",
            "/dev/null",
            "--left-out",
        ],
        &[
            "record",
            "--of",
            "owner",
            "--body-file",
            "/dev/null",
            "--left-out",
            "--day",
            "2026-02-30",
        ],
        &[
            "record",
            "--of",
            "owner",
            "--body-file",
            "/dev/null",
            "--left-out",
            "--day",
            "2026-2-3",
        ],
        &[
            "record",
            q,
            "--of",
            "owner",
            "--body-file",
            "/dev/null",
            "--left-out",
        ],
    ] {
        let why = command::parse(bad).unwrap_err();
        assert!(
            why.downcast_ref::<hgl_ai_kit::command::Usage>().is_some(),
            "{bad:?}: {why}"
        );
    }
    let record = [
        "thread",
        "record",
        "--of",
        "owner",
        "--left-out",
        "--body-file",
        "/dev/null",
    ];
    assert!(matches!(command::parse(&record).unwrap(), Cmd::Record(w) if w.left_out));
    assert_eq!(command::parse(&[]).unwrap(), Cmd::Serve);
}
