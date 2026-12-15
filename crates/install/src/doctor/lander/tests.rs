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
    let mut cfg = config();
    assert_eq!(served(&cfg).unwrap(), ["one"]);
    cfg.github.gate.get_mut("one").unwrap().train = true;
    assert!(served(&cfg).is_err());
    let g = cfg.github.gate.get_mut("one").unwrap();
    g.train = false;
    g.coordinator_lands = true;
    assert!(served(&cfg).is_err());
    cfg.github.gate.get_mut("one").unwrap().coordinator_lands = false;
    cfg.github.repos.clear();
    assert!(served(&cfg).is_err());
    cfg.github.gate.clear();
    assert!(served(&cfg).is_err());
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
    let mut cfg = config();
    let commit = "a".repeat(40);
    let now = DateTime::from_timestamp(500, 0).unwrap();
    let unit = Unit {
        pid: 42,
        invocation: "1".repeat(32),
    };
    let targets = BTreeMap::from([("one".into(), "target".into())]);
    let good = json!({
        "invocation": unit.invocation, "targets": targets,
        "process": 42, "running_commit": commit, "last_round": now,
        "gate_digest": hex::encode(Sha256::digest(serde_json::to_vec(&cfg.github.gate).unwrap())),
        "errors": [],
    });
    let check = |v, cfg: &Config| {
        heartbeat(
            serde_json::from_value(v).ok(),
            now,
            &commit,
            Some(&unit),
            cfg,
            &targets,
        )
    };
    assert!(!any_fail(&check(good.clone(), &cfg)));
    assert!(any_fail(&check(Value::Null, &cfg)));
    for (field, value) in [
        ("process", json!(43)),
        ("invocation", json!("2".repeat(32))),
        ("invocation", Value::Null),
        ("targets", json!({"one":"other"})),
        ("targets", json!({"one":"target", "old":"target"})),
        ("running_commit", json!("b".repeat(40))),
        ("last_round", json!(now - chrono::Duration::seconds(121))),
        ("last_round", json!(now + chrono::Duration::seconds(1))),
        ("errors", json!(["hub"])),
        ("gate_digest", json!("wrong")),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        assert!(any_fail(&check(bad, &cfg)), "{field}");
    }
    cfg.github.gate.entry("unserved".into()).or_default();
    assert!(any_fail(&check(good, &cfg)));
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
        let rule = protection(&http, "fleet", "one", "admin", "landing").await;
        assert_eq!(any_fail(&[rule]), !field.is_empty());
        let probe = |read| profile(&http, "fleet", "one", read, "landing");
        assert!(!any_fail(&[probe(Some("reader")).await]));
        assert!(any_fail(&[probe(None).await]));
    }
}
