//! hgl-ai#4453: the rules of main judge a tree, and a fault of main is no fault of a change.
use super::target::{HOME, Home};
use super::*;
use crate::driver::known::Main;
use std::os::unix::fs::PermissionsExt as _;

const LIST: &str = "units/next/list.toml";
const PROGRAM: &str = "units/checks/src/rules.txt";

/// A program that finds the word `name` in each unit's `list.toml` but the `allowed` one. It
/// plays the areas of a change as the others do.
fn program(allowed: &str) -> String {
    let played = Path::new("tests/support/checks").canonicalize().unwrap();
    format!(
        r#"#!/bin/sh
if [ "$1" != literals ]; then exec '{}' "$@"; fi
root=. json=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --root) root=$2; shift ;;
    --json) json=1 ;;
  esac
  shift
done
cd "$root" || exit 1
found=$(grep -l name units/*/list.toml 2>/dev/null | grep -v '^{allowed}$')
list=$(printf '%s' "$found" | sed 's|.*|{{"rule":"literal","file":"&","message":"a name"}}|' | paste -sd, -)
if [ -n "$json" ]; then echo "{{\"findings\":[$list]}}"; else echo "$found"; fi
[ -z "$found" ] || exit 3
"#,
        played.display()
    )
}

fn install(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Not written in place: a program that a fork has open to write cannot be started.
    let new = path.with_extension("new");
    fs::write(&new, text).unwrap();
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(new, path).unwrap();
}

impl Home {
    /// With the rules of the last update installed, which know no exception.
    async fn with_old_rules() -> Self {
        let mut home = Self::new().await;
        let installed = home.site.root.path().canonicalize().unwrap().join("old");
        install(&installed, &program("-"));
        home.site.set_checks(installed).await;
        home
    }

    fn installed(&self) -> std::path::PathBuf {
        self.site.worker.lane.cfg.checks.clone()
    }

    /// The artifact build `id` of the unit `checks` as main has it now.
    async fn built_checks(&self, id: &str, allowed: &str) {
        let main = self.main();
        let args = ["log", "-1", "--format=%H", &main, "--", "units/checks"];
        let mut row = super::super::record(id, "pass");
        row["repo"] = HOME.into();
        row["unit"] = "checks".into();
        row["purpose"] = "artifact".into();
        row["head"] = main.clone().into();
        row["version"] = git(&self.origin, &args).into();
        self.site.h.doc_create(&key(id), row).await.unwrap();
        let artifacts = self.site.worker.lane.cfg.root.join("artifacts");
        let packed = artifacts.join(id).join("pack/bin/hgl-ai-checks");
        install(&packed, &program(allowed));
    }

    /// The events that tell a fault of main, each as its contract has it.
    async fn told(&self) -> Vec<Message> {
        let site = &self.site;
        site.worker.send_faults(site.h.as_ref()).await.unwrap();
        self.sent()
    }

    fn sent(&self) -> Vec<Message> {
        let mut contracts = Contracts::built().unwrap();
        let stored = self.memory.stored();
        let told = stored.iter().filter(|s| s.subject == "evt.builder.fault");
        told.map(|s| {
            let event = s.decode().unwrap();
            let errors = contracts.check("evt.builder.fault.v1", &event.to_json());
            assert!(errors.is_empty(), "{errors:?} {:?}", event.body);
            let about = About {
                repo: Some(HOME.into()),
                ..Default::default()
            };
            assert_eq!(event.env.about, Some(about));
            event
        })
        .collect()
    }

    async fn rows(&self, purpose: &str, id: &str, head: &str) -> (Value, Value) {
        let built = self.build(purpose, "demo", id, head).await;
        let steps = built["steps"].as_array().unwrap();
        let step = steps.iter().find(|s| s["name"] == "checks-literals");
        (built.clone(), step.cloned().unwrap_or_default())
    }
}

fn id(n: usize) -> String {
    format!("20261218-16350{n}-4c2a30")
}

/// The case of the issue: main gains a rule and then a file that needs it.
#[tokio::test]
async fn a_landed_rule_judges_the_next_build_with_an_old_program_installed() {
    let home = Home::with_old_rules().await;
    home.land(&[(PROGRAM, "allows the list\n")]);
    home.built_checks(&id(0), LIST).await;
    home.land(&[(LIST, "name\n")]);
    for (n, purpose) in [(1, "ready"), (2, "gate")] {
        // The gate has a head of its own, so that it runs too.
        let head = home.change(&[("units/demo/src/lib.rs", Some(purpose))]);
        let (built, step) = home.rows(purpose, &id(n), &head).await;
        assert_eq!(built["status"], "pass", "{built}");
        assert_eq!(built["reused"], Value::Null);
        // It is the rule that passes it, and no excuse.
        assert_eq!((&step["exit"], &step["reason"]), (&json!(0), &Value::Null));
    }
}

/// Later rules than those of its own main do not judge a tree.
#[tokio::test]
async fn a_program_that_main_does_not_hold_judges_nothing() {
    let home = Home::with_old_rules().await;
    home.land(&[(PROGRAM, "first\n")]);
    home.built_checks(&id(0), "-").await;
    let before = home.main();
    let head = home.change(&[("units/demo/list.toml", Some("name\n"))]);
    home.land(&[(PROGRAM, "second\n")]);
    home.built_checks(&id(1), "units/demo/list.toml").await;
    let landed = home
        .site
        .worker
        .landed_checks(&records(home.site.h.as_ref()).await.unwrap());
    assert_eq!(landed.len(), 2);
    let row = |main: &str| {
        let mut asked = home.asked("gate", "demo", FIRST, &head);
        asked["request"]["body"]["base"] = main.into();
        let worker = &home.site.worker;
        let row = worker.initial(home.site.h.as_ref(), FIRST, asked);
        if main == before {
            let at = format!("{LINUX}={HOME}=12");
            home.site.give(&home.origin, HOME, &at, &head);
        }
        let job = worker.lane.prepare(&row, &landed, &Default::default());
        assert!(worker.lane.free_owned(FIRST).unwrap());
        job.unwrap()
    };
    let (new, old) = (row(&home.main()), row(&before));
    let judge = |job: &crate::lane::Prepared| job.opts.main.as_ref().unwrap().judge.clone();
    assert!(judge(&new).ends_with(&id(1)), "{}", judge(&new));
    assert!(judge(&old).ends_with(&id(0)), "{}", judge(&old));
}

/// Without a program of its main the installed one judges. What it finds in main is said and
/// holds nobody up, and what it finds in the change fails the build.
#[tokio::test]
async fn a_fault_of_main_is_said_and_only_one_of_the_change_fails_it() {
    let home = Home::with_old_rules().await;
    home.land(&[(LIST, "name\n")]);
    let own = "units/demo/list.toml";
    let file = "units/demo/src/lib.rs";
    for (n, purpose, files, status) in [
        (0, "ready", &[(file, Some("a"))][..], "pass"),
        (1, "gate", &[(file, Some("b"))], "pass"),
        (2, "ready", &[(own, Some("name\n"))], "fail"),
        (3, "gate", &[(own, Some("name\n"))], "fail"),
    ] {
        let head = home.change(files);
        let (built, step) = home.rows(purpose, &id(n), &head).await;
        assert_eq!(built["status"], status, "{built}");
        assert_eq!(step["status"], status, "{step}");
        let why = step["reason"].as_str().unwrap_or_default();
        assert_eq!(
            why.contains("not of this change"),
            status == "pass",
            "{why}"
        );
        assert_eq!(why.contains(LIST), status == "pass", "{why}");
    }
    // A change of the file itself is of the change, also where main has the same finding.
    let mut main = Main {
        commit: "c".into(),
        now: "n".into(),
        ..Default::default()
    };
    let found = |line: u32| json!({"rule":"literal","file":LIST,"line":line,"message":"a name"});
    let at = |name: &str, line| format!("at {name}\n{}\n", json!({"findings":[found(line)]}));
    let log = at("tree", 1) + &at("c", 1);
    let (_, excused) = main.excuse(&log).unwrap();
    assert_eq!(excused, [found(1)]);
    // What is told is of the newest main, where the line can be another.
    assert_eq!(main.still(&excused, &at("n", 7)), [found(7)]);
    assert_eq!(main.still(&excused, &log), Vec::<Value>::new());
    assert_eq!(main.excuse(&(at("tree", 1) + &at("n", 1))), None);
    main.changed.insert(LIST.into());
    assert_eq!(main.excuse(&log), None);
}

/// The second effect: a failure is not given again once other rules judge.
#[tokio::test]
async fn a_result_is_reused_only_under_the_program_that_gave_it() {
    let home = Home::with_old_rules().await;
    let own = "units/demo/list.toml";
    let head = home.change(&[(own, Some("name\n"))]);
    let (first, _) = home.rows("ready", &id(0), &head).await;
    assert_eq!(first["status"], "fail", "{first}");
    let (again, _) = home.rows("ready", &id(1), &head).await;
    assert_eq!(again["reused"]["from"], id(0).as_str(), "{again}");
    // An update keeps the path.
    install(&home.installed(), &program(own));
    let (updated, _) = home.rows("ready", &id(2), &head).await;
    assert_eq!(updated["status"], "pass", "{updated}");
    assert_eq!(updated["reused"], Value::Null);
    // It answers its gate, until other rules are there.
    let (gate, _) = home.rows("gate", &id(3), &head).await;
    assert_eq!(gate["reused"]["from"], id(2).as_str(), "{gate}");
    install(&home.installed(), &program("-"));
    let (gate, _) = home.rows("gate", &id(4), &head).await;
    assert_eq!(gate["status"], "fail", "{gate}");
}

/// What the literals step of a build met, for its record.
fn met(home: &Home, findings: &[Value]) -> fault::Met {
    fault::Met {
        step: "checks-literals".into(),
        main: home.main(),
        judge: "x".into(),
        program: None,
        findings: findings.to_vec(),
        total: findings.len(),
    }
}

/// One event for a fault, whichever builds and builders meet it.
#[tokio::test]
async fn a_fault_of_main_is_told_once() {
    let home = Home::with_old_rules().await;
    let first = home.land(&[(LIST, "name\n")]);
    let file = "units/demo/src/lib.rs";
    for (n, purpose) in [(0, "ready"), (1, "gate")] {
        let head = home.change(&[(file, Some(purpose))]);
        let (built, _) = home.rows(purpose, &id(n), &head).await;
        assert_eq!(built["status"], "pass", "{built}");
        assert_eq!(built["reused"], Value::Null);
    }
    let finding = |file: &str| json!({"rule":"literal","file":file,"message":"a name"});
    let [told] = &home.told().await[..] else {
        panic!("{:?}", home.told().await);
    };
    let text = format!(
        "checks-literals finds 1 fault in main, in {LIST}, by the installed checks. \
         No change is held up by it. Check whether main or the rule is wrong"
    );
    assert_eq!(
        told.body,
        json!({"step":"checks-literals","main":first,"build":id(0),
            "findings":[finding(LIST)],"total":1,"text":text})
    );

    // The log that it points to can be asked for.
    let dir = home.site.worker.lane.log_dir(&id(0)).unwrap();
    let read = |step| crate::log::saved_redacted(&dir, &id(0), LINUX, Some(step), None);
    let log = String::from_utf8(read("checks-literals@main").unwrap()).unwrap();
    assert!(log.contains(&format!("at {first}\n")), "{log}");
    assert!(log.contains(LIST), "{log}");
    assert!(read("other@main").is_err());

    // The next fault of the same check is one of its own, also under another program.
    let other = "units/other/list.toml";
    home.land(&[(PROGRAM, "new\n"), (other, "name\n")]);
    home.built_checks(&id(9), "-").await;
    let head = home.change(&[(file, Some("c"))]);
    home.rows("ready", &id(2), &head).await;
    let told = home.told().await;
    assert_eq!(told.len(), 2);
    assert_eq!(told[1].body["findings"], json!([finding(other)]));
    assert_eq!(told[1].body["program"]["build"], id(9));

    // Another builder meets both. Its send tells nothing new.
    let peer = Site::new(&home.memory, MAC).await;
    let fault = met(&home, &[finding(LIST), finding(other)]);
    let build = id(3);
    let tell = || {
        peer.worker
            .keep_fault(peer.h.as_ref(), HOME, &build, &fault)
    };
    tell().await.unwrap();
    assert_eq!(home.told().await.len(), 2);
    // One that no build met for `waits.fault_known` is new again.
    peer.worker.lane.cfg.waits.set(crate::waits::Waits {
        fault_known: std::time::Duration::ZERO,
        ..Default::default()
    });
    tell().await.unwrap();
    assert_eq!(home.told().await[2].body["total"], 2);
}

/// A change can start from an older main than the present one.
#[tokio::test]
async fn a_fault_that_main_has_repaired_is_not_told() {
    let home = Home::with_old_rules().await;
    let other = "units/other/list.toml";
    home.land(&[(LIST, "name\n")]);
    let early = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    home.land(&[(other, "name\n")]);
    let late = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    let now = home.land(&[(LIST, "repaired\n")]);
    let (built, step) = home.rows("ready", &id(0), &early).await;
    assert_eq!(built["status"], "pass", "{built}");
    assert!(step["reason"].as_str().unwrap().contains(LIST), "{step}");
    assert!(home.told().await.is_empty());
    home.rows("ready", &id(1), &late).await;
    let [told] = &home.told().await[..] else {
        panic!("{:?}", home.told().await);
    };
    assert_eq!(told.body["main"], now);
    assert_eq!(told.body["findings"][0]["file"], other);
    assert_eq!(told.body["total"], 1);
}

/// The review of #4676: the hub takes no event while it takes documents. That holds up no
/// build, no result and no start, and each event comes in the end.
#[tokio::test]
async fn an_alert_that_the_hub_does_not_take_holds_up_nothing() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (&home.site.h, &home.site.worker);
    assert_eq!(worker.slots.available_permits(), 1);
    home.land(&[(LIST, "name\n")]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    // The sender tries again only as the scripted clock goes on: one cut is an outage.
    home.memory.cut("evt.builder.fault", 0);
    let started = worker.start(h.clone()).await.unwrap();
    let held = worker.slots.clone().acquire_owned().await.unwrap();
    for (n, purpose) in [(0, "ready"), (1, "iterate")] {
        let mut asked = home.asked(purpose, "demo", &id(n), &head);
        // So that the second runs too, and takes no result of the first.
        asked["request"]["body"]["cold"] = (n == 1).into();
        let row = worker.initial(h.as_ref(), &id(n), asked);
        worker.submit(h.clone(), row).await.unwrap();
    }
    drop(held);
    worker.drained().await;
    let ended = async || {
        for n in [0, 1] {
            let row = get(h.as_ref(), &id(n)).await.unwrap().value;
            assert_eq!(row["status"], "pass", "{row}");
            assert_eq!(row["published"], true, "{row}");
            assert_eq!(row["reused"], Value::Null, "{row}");
        }
    };
    ended().await;
    started.abort();
    assert!(started.await.unwrap_err().is_cancelled());
    assert!(home.sent().is_empty());

    home.memory.cut("evt.builder.fault", 0);
    let started = worker.start(h.clone()).await.unwrap();
    ended().await;
    assert!(home.sent().is_empty());
    // A fault that a build meets meanwhile waits with it.
    let fault = met(
        &home,
        &[json!({"rule":"literal","file":"b","line":3,"message":"a name"})],
    );
    let build = id(2);
    let keep = worker.keep_fault(h.as_ref(), HOME, &build, &fault);
    keep.await.unwrap();
    assert!(home.sent().is_empty());
    let sent = home.memory.until(|_| home.sent().len() == 2);
    full_hub::with_time(&home.clock, sent).await;
    let ids: Vec<_> = home.sent().iter().map(|m| m.env.id.clone()).collect();
    let of = |n| ["fault", &id(n), "checks-literals"].join("-");
    assert_eq!(ids[1], of(2));
    assert!([of(0), of(1)].contains(&ids[0]), "{ids:?}");
    // Nothing is left to send.
    assert_eq!(home.told().await.len(), 2);
    started.abort();
}

/// The second review of #4676: a write that the hub does not take, a restart, and no other
/// build that meets the fault. The result has it.
#[tokio::test]
async fn an_alert_is_saved_with_the_result() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (&home.site.h, &home.site.worker);
    home.land(&[(LIST, "name\n")]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    let saved = async || get(h.as_ref(), &id(0)).await.unwrap().value;
    home.memory
        .cut(&format!("doc.builder.fault.{HOME}.checks-literals"), 0);
    let started = worker.start(h.clone()).await.unwrap();
    let (built, _) = home.rows("ready", &id(0), &head).await;
    assert_eq!(built["status"], "pass", "{built}");
    assert_eq!(built["published"], true);
    started.abort();
    assert!(started.await.unwrap_err().is_cancelled());
    assert!(home.sent().is_empty());
    assert_eq!(saved().await["faults"][0]["total"], 1);
    // It is the builder's own: nobody reads it in the result.
    let stored = home.memory.stored();
    let mut results = stored.iter().filter(|s| s.subject == "evt.builder.built");
    let result = results.next().unwrap().decode().unwrap();
    assert_eq!(result.body["id"], id(0));
    assert!(result.body["faults"].is_null());

    // A new process knows only what the hub has.
    worker.met.lock().unwrap().clear();
    let started = worker.start(h.clone()).await.unwrap();
    let sent = home.memory.until(|_| !home.sent().is_empty());
    full_hub::with_time(&home.clock, sent).await;
    started.abort();
    assert_eq!(
        home.sent()[0].env.id,
        format!("fault-{}-checks-literals", id(0))
    );
    assert!(saved().await["faults"].is_null());
    assert_eq!(home.told().await.len(), 1);
}
