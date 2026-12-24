//! hgl-ai#4453: the rules of main judge a tree, and a fault of main is no fault of a change.
use super::target::{HOME, Home};
use super::*;
use crate::driver::known::{Fault, Main};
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
    fn told(&self) -> Vec<Message> {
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
    let log = at("tree", 1) + &at("c", 1) + &at("n", 7);
    // What is told is of the present main, where the line can be another.
    assert_eq!(main.excuse(&log).unwrap().1, [found(7)]);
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
    let [told] = &home.told()[..] else {
        panic!("{:?}", home.told());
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
    let told = home.told();
    assert_eq!(told.len(), 2);
    assert_eq!(told[1].body["findings"], json!([finding(other)]));
    assert_eq!(told[1].body["program"]["build"], id(9));

    // Another builder meets both. Its send tells nothing new.
    let peer = Site::new(&home.memory, MAC).await;
    let row = json!({"id":id(3),"repo":HOME});
    let fault = Fault {
        step: "checks-literals".into(),
        findings: vec![finding(LIST), finding(other)],
    };
    let main = Main {
        now: home.main(),
        judge: "x".into(),
        ..Default::default()
    };
    let tell = || peer.worker.tell(peer.h.as_ref(), &row, &main, &fault);
    tell().await.unwrap();
    assert_eq!(home.told().len(), 2);
    // One that no build met for `waits.fault_known` is new again.
    peer.worker.lane.cfg.waits.set(crate::waits::Waits {
        fault_known: std::time::Duration::ZERO,
        ..Default::default()
    });
    tell().await.unwrap();
    assert_eq!(home.told()[2].body["total"], 2);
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
    assert!(home.told().is_empty());
    home.rows("ready", &id(1), &late).await;
    let [told] = &home.told()[..] else {
        panic!("{:?}", home.told());
    };
    assert_eq!(told.body["main"], now);
    assert_eq!(told.body["findings"][0]["file"], other);
    assert_eq!(told.body["total"], 1);
}

/// The hub has the fault before its event, so a stop between the two loses none.
#[tokio::test]
async fn a_start_sends_the_event_that_a_former_one_left() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (home.site.h.as_ref(), &home.site.worker);
    let row = json!({"id":id(0),"repo":HOME});
    let fault = Fault {
        step: "checks-units".into(),
        findings: vec![json!({"rule":"recipe","file":LIST,"line":3,"message":"no step"})],
    };
    let main = Main {
        now: home.main(),
        judge: "x".into(),
        ..Default::default()
    };
    home.memory.cut("evt.builder.fault", 0);
    let cut = worker.tell(h, &row, &main, &fault).await.unwrap_err();
    assert!(is_away(&cut), "{cut:#}");
    assert!(home.told().is_empty());
    worker.resume_faults(h).await.unwrap();
    let told = home.told();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].env.id, format!("fault-{}-checks-units", id(0)));
    worker.resume_faults(h).await.unwrap();
    worker.tell(h, &row, &main, &fault).await.unwrap();
    let sent = home.memory.sent_calls();
    let sent = sent.iter().filter(|(kind, _)| kind == "evt.builder.fault");
    assert_eq!(sent.count(), 1);
}
