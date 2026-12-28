//! hgl-ai#2689: the packs of the kit and the contracts hold all that their tests need, and
//! run without the checkout.
use super::{
    target::{HOME, Home},
    *,
};
use base64::engine::general_purpose::STANDARD;
use std::{os::unix::fs::PermissionsExt as _, process::Command};

const PLANS: &str = "units/builder/plans/hgl-ai";
const COMPILE: &str = "[[step]]\nname='compile'\nparser='cargo'\n\
    run='cargo build --offline --locked --tests --message-format=json'\n";
/// Passes where it is packed with the file that it was built with.
const PASSES: &str = r#"#[test]
fn reads_the_pack() {
    let program = std::env::current_exe().unwrap();
    let pack = program.parent().unwrap().parent().unwrap();
    let held = std::fs::read_to_string(pack.join("contracts/demo/a.json")).unwrap();
    assert_eq!(held, include_str!("../../contracts/demo/a.json"));
}
"#;
const FAILS: &str = "#[test]\nfn fails() { panic!(\"on purpose\"); }\n";

fn plan(unit: &str, steps: &str) -> String {
    format!("repo='{HOME}'\nunit='{unit}'\n{steps}")
}

/// Steps that run these programs.
fn tests(unit: &str, programs: &[&str]) -> String {
    let steps = programs.iter();
    let steps = steps.map(|p| format!("[[step]]\nname='{p}'\nrun='tests/{p}'\n"));
    plan(unit, &steps.collect::<String>())
}

/// A small kit with a suite that passes and one that fails, and the plans of both areas.
async fn home() -> Home {
    let home = Home::new().await;
    // As the service does before its first job: a lane has a rustup home of its own.
    let exec = &home.site.worker.lane.exec;
    exec.take_over(&Default::default()).unwrap();
    home.land(&[
        (
            "kit/Cargo.toml",
            "[package]\nname='small'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
        ),
        (
            "kit/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"small\"\nversion = \"0.1.0\"\n",
        ),
        ("kit/src/lib.rs", ""),
        ("kit/tests/contracts.rs", PASSES),
        ("kit/tests/harness.rs", FAILS),
        ("kit/tests/fixtures/contracts/echo/b.json", "[]\n"),
        ("kit/tests/fixtures/more.toml", "a=1\n"),
        ("kit/tests/sample_unit/unit.toml", "name='sample'\n"),
        (&format!("{PLANS}/kit/recipe.toml"), &plan("kit", COMPILE)),
        (
            &format!("{PLANS}/kit/tests.toml"),
            &tests("kit", &["small", "contracts", "harness"]),
        ),
        (
            &format!("{PLANS}/contracts/recipe.toml"),
            &plan("contracts", &COMPILE.replace("--tests", "--test contracts")),
        ),
        (
            &format!("{PLANS}/contracts/tests.toml"),
            &tests("contracts", &["contracts"]),
        ),
    ]);
    home
}

/// Fetch each file that the record names, as the tester does.
async fn fetch(home: &Home, row: &Value) -> tempfile::TempDir {
    let place = tempfile::tempdir().unwrap();
    for path in home.site.packed(row) {
        let ask = json!({"id":row["id"],"step":path,"bytes":"0-65536"});
        let to = place.path().join(&path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let mut held = Vec::new();
        loop {
            let mut ask = ask.clone();
            ask["bytes"] = format!("{}-{}", held.len(), held.len() + 65536).into();
            let h = home.site.h.as_ref();
            let reply = home
                .site
                .worker
                .local_read(h, "req.builder.artifact", &ask, false);
            let value = reply.await.unwrap().value.unwrap();
            held.extend(STANDARD.decode(value["data"].as_str().unwrap()).unwrap());
            if held.len() as u64 == value["size"].as_u64().unwrap() {
                // A child writes it. One that another test forks could hold a writer of this
                // process, and a program that is open for writing does not start (ETXTBSY).
                let staged = tempfile::NamedTempFile::new().unwrap();
                fs::write(staged.path(), &held).unwrap();
                let copied = Command::new("cp").arg(staged.path()).arg(&to).status();
                assert!(copied.unwrap().success());
                let mode = value["mode"].as_u64().unwrap() as u32;
                fs::set_permissions(&to, fs::Permissions::from_mode(mode)).unwrap();
                break;
            }
        }
    }
    place
}

fn passes(pack: &Path, program: &str) -> bool {
    let mut run = Command::new(pack.join("tests").join(program));
    let out = run.current_dir(pack).env_clear().output().unwrap();
    out.status.success()
}

const DATA: [&str; 4] = [
    "contracts/demo/a.json",
    "kit/tests/fixtures/contracts/echo/b.json",
    "kit/tests/fixtures/more.toml",
    "kit/tests/sample_unit/unit.toml",
];

#[tokio::test]
async fn the_packs_have_the_suites_and_their_data_and_run_without_the_checkout() {
    for (unit, file, programs) in [
        (
            "kit",
            "kit/src/lib.rs",
            &["contracts", "harness", "small"][..],
        ),
        ("contracts", "contracts/demo/a.json", &["contracts"]),
    ] {
        let home = home().await;
        // The candidate's own recipe is no part of it.
        let own = plan("kit", "[[step]]\nname='mine'\nrun='true'\n");
        let mut files = vec![(file, Some("// changed\n"))];
        if unit == "kit" {
            files.push(("kit/tests.toml", Some(own.as_str())));
        }
        let head = home.change(&files);
        let ready = home.build("ready", unit, FIRST, &head).await;
        assert_eq!(ready["status"], "pass", "{ready}");
        let expected = DATA.iter().map(|path| (*path).to_owned());
        let programs = programs.iter().map(|p| format!("tests/{p}"));
        let mut expected: Vec<_> = expected.chain(programs.clone()).collect();
        expected.push("tests.toml".into());
        let mut expected: Vec<_> = expected
            .iter()
            .map(|p| format!("artifacts/pack/{p}"))
            .collect();
        expected.sort();
        assert_eq!(home.site.packed(&ready), expected);

        let fetched = fetch(&home, &ready).await;
        let pack = fetched.path().join("artifacts/pack");
        let plan = home.origin.join(format!("{PLANS}/{unit}/tests.toml"));
        assert_eq!(
            fs::read(pack.join("tests.toml")).unwrap(),
            fs::read(plan).unwrap()
        );
        // The builder ran none, and the pack is all that they need.
        let place = home.site.root.path().join(format!("{HOME}-place"));
        fs::rename(&place, place.with_extension("away")).unwrap();
        for program in programs {
            let program = program.strip_prefix("tests/").unwrap();
            assert_eq!(passes(&pack, program), program != "harness", "{program}");
        }
        fs::remove_file(pack.join("contracts/demo/a.json")).unwrap();
        assert!(!passes(&pack, "contracts"));
        fs::rename(place.with_extension("away"), &place).unwrap();

        // Ready on top of main answers its gate, and a new plan asks for new work.
        let gate = home.build("gate", unit, SECOND, &head).await;
        assert_eq!(gate["reused"]["from"], FIRST, "{gate}");
        let tests = format!("{PLANS}/{unit}/tests.toml");
        let text = fs::read_to_string(home.origin.join(&tests)).unwrap();
        home.land(&[(&tests, &(text + "time='5m'\n"))]);
        let again = home.build("ready", unit, THIRD, &head).await;
        assert_eq!(again["status"], "pass", "{again}");
        assert!(again["reused"].is_null(), "{again}");

        // At the task's end nobody can fetch it, and the record no longer lists it.
        let h = home.site.h.as_ref();
        home.site.worker.mark_gone(h, FIRST, false).await.unwrap();
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["removed"], true);
        let steps = row["steps"].as_array().unwrap();
        assert!(steps.iter().all(|s| s["artifacts"].is_null()), "{row}");
    }
}

#[tokio::test]
async fn a_pack_that_would_leave_out_a_suite_or_its_data_fails() {
    let home = home().await;
    let link = |home: &Home| {
        git(&home.origin, &["switch", "-qC", "topic", "main"]);
        let at = home.origin.join("contracts/demo/link.json");
        std::os::unix::fs::symlink("../../README.md", at).unwrap();
        let head = commit(&home.origin, "link");
        git(&home.origin, &["switch", "-q", "main"]);
        head
    };
    let linked = link(&home);
    for (id, unit, head, why) in [
        (
            FIRST,
            "kit",
            home.change(&[("kit/tests/more.rs", Some(FAILS))]),
            "no step of the reviewed tests.toml runs tests/more: land its step in \
             units/builder/plans first",
        ),
        (
            SECOND,
            "kit",
            home.change(&[("kit/tests/harness.rs", None)]),
            "the reviewed tests.toml runs tests/harness, which the build did not make",
        ),
        (
            THIRD,
            "kit",
            home.change(&[("kit/tests/sample_unit/unit.toml", None)]),
            "the tree has no kit/tests/sample_unit/unit.toml, which the tests read",
        ),
        (
            "20261218-163500-4c2a23",
            "contracts",
            linked,
            "contracts/demo/link.json is a link or a submodule, and the tests read it",
        ),
    ] {
        let row = home.build("ready", unit, id, &head).await;
        assert_eq!(row["status"], "fail", "{row}");
        let steps = row["steps"].as_array().unwrap();
        let pack = steps.iter().find(|s| s["name"] == "pack").unwrap();
        assert_eq!(pack["reason"], why);
        let root = &home.site.worker.lane.cfg.root;
        assert!(!root.join("artifacts").join(id).exists());
    }
}
