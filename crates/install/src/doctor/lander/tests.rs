use super::*;
use crate::doctor::any_fail;
use crate::forge::api::testutil::{api_path, reply, scripted, token};
use crate::sys::fake::Fake;
use crate::{Os, Output};
use serde_json::json;

fn config() -> Config {
    let mut cfg = Config::new("fixture");
    cfg.github.repos = vec!["one".into()];
    cfg.github
        .gate
        .entry("one".into())
        .or_default()
        .lander_serves = true;
    cfg
}

#[test]
fn rollback_requires_positive_evidence_of_an_absent_lease() {
    let key = land_lock_key("one");
    assert!(!any_fail(&[lease_check(&key, Some(false))]));
    assert!(any_fail(&[lease_check(&key, Some(true))]));
    assert!(any_fail(&[lease_check(&key, None)]));
}

#[test]
fn served_requires_membership_and_one_runner() {
    let mut s = Settings::from_config(&config()).unwrap();
    assert_eq!(served(&s).unwrap(), ["one"]);
    s.gates.get_mut("one").unwrap().train = true;
    assert!(served(&s).is_err());
    let g = s.gates.get_mut("one").unwrap();
    g.train = false;
    g.coordinator_lands = true;
    assert!(served(&s).is_err());
    s.gates.get_mut("one").unwrap().coordinator_lands = false;
    s.repos.clear();
    assert!(served(&s).is_err());
    s.gates.clear();
    assert!(served(&s).is_err());
}

#[test]
fn a_served_pin_source_keeps_its_wrapper_in_every_doctor_check() {
    let mut s = Settings::from_config(&config()).unwrap();
    s.wrapper = "wrapper".into();
    s.repos.push(s.wrapper.clone());
    s.pins.push(hgl_ai_config::Pin {
        path: "one".into(),
        repo: Some("one".into()),
        from: None,
        submodule: None,
    });
    assert!(served(&s).is_err());
    s.gates.insert(s.wrapper.clone(), s.gates["one"].clone());
    assert_eq!(served(&s).unwrap(), ["one", "wrapper"]);
    s.gates.get_mut("wrapper").unwrap().lander_serves = false;
    assert!(served(&s).is_err());
    assert!(scope(&s).is_err());
    s.gates.get_mut("one").unwrap().lander_serves = false;
    assert!(scope(&s).unwrap().is_empty());
}

#[test]
fn preflight_records_the_baseline_but_runtime_needs_a_fresh_hub_write() {
    let now = DateTime::from_timestamp(500, 0).unwrap();
    let mut entry = StateEntry {
        value: String::new(),
        revision: 9,
        created: 379,
        created_nanos: 379_000_000_000,
    };
    let check = |e: Option<&StateEntry>, pre| publication(12, e, now, pre);
    assert!(check(None, true).detail.contains("absent"));
    assert!(any_fail(&[check(None, false)]));
    assert!(
        check(Some(&entry), true)
            .detail
            .contains("store 12 revision 9")
    );
    assert!(any_fail(&[check(Some(&entry), false)]));
    entry.created_nanos = 500_000_000_001;
    assert!(any_fail(&[check(Some(&entry), false)]));
    entry.created_nanos = 380_000_000_000;
    assert!(!any_fail(&[check(Some(&entry), false)]));
}

#[test]
fn heartbeat_binds_running_binary_process_time_and_full_gate_map() {
    let mut s = Settings::from_config(&config()).unwrap();
    s.landing_mirrors
        .insert("one".into(), "ssh://backup.example/one.git".into());
    let commit = "a".repeat(40);
    let now = DateTime::from_timestamp(500, 0).unwrap();
    let unit = Unit {
        pid: 42,
        invocation: "1".repeat(32),
    };
    let targets = BTreeMap::from([("one".into(), "target".into())]);
    let good = json!({
        "invocation": unit.invocation, "targets": targets,
        "mirrors": {"one": s.landing_mirror_digest("one")},
        "process": 42, "running_commit": commit, "last_round": now,
        "gate_digest": hex::encode(Sha256::digest(serde_json::to_vec(&s.gates).unwrap())),
        "errors": [],
    });
    let check = |v, settings: &Settings| {
        heartbeat(
            serde_json::from_value(v).ok(),
            now,
            &commit,
            Some(&unit),
            settings,
            &targets,
        )
    };
    assert!(!any_fail(&check(good.clone(), &s)));
    assert!(any_fail(&check(Value::Null, &s)));
    for (field, value) in [
        ("process", json!(43)),
        ("invocation", json!("2".repeat(32))),
        ("invocation", Value::Null),
        ("targets", json!({"one":"other"})),
        ("targets", json!({"one":"target", "old":"target"})),
        ("mirrors", json!({})),
        ("mirrors", Value::Null),
        ("running_commit", json!("b".repeat(40))),
        ("last_round", json!(now - chrono::Duration::seconds(121))),
        ("last_round", json!(now + chrono::Duration::seconds(1))),
        ("errors", json!(["hub"])),
        ("gate_digest", json!("wrong")),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        assert!(any_fail(&check(bad, &s)), "{field}");
    }
    s.gates.entry("unserved".into()).or_default();
    assert!(any_fail(&check(good, &s)));
}

#[test]
fn unit_must_be_active_under_the_installed_account() {
    let d = tempfile::tempdir().unwrap();
    let f = Fake::new(d.path(), Os::Linux);
    let user = &f.env.install.lander_user;
    let invocation = "1".repeat(32);
    for (state, account, pid, expected) in [
        ("active", user.as_str(), 42, Some(42)),
        ("active", "other", 42, None),
        ("inactive", user.as_str(), 42, None),
        ("active", user.as_str(), 0, None),
    ] {
        let response = format!(
            "ActiveState={state}\nUser={account}\nMainPID={pid}\nInvocationID={invocation}\n"
        );
        f.on(move |cmd| {
            assert_eq!(cmd.program, "systemctl");
            assert_eq!(cmd.args.last().unwrap(), LANDER_UNIT);
            Output::success(&response)
        });
        assert_eq!(active_unit(&f).map(|u| u.pid), expected);
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn mirror_only_change_fails_the_running_lander_check_even_with_identical_main() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Two independent git:// routes advertise the same main over Git protocol v0.
    let sha = "a".repeat(40);
    let mut s = Settings::from_config(&config()).unwrap();
    let unit = Unit {
        pid: 42,
        invocation: "1".repeat(32),
    };
    let now = DateTime::UNIX_EPOCH;
    let targets = BTreeMap::from([("one".into(), s.resolved_repo("one").landing_route())]);
    let mut loaded = None;
    let original = TcpListener::bind(crate::nats::loopback(0)).await.unwrap();
    let replacement = TcpListener::bind(crate::nats::loopback(0)).await.unwrap();
    for (changed, listener) in [(false, original), (true, replacement)] {
        let url = format!("git://{}/one.git", listener.local_addr().unwrap());
        let line = format!("{sha} refs/heads/main\0\n");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).await.unwrap();
            let size = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
            stream.read_exact(&mut vec![0; size - 4]).await.unwrap();
            let reply = format!("{:04x}{line}0000", line.len() + 4);
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        s.landing_mirrors.insert("one".into(), url);
        let probe = mirror("one", s.landing_mirror("one")).await;
        assert_eq!(probe.detail, sha);
        server.await.unwrap();
        let digest = loaded.get_or_insert_with(|| s.landing_mirror_digest("one").unwrap());
        let beat = json!({
            "process": unit.pid, "invocation": unit.invocation, "running_commit": sha,
            "last_round": now, "errors": [], "gate_digest": gate_digest(&s),
            "targets": targets, "mirrors": {"one": digest},
        });
        let checks = heartbeat(
            serde_json::from_value(beat).ok(),
            now,
            &sha,
            Some(&unit),
            &s,
            &targets,
        );
        assert_eq!(any_fail(&checks), changed);
        if changed {
            assert!(checks[0].detail.contains("mirrors differ"));
        }
    }
}

#[tokio::test]
async fn mirror_requires_a_remote_without_disclosing_the_url() {
    for url in [
        None,
        Some("private/one.git"),
        Some("file:///private/one.git"),
    ] {
        let check = mirror("one", url).await;
        assert!(!check.line().contains("private"));
        assert!(any_fail(&[check]));
    }
}

// The child isolates Git configuration from other test threads. Both SSH
// transports stay local. Only the one in the global config can read main.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn mirror_cannot_borrow_a_global_ssh_command() {
    use std::process::Command;
    const FIXTURE: &str = "HGL_TEST_LANDER_MIRROR";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let url = "ssh://backup.example/one.git";
        let inherited = Command::new("git")
            .current_dir(root)
            .args(["ls-remote", "--exit-code", "--", url, "refs/heads/main"])
            .output()
            .unwrap();
        assert!(inherited.status.success(), "{inherited:?}");
        let check = mirror("one", Some(url)).await;
        assert!(!check.line().contains(url));
        assert!(any_fail(&[check]));
        return;
    }
    let ws = forge::git::GitWorkspace::new().await.unwrap();
    let tree = ws.run_checked(&["write-tree"], None, None).await.unwrap();
    let sha = ws
        .commit_tree(
            tree.trim(),
            &[],
            "fixture",
            &hgl_ai_config::CommitIdentity {
                name: "fixture".into(),
                email: "test@example.invalid".into(),
            },
            DateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    ws.run_checked(&["update-ref", "refs/heads/main", &sha], None, None)
        .await
        .unwrap();
    let config = ws.path().join("global");
    std::fs::write(
        &config,
        r#"[core]
    sshCommand = "sh -c 'git upload-pack \"$HGL_TEST_LANDER_MIRROR\"' --"
"#,
    )
    .unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "doctor::lander::tests::mirror_cannot_borrow_a_global_ssh_command",
        ])
        .env(FIXTURE, ws.path())
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_SSH", "false")
        .env("GIT_SSH_VARIANT", "ssh")
        .env_remove("GIT_SSH_COMMAND")
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
}

#[tokio::test]
async fn protection_and_service_must_agree_with_the_api_git_destination() {
    let (http, _) = scripted(|r| {
        assert_eq!(r.method, hgl_ai_forge::http::Method::Get);
        assert_eq!(api_path(r.url).unwrap(), "/repos/fleet/one");
        reply(
            200,
            r#"{"id":7,"full_name":"fleet/one","clone_url":"https://git.example/fleet/one.git"}"#,
        )
    });
    let mut target = forge::ResolvedRepo::new(
        "one",
        forge::ForgeProvider::Forgejo,
        "fleet",
        "https://web.example",
        http.base(),
        "https://git.example/fleet/one.git",
    );
    let route = target.landing_route();
    for token in ["admin", "reader"] {
        let check = push_target(&http, &target, token).await;
        assert!(!any_fail(std::slice::from_ref(&check)));
        assert!(check.detail.contains(&route));
    }
    for url in [
        "https://git.example/fleet/other.git",
        "https://wrong.example/fleet/one.git",
    ] {
        target.clone_url = url.to_owned();
        assert_ne!(target.landing_route(), route);
        for token in ["admin", "reader"] {
            let check = push_target(&http, &target, token).await;
            assert!(!check.line().contains(url));
            assert!(any_fail(&[check]));
        }
    }
}

#[tokio::test]
async fn read_only_probes_reject_extra_owner_in_either_allowlist_and_unreadable_profile() {
    for field in ["", "push_whitelist_usernames", "merge_whitelist_usernames"] {
        let mut rule = crate::forge::provision::protection_body("main", "landing");
        if !field.is_empty() {
            rule[field] = json!(["landing", "owner"]);
        }
        let (http, _) = scripted(move |r| {
            assert_eq!(r.method, hgl_ai_forge::http::Method::Get);
            match api_path(r.url).unwrap() {
                "/user" => {
                    assert_eq!(token(r.authorization), Some("reader"));
                    reply(200, r#"{"login":"service","is_admin":false}"#)
                }
                "/repos/fleet/one/branches/main" => {
                    assert_eq!(token(r.authorization), Some("reader"));
                    reply(200, &json!({"commit":{"id":"a".repeat(40)}}).to_string())
                }
                "/repos/fleet/one/branch_protections/main" => {
                    assert_eq!(token(r.authorization), Some("admin"));
                    reply(200, &rule.to_string())
                }
                path => panic!("unexpected {path}"),
            }
        });
        let rule = protection(&http, "fleet", "one", "admin", "landing", &[]).await;
        assert_eq!(any_fail(&[rule]), !field.is_empty());
        let probe = |read| profile(&http, "fleet", "one", read, "landing");
        assert!(!any_fail(&[probe(Some("reader")).await]));
        assert!(any_fail(&[probe(None).await]));
    }
}

/// hgl-ai#3294: the extra push user counts on the repository that names it, and only there.
#[tokio::test]
async fn protection_expects_the_configured_push_users_of_that_repository_only() {
    let mut cfg = config();
    let mut forge = hgl_ai_config::Forge::default();
    for repo in ["one", "two"] {
        forge.repositories.entry(repo.into()).or_default();
    }
    let one = forge.repositories.get_mut("one").unwrap();
    one.protection.push_users = vec!["extra".into()];
    cfg.forge = Some(forge);
    for (field, names, one, two) in [
        ("push", json!(["landing", "extra"]), true, false),
        ("push", json!(["extra", "landing"]), true, false),
        ("push", json!(["landing"]), false, true),
        ("push", json!(["landing", "other"]), false, false),
        ("push", json!(["landing", "extra", "other"]), false, false),
        ("merge", json!(["landing", "extra"]), false, false),
    ] {
        let mut rule = crate::forge::provision::protection_body("main", "landing");
        if field == "merge" {
            rule["push_whitelist_usernames"] = json!(["landing", "extra"]);
        }
        rule[format!("{field}_whitelist_usernames")] = names.clone();
        let (http, _) = scripted(move |_| reply(200, &rule.to_string()));
        for (repo, passes) in [("one", one), ("two", two)] {
            let extra = push_users(&cfg, repo);
            let check = protection(&http, "fleet", repo, "admin", "landing", extra).await;
            assert_eq!(!any_fail(&[check]), passes, "{repo} {field} {names}");
        }
    }
    assert!(push_users(&config(), "one").is_empty());
}

/// hgl-ai#2371: before its switch, a listed repository is checked as the switch
/// would serve it; nothing else changes and an unlisted one is refused.
#[test]
fn candidate_checks_a_listed_repository_as_its_switch_would_serve_it() {
    let mut cfg = config();
    cfg.github.repos.push("two".into());
    let gate = cfg.github.gate.entry("two".into()).or_default();
    gate.train = true;
    let mut s = Settings::from_config(&cfg).unwrap();
    s.gates.get_mut("one").unwrap().lander_serves = false;
    assert!(served(&s).is_err());
    let note = candidate(&mut s, "two").unwrap();
    assert!(
        note.line().contains("must also turn train off"),
        "{}",
        note.line()
    );
    assert_eq!(served(&s).unwrap(), ["two"]);
    let mut s = Settings::from_config(&cfg).unwrap();
    s.gates.get_mut("one").unwrap().lander_serves = false;
    assert!(candidate(&mut s.clone(), "three").is_err());
    s.gates.remove("one");
    assert!(candidate(&mut s, "one").is_err());
}

/// hgl-ai#2371 r5 round 2: once any repository is switched on, the candidate check
/// refuses, for that repository and for another, instead of simulating a first switch.
#[test]
fn candidate_refuses_once_any_repository_is_served() {
    let mut cfg = config();
    cfg.github.repos.push("two".into());
    cfg.github.gate.entry("two".into()).or_default();
    let s = Settings::from_config(&cfg).unwrap();
    assert!(s.gates["one"].lander_serves);
    for repo in ["one", "two"] {
        let refused = candidate(&mut s.clone(), repo).unwrap_err();
        assert!(
            refused.line().contains("one is already switched on"),
            "{}",
            refused.line()
        );
    }
}

#[tokio::test]
async fn candidate_is_only_a_preflight_check() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fake::new(dir.path(), Os::Linux);
    let mut cfg = config();
    cfg.github.gate.get_mut("one").unwrap().lander_serves = false;
    for mode in ["lander", "coord", "protection"] {
        let out = checks(&f, &cfg, mode, Some("one")).await;
        assert!(any_fail(&out) && out.len() == 1, "{mode}");
    }
    let out = checks(&f, &cfg, "preflight", None).await;
    assert!(out[0].line().contains("no served repositories"));
}

/// hgl-ai#2371 r5: the simulated switch obeys the gate rules a load applies; a
/// specification repository needs the owner bar before any runner serves it.
#[test]
fn candidate_refuses_a_switch_the_gate_rules_would_refuse() {
    let mut cfg = config();
    cfg.github.gate.get_mut("one").unwrap().lander_serves = false;
    cfg.github.spec_repos = vec!["one".into()];
    let mut s = Settings::from_config(&cfg).unwrap();
    let refused = candidate(&mut s.clone(), "one").unwrap_err();
    assert!(refused.line().contains("owner_bar"), "{}", refused.line());
    s.gates.get_mut("one").unwrap().owner_bar = true;
    assert!(candidate(&mut s, "one").is_ok());
}
