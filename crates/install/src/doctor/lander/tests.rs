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
    let good = json!({
        "process": 42, "running_commit": commit, "last_round": now,
        "gate_digest": hex::encode(Sha256::digest(serde_json::to_vec(&cfg.github.gate).unwrap())),
        "errors": [],
    });
    let check =
        |v, cfg: &Config| heartbeat(serde_json::from_value(v).ok(), now, &commit, Some(42), cfg);
    assert!(!any_fail(&check(good.clone(), &cfg)));
    assert!(any_fail(&check(Value::Null, &cfg)));
    for (field, value) in [
        ("process", json!(43)),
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
    for (state, account, pid, expected) in [
        ("active", user.as_str(), 42, Some(42)),
        ("active", "other", 42, None),
        ("inactive", user.as_str(), 42, None),
        ("active", user.as_str(), 0, None),
    ] {
        let response = format!("ActiveState={state}\nUser={account}\nMainPID={pid}\n");
        f.on(move |cmd| {
            assert_eq!(cmd.program, "systemctl");
            assert_eq!(cmd.args.last().unwrap(), LANDER_UNIT);
            Output::success(&response)
        });
        assert_eq!(active_pid(&f), expected);
    }
}

#[test]
fn mirror_requires_the_remote_main_and_keeps_failures_private() {
    let d = tempfile::tempdir().unwrap();
    let f = Fake::new(d.path(), Os::Linux);
    let url = Some("ssh://backup.example/one.git");
    f.on(|cmd| {
        assert_eq!(cmd.program, "git");
        if cmd.args[1] == "--get-url" {
            return Output::success("ssh://backup.example/one.git\n");
        }
        assert_eq!(
            cmd.args,
            [
                "ls-remote",
                "--exit-code",
                "--",
                "ssh://backup.example/one.git",
                "refs/heads/main"
            ]
        );
        Output::success(format!("{}\trefs/heads/main\n", "a".repeat(40)))
    });
    assert!(!any_fail(&[mirror(&f, "one", url)]));
    assert!(any_fail(&[mirror(&f, "one", None)]));
    assert!(any_fail(&[mirror(&f, "one", Some("local/one.git"))]));
    f.on(|cmd| {
        if cmd.args[1] == "--get-url" {
            Output::success("ssh://backup.example/one.git")
        } else {
            Output::failure(1, "private failure")
        }
    });
    let check = mirror(&f, "one", url);
    assert!(!check.line().contains("private failure"));
    assert!(any_fail(&[check]));
    f.on(|cmd| {
        if cmd.args[1] == "--get-url" {
            Output::success("ssh://backup.example/one.git")
        } else {
            Output::success(format!("{}\trefs/heads/other\n", "a".repeat(40)))
        }
    });
    assert!(any_fail(&[mirror(&f, "one", url)]));
    f.on(|_| Output::success("local/one.git"));
    assert!(any_fail(&[mirror(&f, "one", url)]));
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
