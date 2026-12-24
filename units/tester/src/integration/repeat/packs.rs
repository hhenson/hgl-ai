//! Whole release runs of packs laid out as those of the kit, the contracts and a unit
//! (hgl-ai#2694). The programs are portable fixtures: they read the packed data and need
//! neither a checkout nor a compiler.
use super::*;

const TESTS: &str = "artifacts/pack/tests.toml";
const UNIT: &str = "artifacts/pack/tests/unit";
const CONTRACTS: &str = "artifacts/pack/tests/contracts";
const EXAMPLE: &str = "artifacts/pack/contracts/demo.json";

/// Once `PATH` leads nowhere, only what the shell itself has is left.
const PROGRAM: &str = r#"#!/bin/sh
set -eu
PATH=/nonexistent
for tool in cargo rustc cc git; do
    if command -v "$tool" >/dev/null; then exit 1; fi
done
for left in .git Cargo.toml src; do
    if test -e "$1/$left"; then exit 1; fi
done
test "$HGL_AI_BUILD_ID" = 20261219-090500-ab12cd
read -r example <"$1/contracts/demo.json"
if test "$example" = '{"id":"demo"}'; then
    echo 'test the_example_is_valid ... ok'
else
    echo 'test the_example_is_valid ... FAILED'
    exit 101
fi
"#;

fn recipe(unit: &str) -> String {
    format!(
        "repo='demo'\nunit='{unit}'\n\
        [[step]]\nname='unit'\ncwd='tests'\nrun='./unit ..'\nparser='cargo'\n\
        [[step]]\nname='contracts'\nrun='tests/contracts .'\nparser='cargo'\n"
    )
}

fn files(unit: &str) -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        (TESTS.into(), recipe(unit).into_bytes()),
        (UNIT.into(), PROGRAM.into()),
        (CONTRACTS.into(), PROGRAM.into()),
        (EXAMPLE.into(), b"{\"id\":\"demo\"}\n".to_vec()),
    ])
}

/// Deliver the gate build of `unit`, whose record lists `listed` and whose builder has
/// `files`, and wait for the end of its run.
async fn run(unit: &str, listed: Vec<String>, files: BTreeMap<String, Vec<u8>>) -> Player {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let mut built = fixture(&p, "evt.builder.built.v1", "gate-task.json");
    let b = &mut built["body"];
    b["unit"] = unit.into();
    b["platform"] = std::env::consts::OS.into();
    b["arch"] = std::env::consts::ARCH.into();
    b["steps"] = json!([{"name":"pack","status":"pass","artifacts":listed}]);
    let name = format!("doc.builder.build.{}", b["id"].as_str().unwrap());
    let doc = build_doc(&p, &built);
    p.connect("builder").doc_create(&name, doc).await.unwrap();
    let server = builder(&p, files).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    // Given twice, as after a lost acknowledgement: one run, and one result.
    for _ in 0..2 {
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
    }
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    p
}

#[tokio::test]
async fn a_pack_of_each_area_gets_its_whole_verdict_without_a_checkout_or_compiler() {
    for unit in ["kit", "contracts", "builder"] {
        let files = files(unit);
        let p = run(unit, files.keys().cloned().collect(), files).await;
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
        let verdict = &verdicts[0].body;
        assert_eq!(verdict["word"], "pass", "{verdict}");
        for (k, v) in [
            ("unit", unit),
            ("repo", "demo"),
            ("purpose", "gate"),
            ("kind", "release"),
            ("build", "20261219-090500-ab12cd"),
            ("platform", std::env::consts::OS),
            ("arch", std::env::consts::ARCH),
        ] {
            assert_eq!(verdict[k], v, "{k}");
        }
        assert_eq!(verdict["full"], true);
        let steps = verdict["steps"].as_array().unwrap();
        let steps: Vec<_> = steps.iter().map(|s| (&s["name"], &s["status"])).collect();
        let pass = json!("pass");
        let (one, two) = (json!("unit"), json!("contracts"));
        assert_eq!(steps, [(&one, &pass), (&two, &pass)]);
        assert_eq!(verdict["tests"]["passed"], 2);
        assert_eq!(verdict["tests"]["failed"], 0);
        // The counts were told while it ran.
        let progress = events(&p, "evt.tester.progress");
        let last = &progress.last().unwrap().body["fields"];
        assert_eq!(
            (&last[0]["value"], &last[2]["value"]),
            (&json!(2), &json!(0))
        );
        // Nobody asked for a gate, so nobody gets a note.
        assert!(events(&p, "note.test").is_empty());
    }
}

/// Each of these packs lacks something of the release or holds an invalid example.
#[tokio::test]
async fn an_invalid_or_incomplete_pack_never_passes() {
    // What is wrong, the change to the pack, and whether the builder still lists the file.
    let cases: [(&str, &str, Option<Vec<u8>>, bool); 7] = [
        ("fail", EXAMPLE, Some(b"{\"id\":7}\n".to_vec()), true),
        ("fail", EXAMPLE, None, false),
        ("fail", CONTRACTS, None, false),
        // The builder lists the file and does not have it.
        ("artifact unavailable", CONTRACTS, None, true),
        ("unusable packed tests.toml", TESTS, None, false),
        (
            "test recipe belongs to another unit",
            TESTS,
            Some(recipe("contracts").into_bytes()),
            true,
        ),
        (
            "no matching test plan",
            TESTS,
            Some(
                b"repo='demo'\nunit='kit'\n[[step]]\nname='unit'\nrun='tests/unit'\n\
                platforms=['windows']\n"
                    .to_vec(),
            ),
            true,
        ),
    ];
    for (want, path, content, listed) in cases {
        let mut files = files("kit");
        let mut names: Vec<String> = files.keys().cloned().collect();
        match content {
            Some(content) => drop(files.insert(path.into(), content)),
            None => drop(files.remove(path)),
        }
        if !listed {
            names.retain(|name| name != path);
        }
        let p = run("kit", names, files).await;
        let verdicts = events(&p, "evt.tester.verdict");
        let ended = events(&p, "evt.tester.not_run");
        if want == "fail" {
            assert_eq!(verdicts.len(), 1, "{path}: {ended:?}");
            assert_eq!(verdicts[0].body["word"], "fail", "{path}");
            assert!(ended.is_empty(), "{path}");
        } else {
            assert!(verdicts.is_empty(), "{path}: {want}");
            assert_eq!(ended.len(), 1, "{path}: {want}");
            let reason = ended[0].body["reason"].as_str().unwrap();
            assert!(reason.contains(want), "{reason}");
        }
    }
}
