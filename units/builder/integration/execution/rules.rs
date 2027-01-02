//! hgl-ai#4453: the rules of main judge a tree, and a fault of main is no fault of a change.
use super::target::{HOME, Home};
use super::*;
use crate::driver::known::Main;
use crate::program::executable;
use sha2::{Digest as _, Sha256};

const LIST: &str = "units/next/list.toml";
const PROGRAM: &str = "units/checks/src/rules.txt";

/// A program that finds each line with `name` in each unit's `list.toml` but the `allowed`
/// one, and says it. It plays the areas of a change as the others do.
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
form='{{"rule":"literal","file":"\1","line":\2,"message":"a \3"}}'
list=$([ -z "$found" ] || grep -Hn name $found | sed "s|^\([^:]*\):\([0-9]*\):\(.*\)|$form|" | paste -sd, -)
if [ -n "$json" ]; then echo "{{\"findings\":[$list]}}"; else echo "$found"; fi
[ -z "$found" ] || exit 3
"#,
        played.display()
    )
}

fn install(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Not written in place: a start meets the old program or the whole new one.
    let new = path.with_extension("new");
    executable(&new, text);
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

/// A landed program that judges nothing would hold up its own repair too. The operator sets
/// that version aside, and the one before it judges.
#[tokio::test]
async fn the_operator_can_go_past_a_landed_program_that_cannot_judge() {
    let mut home = Home::with_old_rules().await;
    let own = "units/demo/list.toml";
    home.land(&[(PROGRAM, "allows the list\n")]);
    home.built_checks(&id(0), own).await;
    let version = home.land(&[(PROGRAM, "broken\n")]);
    home.built_checks(&id(1), "-").await;
    let artifacts = home.site.worker.lane.cfg.root.join("artifacts");
    let packed = artifacts.join(id(1)).join("pack/bin/hgl-ai-checks");
    install(&packed, "#!/bin/sh\nexit 1\n");
    let head = home.change(&[(own, Some("name\n"))]);
    let built = home.build("ready", "demo", &id(2), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    let why = built["reason"].as_str().unwrap();
    assert!(
        why.contains(&format!("(by checks {version:.12} of")),
        "{why}"
    );

    let mut cfg = home.site.worker.lane.cfg.clone();
    cfg.checks_skip = vec!["short".into()];
    assert!(Lane::for_shell(cfg.clone()).await.is_err());
    cfg.checks_skip = vec![version[..12].into()];
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = home.site.worker.lane.exec.clone();
    lane.arch = home.site.worker.lane.arch.clone();
    home.site.worker = Worker::new(lane);
    let (built, step) = home.rows("ready", &id(3), &head).await;
    assert_eq!(built["status"], "pass", "{built}");
    assert_eq!((&step["exit"], &step["reason"]), (&json!(0), &Value::Null));
}

/// hgl-ai#8350: this host has no program of the rules that main has. What the older one
/// finds is no fault of the change, and once the newer one is here it is.
#[tokio::test]
async fn an_outdated_program_gives_no_verdict_on_a_change() {
    let home = Home::with_old_rules().await;
    let own = "units/demo/list.toml";
    let older = home.land(&[(PROGRAM, "first\n")]);
    let head = home.change(&[(own, Some("name\n"))]);
    let log = |n| {
        let dir = home.site.worker.lane.log_dir(&id(n)).unwrap();
        fs::read_to_string(dir.join("checks-literals.log")).unwrap()
    };
    let (built, step) = home.rows("ready", &id(0), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    assert_eq!(step["status"], "not-run", "{step}");
    // No fault of the request, so it is asked for again.
    assert_eq!(built["not_run_cause"], Value::Null, "{built}");
    let why = built["reason"].as_str().unwrap();
    assert!(
        why.contains("the installed checks") && why.contains(&older[..12]),
        "{why}"
    );
    assert!(
        log(0).contains("judged by the installed checks 1, sha256 ")
            && log(0).contains(", not known"),
        "{}",
        log(0)
    );

    home.built_checks(&id(1), "-").await;
    let (built, step) = home.rows("ready", &id(2), &head).await;
    assert_eq!(
        (&built["status"], &step["status"]),
        (&json!("fail"), &json!("fail"))
    );
    let named = format!("judged by checks {older:.12} of build {}\n", id(1));
    assert!(log(2).ends_with(&named), "{}", log(2));

    // Main moves on, and that artifact is the older one now.
    let newest = home.land(&[(PROGRAM, "second\n")]);
    let head = home.change(&[(own, Some("name too\n"))]);
    let (built, _) = home.rows("ready", &id(3), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    let why = built["reason"].as_str().unwrap();
    assert!(
        why.contains(&older[..12]) && why.contains(&newest[..12]),
        "{why}"
    );
    // An installed program that says it is of main goes before it.
    let text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then echo '{{\"unit\":\"checks\",\"version\":\"1 ({newest:.12})\",\"checks\":[]}}'; exit; fi\n{}",
        program("-")
    );
    install(&home.installed(), &text);
    let (built, _) = home.rows("ready", &id(4), &head).await;
    assert_eq!(built["status"], "fail", "{built}");
    let named = format!("judged by the installed checks 1 ({newest:.12}), sha256 ");
    assert!(
        log(4).contains(&named) && !log(4).contains("not known"),
        "{}",
        log(4)
    );
}

/// A landing of the kit refreshes the unit's lock and builds no artifact of it.
#[tokio::test]
async fn a_kit_landing_does_not_outdate_the_program() {
    let home = Home::with_old_rules().await;
    home.land(&[(PROGRAM, "first\n"), ("units/checks/Cargo.lock", "a\n")]);
    home.built_checks(&id(0), "-").await;
    home.land(&[
        ("units/checks/Cargo.lock", "b\n"),
        ("kit/Cargo.lock", "b\n"),
    ]);
    let head = home.change(&[("units/demo/list.toml", Some("name\n"))]);
    let (built, _) = home.rows("ready", &id(1), &head).await;
    assert_eq!(built["status"], "fail", "{built}");
}

/// The refusal before the steps too: an outdated one is asked for again, and that of the
/// program of main goes to the author.
#[tokio::test]
async fn an_outdated_refusal_of_the_target_is_no_invalid_request() {
    let home = Home::with_old_rules().await;
    let version = home.land(&[(PROGRAM, "first\n")]);
    let both = ["demo", "next"].map(|unit| format!("units/{unit}/src/lib.rs"));
    let head = home.change(&[(&both[0], Some("b")), (&both[1], Some("b"))]);
    let built = home.build("ready", "demo", &id(0), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    assert_eq!(built["not_run_cause"], Value::Null, "{built}");
    let why = built["reason"].as_str().unwrap();
    for part in [
        "the installed checks 1, sha256 ",
        &version[..12],
        "two areas",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    home.built_checks(&id(1), "-").await;
    let built = home.build("ready", "demo", &id(2), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    assert_eq!(built["not_run_cause"], "invalid-request", "{built}");
}

/// The review of #8382: health did not answer while an older program passed a Ready build.
/// That pass does not answer the gate once the installed program says that it is of main.
#[tokio::test]
async fn a_pass_is_reused_only_while_the_installed_program_says_the_same() {
    let home = Home::with_old_rules().await;
    let own = "units/demo/list.toml";
    home.land(&[(PROGRAM, "first\n")]);
    home.built_checks(&id(0), own).await;
    let newest = home.land(&[(PROGRAM, "second\n")]);
    let health = home.installed().with_extension("health");
    let text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then cat '{}'; exit; fi\n{}",
        health.display(),
        program("-")
    );
    install(&home.installed(), &text);
    let head = home.change(&[(own, Some("name\n"))]);
    let (ready, _) = home.rows("ready", &id(1), &head).await;
    assert_eq!(ready["status"], "pass", "{ready}");
    let (gate, _) = home.rows("gate", &id(2), &head).await;
    assert_eq!(gate["reused"]["from"], id(1).as_str(), "{gate}");
    let says = json!({"unit":"checks","version":format!("1 ({newest:.12})"),"checks":[]});
    fs::write(&health, says.to_string()).unwrap();
    let (gate, _) = home.rows("gate", &id(3), &head).await;
    assert_eq!(gate["reused"], Value::Null, "{gate}");
    assert_eq!(gate["status"], "fail", "{gate}");
}

/// hgl-ai#8601: a program names its version also where a check of its health fails. This host
/// and one over SSH then choose the same one over an older landed artifact.
#[tokio::test]
async fn a_failed_health_reply_chooses_the_same_program_here_and_over_ssh() {
    let mut home = Home::with_old_rules().await;
    home.land(&[(PROGRAM, "first\n")]);
    home.built_checks(&id(0), "-").await;
    let newest = home.land(&[(PROGRAM, "second\n")]);
    let landed = home
        .site
        .worker
        .landed_checks(records(home.site.h.as_ref()).await.unwrap().iter());
    assert_eq!(landed.len(), 1);
    let head = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    // Without a version in health, the older landed candidate wins.
    let job = home
        .prepare_with("ready", "demo", &head, &landed, |_| {})
        .unwrap();
    let main = job.opts.main.as_ref().unwrap();
    assert_eq!(main.program.as_ref(), Some(&landed[0]));
    assert_eq!(main.outdated.as_deref(), Some(newest.as_str()));
    let says = json!({"unit":"checks","version":format!("1 ({newest:.12})"),
        "checks":[{"name":"store","level":"fail","text":"away"}]});
    let text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then echo '{says}'; exit 1; fi\n{}",
        program("-")
    );
    install(&home.installed(), &text);
    let judged = |home: &Home| {
        let job = home
            .prepare_with("ready", "demo", &head, &landed, |_| {})
            .unwrap();
        let main = job.opts.main.as_ref().unwrap();
        assert_eq!(main.program, None, "{}", main.judge);
        assert_eq!(main.outdated, None, "{}", main.judge);
        main.judge.clone()
    };
    let here = judged(&home);
    let named = format!("the installed checks 1 ({newest:.12}), sha256 ");
    assert!(here.starts_with(&named), "{here}");
    home.over_ssh().await;
    assert_eq!(judged(&home), here);
}

/// hgl-ai#8601: digest, health and execution come from one snapshot of the installed program.
/// An update during health and a rollback after never mix executables, and a missing program
/// fails preparation with a host error instead of `invalid-request`.
#[tokio::test]
async fn an_update_during_health_or_a_missing_program_keeps_verdicts_tied_to_its_snapshot() {
    let mut home = Home::with_old_rules().await;
    let own = "units/demo/list.toml";
    let old = home.land(&[(PROGRAM, "first\n")]);
    let newest = home.land(&[(PROGRAM, "second\n")]);
    let installed = home.installed();
    let current = installed.with_extension("current");
    let outdated = installed.with_extension("outdated");
    let says_old = json!({"unit":"checks","version":format!("1 ({old:.12})"),"checks":[]});
    let says_new = json!({"unit":"checks","version":format!("1 ({newest:.12})"),"checks":[]});
    let current_text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then echo '{says_new}'; exit 0; fi\n{}",
        program(own)
    );
    let outdated_text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then echo '{says_old}'; exit 0; fi\n{}",
        program("-")
    );
    let swap_tmp = installed.with_extension("swap");
    let swap_text = format!(
        "#!/bin/sh\nif [ \"$1\" = health ]; then cp -f '{}' '{}' && mv -f '{}' '{}'; echo '{says_old}'; exit 0; fi\n{}",
        current.display(),
        swap_tmp.display(),
        swap_tmp.display(),
        installed.display(),
        program("-")
    );
    install(&current, &current_text);
    install(&outdated, &outdated_text);
    let head = home.change(&[(own, Some("name\n"))]);

    // Missing installed program fails with a host error (not invalid-request).
    fs::remove_file(&installed).unwrap();
    let built = home.build("ready", "demo", &id(0), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    assert_eq!(built["not_run_cause"], Value::Null, "{built}");
    let built = home.build("gate", "demo", &id(4), &head).await;
    assert_eq!(built["status"], "not-run", "{built}");
    assert_eq!(built["not_run_cause"], Value::Null, "{built}");

    // Outdated swaps live path to current during health: Ready 1 still runs its outdated
    // snapshot (not-run on exit 3), Ready 2 runs current (pass), and after rollback to
    // outdated, the gate does not reuse Ready 2 and ends not-run (not fail).
    install(&installed, &swap_text);
    let swap_sha = hex::encode(Sha256::digest(fs::read(&installed).unwrap()));
    let (first, step) = home.rows("ready", &id(1), &head).await;
    assert_eq!(first["status"], "not-run", "{first}");
    assert_eq!(step["status"], "not-run", "{step}");
    let why = step["reason"].as_str().unwrap();
    assert!(why.contains(&swap_sha[..12]), "{why}");
    assert!(why.contains(&newest[..12]), "{why}");

    let (second, _) = home.rows("ready", &id(2), &head).await;
    assert_eq!(second["status"], "pass", "{second}");

    install(&installed, &outdated_text);
    let (gate, step) = home.rows("gate", &id(3), &head).await;
    assert_eq!(gate["reused"], Value::Null, "{gate}");
    assert_eq!(gate["status"], "not-run", "{gate}");
    assert_eq!(step["status"], "not-run", "{step}");

    // Over SSH too: an update during health keeps the snapshot's version and digest, and a
    // missing source fails with a host error (not WrongTarget).
    home.over_ssh().await;
    install(&installed, &swap_text);
    let job = home.prepare("ready", "demo", &head).unwrap();
    let main = job.opts.main.as_ref().unwrap();
    assert_eq!(main.outdated.as_deref(), Some(newest.as_str()));
    assert!(main.judge.contains(&swap_sha[..12]), "{}", main.judge);
    let job = home.prepare("ready", "demo", &head).unwrap();
    let main = job.opts.main.as_ref().unwrap();
    assert_eq!(main.outdated, None, "{}", main.judge);
    fs::remove_file(&installed).unwrap();
    let why = home.prepare("ready", "demo", &head).err().unwrap();
    assert!(!why.is::<crate::lane::WrongTarget>(), "{why:#}");
}

/// hgl-ai#8601: when the installed checks program is absent, a current landed artifact still
/// judges both Ready and gate, bypassing reuse cleanly.
#[tokio::test]
async fn a_current_landed_artifact_judges_ready_and_gate_without_an_installed_program() {
    let home = Home::with_old_rules().await;
    home.land(&[(PROGRAM, "allows the list\n")]);
    home.built_checks(&id(0), LIST).await;
    home.land(&[(LIST, "name\n")]);
    fs::remove_file(home.installed()).unwrap();
    let head = home.change(&[("units/demo/src/lib.rs", Some("ready"))]);
    let (ready, step) = home.rows("ready", &id(1), &head).await;
    assert_eq!(ready["status"], "pass", "{ready}");
    assert_eq!(ready["ready_key"], Value::Null, "{ready}");
    assert_eq!((&step["exit"], &step["reason"]), (&json!(0), &Value::Null));
    // Gate at the same head bypasses early Ready lookup without failing on copy and passes.
    let (gate, _) = home.rows("gate", &id(2), &head).await;
    assert_eq!(gate["status"], "pass", "{gate}");
    // Gate at a fresh head runs directly with the current landed artifact.
    let fresh = home.change(&[("units/demo/src/lib.rs", Some("gate"))]);
    let (gate, step) = home.rows("gate", &id(3), &fresh).await;
    assert_eq!(gate["status"], "pass", "{gate}");
    assert_eq!(gate["reused"], Value::Null, "{gate}");
    assert_eq!((&step["exit"], &step["reason"]), (&json!(0), &Value::Null));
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
        .landed_checks(records(home.site.h.as_ref()).await.unwrap().iter());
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
        ..Default::default()
    };
    let found = |line: u32| json!({"rule":"literal","file":LIST,"line":line,"message":"a name"});
    let at = |name: &str, line| format!("at {name}\n{}\n", json!({"findings":[found(line)]}));
    let log = at("tree", 1) + &at("c", 1);
    let (_, excused) = main.excuse(&log).unwrap();
    assert_eq!(excused, [found(1)]);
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
fn met(home: &Home, findings: &[Value]) -> crate::lane::Met {
    crate::lane::Met {
        repo: HOME.into(),
        step: "checks-literals".into(),
        main: home.main(),
        judge: "x".into(),
        program: None,
        findings: findings.to_vec(),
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
    let finding = |file: &str| json!({"rule":"literal","file":file,"line":1,"message":"a name"});
    let [told] = &home.told().await[..] else {
        panic!("{:?}", home.told().await);
    };
    let sha256 = hex::encode(Sha256::digest(fs::read(home.installed()).unwrap()));
    let text = format!(
        "checks-literals finds 1 fault in main at {first:.12}, in {LIST}, by the installed checks \
         1, sha256 {sha256:.12}. No change is held up by it. Check whether main or the rule is wrong"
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
    let tell = || peer.worker.tell(peer.h.as_ref(), &build, &fault);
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

/// A change can start from an older main. The event names that commit.
#[tokio::test]
async fn a_fault_that_main_has_repaired_since_is_told_once_with_its_commit() {
    let home = Home::with_old_rules().await;
    let older = home.land(&[(LIST, "name\n")]);
    let file = "units/demo/src/lib.rs";
    let heads = ["a", "b"].map(|text| home.change(&[(file, Some(text))]));
    home.land(&[(LIST, "repaired\n")]);
    for (n, head) in heads.iter().enumerate() {
        let (built, step) = home.rows("ready", &id(n), head).await;
        assert_eq!(built["status"], "pass", "{built}");
        assert_eq!(built["reused"], Value::Null);
        assert!(step["reason"].as_str().unwrap().contains(LIST), "{step}");
        let told = home.told().await;
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].body["main"], older);
        assert_eq!(told[0].body["build"], id(0));
        let text = told[0].body["text"].as_str().unwrap();
        assert!(text.contains(&older[..12]), "{text}");
    }
}

/// A finding is known as an event shows it.
#[tokio::test]
async fn findings_that_differ_only_in_what_is_redacted_are_one() {
    let home = Home::with_old_rules().await;
    for (n, line) in ["name seed=1\n", "name seed=2\n"].iter().enumerate() {
        home.land(&[(LIST, line)]);
        let text = n.to_string();
        let head = home.change(&[("units/demo/src/lib.rs", Some(&text))]);
        let (built, _) = home.rows("ready", &id(n), &head).await;
        assert_eq!(built["status"], "pass", "{built}");
        let told = home.told().await;
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].body["build"], id(0));
        let message = &told[0].body["findings"][0]["message"];
        assert_eq!(message, "a name [redacted]");
    }
}

/// The review of #4676: the hub takes no event while it takes documents. That holds up no
/// build, no result and no start, and each event comes in the end.
#[tokio::test]
async fn an_alert_that_the_hub_does_not_take_holds_up_nothing() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (&home.site.h, &home.site.worker);
    assert_eq!(worker.slots.available_permits(), 1);
    home.site.allow_tests(HOME);
    home.land(&[(LIST, "name\n")]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    // The sender tries again only as the scripted clock goes on: one cut is an outage.
    home.memory.cut("evt.builder.fault", 0);
    let started = worker.start(h.clone()).await.unwrap();
    let held = worker.slots.acquire().await.unwrap();
    for (n, purpose) in [(0, "ready"), (1, "iterate")] {
        let mut asked = home.asked(purpose, "demo", &id(n), &head);
        // So that the second runs too, and takes no result of the first.
        asked["request"]["body"]["cold"] = (n == 1).into();
        let row = worker.initial(h.as_ref(), &id(n), asked);
        worker.submit(h.clone(), row).await.unwrap();
    }
    drop(held);
    home.site.ends(&id(1)).await;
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
    // Another fault that a build meets meanwhile waits too.
    home.land(&[("units/other/list.toml", "name\n")]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    let (built, _) = home.rows("ready", &id(2), &head).await;
    assert_eq!(built["status"], "pass", "{built}");
    assert!(home.sent().is_empty());
    let sent = home.memory.until(|_| home.sent().len() == 2);
    full_hub::with_time(&home.clock, sent).await;
    let ids: Vec<_> = home.sent().iter().map(|m| m.env.id.clone()).collect();
    let of = |n| ["fault", &id(n), "checks-literals"].join("-");
    assert_eq!(ids, [of(0), of(2)]);
    // Nothing is left to send.
    assert_eq!(home.told().await.len(), 2);
    started.abort();
}

/// The second review of #4676: a write that the hub does not take, a restart, and no other
/// build that meets the fault.
#[tokio::test]
async fn an_alert_outlives_a_fault_of_the_hub_and_a_restart() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (&home.site.h, &home.site.worker);
    home.land(&[(LIST, "name\n")]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    home.memory
        .cut(&format!("doc.builder.fault.{HOME}.checks-literals"), 0);
    let started = worker.start(h.clone()).await.unwrap();
    let (built, _) = home.rows("ready", &id(0), &head).await;
    assert_eq!(built["status"], "pass", "{built}");
    assert_eq!(built["published"], true);
    started.abort();
    assert!(started.await.unwrap_err().is_cancelled());
    assert!(home.sent().is_empty());

    let started = worker.start(h.clone()).await.unwrap();
    let sent = home.memory.until(|_| !home.sent().is_empty());
    full_hub::with_time(&home.clock, sent).await;
    started.abort();
    let only = format!("fault-{}-checks-literals", id(0));
    assert_eq!(home.sent()[0].env.id, only);
    assert_eq!(home.told().await.len(), 1);
    assert!(!worker.lane.has_met(&id(0)));
}

/// The third review of #4676: a build meets more than an event shows, and the next one the
/// same and one more behind it.
#[tokio::test]
async fn a_new_fault_behind_a_long_list_is_told() {
    let home = Home::with_old_rules().await;
    let (h, worker) = (&home.site.h, &home.site.worker);
    let line = |n: usize| format!("name {n} {}\n", "x".repeat(1000));
    let long: String = (0..600).map(line).collect();
    home.land(&[(LIST, &long)]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("a"))]);
    home.rows("ready", &id(0), &head).await;
    let told = home.told().await;
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].body["total"], 600);
    let shown = told[0].body["findings"].as_array().unwrap().len();
    assert!((1..600).contains(&shown), "{shown}");

    home.land(&[(LIST, &(long + "name of the last\n"))]);
    let head = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    home.rows("ready", &id(1), &head).await;
    assert_eq!(home.sent().len(), 1);
    let started = worker.start(h.clone()).await.unwrap();
    let told = home.told().await;
    started.abort();
    assert_eq!(told.len(), 2, "the new fault is lost");
    let last = json!({"rule":"literal","file":LIST,"line":601,"message":"a name of the last"});
    assert_eq!(told[1].body["findings"], json!([last]));
    assert_eq!(told[1].body["total"], 1);
}

/// What the document has no room for is not known, so the next build that meets it tells it.
#[tokio::test]
async fn a_flood_of_findings_fits_the_hub_and_loses_none() {
    use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    let home = Home::with_old_rules().await;
    let (h, worker) = (home.site.h.as_ref(), &home.site.worker);
    let finding = |n: usize| json!({"rule":"r","file":format!("f{n}"),"message":"m"});
    let flood = met(&home, &(0..50_000).map(finding).collect::<Vec<_>>());
    let mut counted = Vec::new();
    for n in 0..2 {
        worker.tell(h, &id(n), &flood).await.unwrap();
        counted.push(home.sent()[n].body["total"].as_u64().unwrap());
    }
    let name = format!("doc.builder.fault.{HOME}.checks-literals");
    let held = h.doc_get(&name).await.unwrap().unwrap().value;
    let known = held["known"].as_object().unwrap().len() as u64;
    assert_eq!(counted, [50_000, 50_000 - known]);
    let writes = home.memory.writes();
    let sizes = writes.iter().filter(|w| w.name == name);
    let most = sizes.map(|w| json!(w.value).to_string().len()).max();
    assert!(most.unwrap() <= MAX_DOC_BYTES, "{most:?}");
}
