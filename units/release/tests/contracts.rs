//! Contract tests for `units/release/` against `contracts/`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use hgl_ai_kit::{
    command::{Command, Ctx, Done},
    testing::{contract, hub_process::OwnedDir},
    way::Check,
};
use hgl_ai_release::{
    List, command,
    figures::Live,
    installed::Installed,
    intake::Intake,
    prepare::Preparer,
    revoked::{self, Rules},
    run::Run,
    schema, service,
    sources::Absent,
    sync::Syncer,
    way,
};
use serde_json::Value;

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

/// The units whose contracts the player reads: this one's, and what it consumes.
const UNITS: [&str; 11] = [
    "common",
    "release",
    "scheduler",
    "lander",
    "forge",
    "roles",
    "bridge",
    "builder",
    "tester",
    "coordinator",
    "owner",
];

/// The kit's player reads a directory: the contracts of `UNITS` and the unit's manifest.
fn staged() -> OwnedDir {
    let dir = OwnedDir::new("release-contracts").unwrap();
    let of_units = |name: &str| {
        UNITS
            .iter()
            .any(|unit| name.split('/').next() == Some(unit))
    };
    for (name, text) in CONTRACTS.iter().filter(|(name, _)| of_units(name)) {
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("unit.toml"), include_str!("../unit.toml")).unwrap();
    dir
}

fn roots(staged: &Path) -> Vec<PathBuf> {
    UNITS.map(|name| staged.join("contracts").join(name)).into()
}

#[tokio::test]
async fn the_service() {
    let dir = staged();
    contract::service(&roots(dir.path()), &dir.path().join("unit.toml"), |hub| {
        // The examples' repositories are not served, so nothing is read of them.
        let none = || Arc::new(Absent("the player has no forge"));
        let list = Arc::new(List::own().unwrap());
        let figures = Arc::new(Live::new(None));
        let synced = Arc::new(Live::new(None));
        let syncer = Syncer::new(hub.clone(), list.clone(), synced, none(), none());
        let taken = Arc::new(Live::new(None));
        let intake = Intake::new(hub.clone(), list.clone(), taken, none());
        let preparer = Preparer::new(hub.clone(), list, figures, none(), none(), Rules::new(None));
        service::start(hub, preparer, syncer, intake, Installed::new(None))
    })
    .await
    .assert_clean();
}

struct Program;
impl Command for Program {
    fn unit(&self) -> &str {
        "release"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        vec![service::check(&List::own())]
    }
    fn run(&self, _ctx: &Ctx) -> anyhow::Result<Done> {
        command::plan(&List::own()?, "hgraph")
    }
}

#[test]
fn the_health_of_the_command() {
    let dir = staged();
    contract::command(&roots(dir.path()), &dir.path().join("unit.toml"), &Program).assert_clean();
}

/// Each example of `id`: `read` takes the good ones and refuses the bad ones.
fn examples(id: &str, read: impl Fn(&Value) -> anyhow::Result<()>) {
    examples_of("release", id, read);
}

fn examples_of(unit: &str, id: &str, read: impl Fn(&Value) -> anyhow::Result<()>) {
    for (kind, good) in [("ok", true), ("bad", false)] {
        let dir = format!("{unit}/{id}.examples/{kind}/");
        let of_kind: Vec<_> = CONTRACTS
            .iter()
            .filter(|(name, _)| name.starts_with(&dir))
            .collect();
        assert!(!of_kind.is_empty(), "{dir}");
        for (name, text) in of_kind {
            let got = read(&serde_json::from_str(text).unwrap());
            assert_eq!(got.is_ok(), good, "{name}: {got:?}");
        }
    }
}

#[test]
fn every_example_of_the_list_is_read_as_the_contract_says() {
    examples("file.release.release.v1", |value| {
        List::parse(&toml::to_string(value)?, "holder").map(drop)
    });
}

#[test]
fn every_example_of_a_run_is_read_as_the_contract_says() {
    examples("doc.release.run.v1", |value| {
        Run::read(value.clone()).map(drop)
    });
}

#[test]
fn every_example_of_an_override_is_read_as_the_contract_says() {
    let id = format!("override.release.v{}", way::VERSION);
    examples(&id, |value| {
        anyhow::ensure!(way::accepts(&value["body"]), "refused");
        Ok(())
    });
}

#[test]
fn every_example_of_the_landers_settings_is_read_as_the_contract_says() {
    examples_of("lander", "file.lander.landing.v1", |value| {
        // TOML has no null, so an example with one is no such file.
        revoked::read(&toml::to_string(value)?).map(drop)
    });
}

#[test]
fn every_example_of_a_question_is_read_as_the_contract_says() {
    examples("evt.release.question.v1", |value| {
        anyhow::ensure!(
            schema::accepts("evt.release.question.v1", &value["body"]),
            "refused"
        );
        Ok(())
    });
}

#[test]
fn every_example_of_an_owner_answer_is_read_as_the_contract_says() {
    examples_of("owner", "evt.owner.answer.v1", |value| {
        anyhow::ensure!(
            schema::accepts("evt.owner.answer.v1", &value["body"]),
            "refused"
        );
        Ok(())
    });
}

#[test]
fn run_reader_checks_relationships_beyond_the_schema() {
    use serde_json::json;
    let read = |fields: Value| {
        let mut run =
            json!({"repo":"demo","id":"one","state":"preparing","started_at":"20261224T060000Z"});
        run.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert!(schema::accepts("doc.release.run.v1", &run), "{run}");
        Run::read(run).is_ok()
    };
    let answer = json!({"id":"a","choice":"not_now","at":"20261224T060000Z"});
    let question = json!({"id":"q-0123abcd","version":"1.0.0","commit":"a".repeat(40),"stored_at":"20261224T060000Z"});
    for fields in [
        json!({"missing":["proof"]}),
        json!({"missing":[],"override":"o"}),
        json!({"answer":answer}),
        json!({"state":"abandoned","ended_at":"20261224T060000Z","version":"1.0.0","abandoned":[{"version":"1.0.1","at":"20261224T060000Z"}]}),
        json!({"steps":[{"name":"check-pypi","state":"set_aside"}]}),
    ] {
        assert!(!read(fields));
    }
    for state in ["publishing", "published"] {
        assert!(!read(
            json!({"state":state,"version":"1.0.0","commit":"a".repeat(40),"ended_at":"20261224T060000Z","question":question,"answer":answer})
        ));
    }
    let id = "20261224-060000-000001";
    let proof = |state: &str, mut row: Value| {
        row["platform"] = json!("linux-x86_64");
        row["state"] = json!(state);
        read(json!({"proofs":[row]}))
    };
    for bad in [
        json!({"status":"ci","build":id}),
        json!({"run":id}),
        json!({"integration":{},"status":"ci"}),
        json!({"integration":{},"build":id}),
    ] {
        assert!(!proof("open", bad));
    }
    for pending in [json!({}), json!({"build":id}), json!({"integration":{}})] {
        assert!(proof("open", pending.clone()));
        assert!(!proof("passed", pending));
    }
    for good in [
        json!({"status":"ci"}),
        json!({"build":id,"run":id}),
        json!({"integration":{"run":id}}),
    ] {
        assert!(proof("passed", good));
    }
}
