use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_turn_gets_private_environment_and_session() {
    let mut h = harness();
    let state = h.root.join("provider-state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let env_path = h.root.join("provider.env");
    std::fs::write(&env_path, format!("ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\nCLAUDE_CONFIG_DIR={}\n", state.display())).unwrap();
    std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    h.cfg.profile.insert(
        "demo".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: Some("provider-vendor".parse().unwrap()),
            env_file: Some(env_path.display().to_string()),
            config_dir: None,
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.profile.insert(
        "missing".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: Some("vendor".parse().unwrap()),
            env_file: Some(h.root.join("absent.env").display().to_string()),
            config_dir: None,
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.profile.insert(
        "unprovisioned".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(h.root.join("absent-login").display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        profile: Some("demo".into()),
        family: None,
        model: Some("demo-model".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback.clear();
    h.script("claude", r#"
test "$ANTHROPIC_AUTH_TOKEN" = 'fake-token-123456789' || exit 8
test "$ANTHROPIC_BASE_URL" = 'https://example.invalid' || exit 8
test -z "${CLAUDE_CODE_OAUTH_TOKEN+x}" || exit 8
printf '%s\n' '{"type":"result","is_error":false,"result":"fake-token-123456789","usage":{"input_tokens":11000,"output_tokens":2},"session_id":"provider-session"}'
printf 'fake-token-' >&2; printf '123456789\n' >&2
"#);
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 12, "[claude] Assign: demo#12 Twelve"),
    );
    eventually("provider assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let task_dir = h.work().join("w1/demo-12");
    let usage = h.bus.provider_turns();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].provider, "demo");
    assert_eq!(
        (usage[0].input_tokens, usage[0].output_tokens),
        (Some(11000), Some(2))
    );
    let saved = hgl_ai_tree::read_task(&task_dir).unwrap();
    assert_eq!(saved.sessions["claude@demo"], "provider-session");
    assert_eq!(
        saved.families,
        ["provider-vendor".parse::<Family>().unwrap()]
    );
    for entry in std::fs::read_dir(task_dir.join("log")).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("fake-token-123456789"));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_profile_turn_uses_private_directory() {
    let mut h = harness();
    let state = h.root.join("login-state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        state.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    h.cfg.profile.insert(
        "other".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(state.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        profile: Some("other".into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback.clear();
    h.script(
        "claude",
        &format!(
            r#"
test "$CLAUDE_CONFIG_DIR" = '{}' || exit 8
test -z "${{CLAUDE_CODE_OAUTH_TOKEN+x}}" || exit 8
test -z "${{ANTHROPIC_API_KEY+x}}" || exit 8
printf '%s\n' '{{"type":"result","is_error":false,"result":"ok","session_id":"login-session"}}'
"#,
            state.display()
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 13, "[claude] Assign: demo#13 Thirteen"),
    );
    eventually("login assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let saved = hgl_ai_tree::read_task(&h.work().join("w1/demo-13")).unwrap();
    assert_eq!(saved.sessions["claude@other"], "login-session");
    assert!(h.bus.provider_turns().is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_login_profile_turn_uses_its_codex_home() {
    let mut h = harness();
    let state = h.root.join("codex-b");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        state.join("auth.json"),
        r#"{"tokens":{"refresh_token":"fixture"}}"#,
    )
    .unwrap();
    h.cfg.profile.insert(
        "codex-b".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Codex,
            family: None,
            env_file: None,
            config_dir: Some(state.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Codex,
        profile: Some("codex-b".into()),
        family: None,
        model: Some("gpt-test".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback.clear();
    h.script(
        "codex",
        &format!(
            r#"
test "$CODEX_HOME" = '{}' || exit 8
test -z "${{OPENAI_API_KEY+x}}" || exit 8
test -z "${{CLAUDE_CONFIG_DIR+x}}" || exit 8
cat '{}'
"#,
            state.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 17, "[codex] Assign: demo#17 Seventeen"),
    );
    eventually("codex login assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let saved = hgl_ai_tree::read_task(&h.work().join("w1/demo-17")).unwrap();
    assert_eq!(saved.sessions["codex@codex-b"], super::THREAD);
}

/// Two codex login profiles: `auth.json` names each account, and a rollout of that
/// account under `sessions` holds its limits (hgl-ai#2453).
#[cfg(target_os = "linux")]
fn codex_logins(h: &mut H, accounts: [(&str, &str); 2]) {
    let rollout = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../usage/fixtures/codex-rollout.jsonl"
    ))
    .unwrap();
    for (name, account) in accounts {
        let dir = h.root.join(name);
        let day = dir.join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            format!(r#"{{"tokens":{{"refresh_token":"fixture","account_id":"{account}"}}}}"#),
        )
        .unwrap();
        std::fs::write(
            day.join("rollout-2026-11-27T21-00-34-a.jsonl"),
            rollout.replace("acct-fixture-0001", account),
        )
        .unwrap();
        h.cfg.profile.insert(
            name.into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Codex,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
    }
    let binding = |name: &str| Binding {
        runtime: Runtime::Codex,
        profile: Some(name.into()),
        family: None,
        model: Some("gpt-test".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].binding = binding(accounts[0].0);
    h.cfg.seats[0].fallback = vec![binding(accounts[1].0)];
    h.script(
        "codex",
        &format!(
            r#"
case "$CODEX_HOME" in
  */{}) cat '{}'; exit 1 ;;
  */{}) cat '{}' ;;
  *) exit 8 ;;
esac
"#,
            accounts[0].0,
            fixture("codex-quota.synthetic.jsonl"),
            accounts[1].0,
            fixture("codex-ok.jsonl")
        ),
    );
}

/// A refused codex login reports its own account and publishes its own usage at once;
/// the seat fails over to the other codex account. The periodic collectors (15 min)
/// do not run within the test, and no native codex login is collected.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_login_refusal_and_failover_use_each_account() {
    let mut h = harness();
    codex_logins(&mut h, [("first", "acct-first"), ("second", "acct-second")]);
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 18, "[codex] Assign: demo#18 Eighteen"),
    );
    eventually("codex login failover completed", || {
        h.bus.events(a) == [Ev::Ack]
    })
    .await;
    // Both rows come from the turns' collection requests: the periodic collection
    // (15 minutes) does not run within the test.
    eventually("codex refusal and both logins' usage", || {
        h.bus.quota_refusals().len() == 1
            && h.bus
                .usage()
                .iter()
                .any(|r| r.profile.as_deref() == Some("first"))
            && h.bus
                .usage()
                .iter()
                .any(|r| r.profile.as_deref() == Some("second"))
    })
    .await;
    stop(tx, j).await;
    let refusal = &h.bus.quota_refusals()[0];
    assert_eq!(refusal.runtime, Runtime::Codex);
    assert_eq!(refusal.profile.as_deref(), Some("first"));
    assert_eq!(
        refusal.account,
        hgl_ai_proto::account_fingerprint("acct-first")
    );
    let records = h.bus.usage();
    let first = records
        .iter()
        .find(|r| r.profile.as_deref() == Some("first"))
        .unwrap();
    assert_eq!(first.runtime, Runtime::Codex);
    assert_eq!(
        first.account,
        hgl_ai_proto::account_fingerprint("acct-first")
    );
    let second = records
        .iter()
        .find(|r| r.profile.as_deref() == Some("second"))
        .unwrap();
    assert_eq!(
        second.account,
        hgl_ai_proto::account_fingerprint("acct-second")
    );
    assert!(
        records
            .iter()
            .all(|r| r.runtime != Runtime::Codex || r.profile.is_some()),
        "{records:?}"
    );
    assert_eq!(h.calls("codex").len(), 2);
}

/// A codex fallback to the same account is skipped (hgl-ai#2453).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_login_failover_skips_same_account() {
    let mut h = harness();
    codex_logins(&mut h, [("one", "acct-same"), ("two", "acct-same")]);
    let (tx, j) = h.start(&["w1"]);
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 19, "[codex] Assign: demo#19 Nineteen"),
    );
    eventually("same codex account skipped", || {
        !h.bus
            .sent_containing("same or unresolved account")
            .is_empty()
    })
    .await;
    stop(tx, j).await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(
        h.bus
            .sent_containing("codex@two")
            .iter()
            .any(|n| n.body.contains("same or unresolved account"))
    );
}

/// A cross-runtime fallback to a signed-out codex login is skipped, so failover
/// reaches the signed-in one (hgl-ai#2453).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_out_login_fallback_is_skipped_across_runtimes() {
    let mut h = harness();
    codex_logins(&mut h, [("ready", "acct-ready"), ("gone", "acct-gone")]);
    std::fs::remove_file(h.root.join("gone/auth.json")).unwrap();
    let codex = |name: &str| Binding {
        runtime: Runtime::Codex,
        profile: Some(name.into()),
        family: None,
        model: Some("gpt-test".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        profile: None,
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback = vec![codex("gone"), codex("ready")];
    h.script(
        "codex",
        &format!(
            r#"
case "$CODEX_HOME" in
  */ready) cat '{}' ;;
  *) exit 8 ;;
esac
"#,
            fixture("codex-ok.jsonl")
        ),
    );
    h.script(
        "claude",
        &format!("cat '{}'; exit 1", fixture("claude-quota.synthetic.jsonl")),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 20, "[claude] Assign: demo#20 Twenty"),
    );
    eventually("failover reached the signed-in login", || {
        h.bus.events(a) == [Ev::Ack]
    })
    .await;
    stop(tx, j).await;
    assert!(
        h.bus
            .sent_containing("codex@gone")
            .iter()
            .any(|n| n.body.contains("login not signed in"))
    );
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_refusal_and_failover_use_each_account() {
    let mut h = harness();
    h.opts.usage_every = Duration::from_millis(150);
    h.opts.usage_min_every = Duration::from_millis(100);
    for name in ["first", "second"] {
        let dir = h.root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
        )
        .unwrap();
        h.cfg.profile.insert(
            name.into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
    }
    let binding = |name: &str| Binding {
        runtime: Runtime::Claude,
        profile: Some(name.into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].binding = binding("first");
    h.cfg.seats[0].fallback = vec![binding("second")];
    h.script("claude-usage", r#"
case "$1 $2" in
  'auth status') name="${CLAUDE_CONFIG_DIR##*/}"; printf '{"loggedIn":true,"orgId":"org","email":"%s@example.test","planTier":"max"}\n' "$name" ;;
  '-p /usage') echo 'Current week (all models): 20% used' ;;
  *) exit 2 ;;
esac
"#);
    h.script(
        "claude",
        &format!(
            r#"
case "$CLAUDE_CONFIG_DIR" in
  */first) cat '{}'; exit 1 ;;
  */second) cat '{}' ;;
  *) exit 8 ;;
esac
"#,
            fixture("claude-quota.synthetic.jsonl"),
            fixture("claude-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 14, "[claude] Assign: demo#14 Fourteen"),
    );
    eventually("login failover completed", || h.bus.events(a) == [Ev::Ack]).await;
    eventually("both login usages and refusal", || {
        h.bus.quota_refusals().len() == 1
            && h.bus
                .usage()
                .iter()
                .any(|r| r.profile.as_deref() == Some("first"))
            && h.bus
                .usage()
                .iter()
                .any(|r| r.profile.as_deref() == Some("second"))
    })
    .await;
    stop(tx, j).await;
    let refusal = &h.bus.quota_refusals()[0];
    assert_eq!(refusal.profile.as_deref(), Some("first"));
    assert_eq!(
        refusal.account,
        hgl_ai_proto::account_fingerprint("org/first@example.test")
    );
    let records = h.bus.usage();
    assert!(
        records
            .iter()
            .any(|r| r.profile.as_deref() == Some("second")
                && r.account == hgl_ai_proto::account_fingerprint("org/second@example.test"))
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_failover_skips_same_account() {
    let mut h = harness();
    for name in ["one", "two"] {
        let dir = h.root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
        )
        .unwrap();
        h.cfg.profile.insert(
            name.into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
    }
    let binding = |name: &str| Binding {
        runtime: Runtime::Claude,
        profile: Some(name.into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].binding = binding("one");
    h.cfg.seats[0].fallback = vec![binding("two")];
    h.script(
        "claude-usage",
        r#"
case "$1 $2" in
  'auth status') echo '{"loggedIn":true,"orgId":"org","email":"same@example.test"}' ;;
  '-p /usage') echo 'Current week (all models): 20% used' ;;
  *) exit 2 ;;
esac
"#,
    );
    h.script(
        "claude",
        &format!("cat '{}'; exit 1", fixture("claude-quota.synthetic.jsonl")),
    );
    let (tx, j) = h.start(&["w1"]);
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 15, "[claude] Assign: demo#15 Fifteen"),
    );
    eventually("same account skipped", || {
        !h.bus
            .sent_containing("same or unresolved account")
            .is_empty()
    })
    .await;
    stop(tx, j).await;
    assert_eq!(h.calls("claude").len(), 1);
    assert!(
        h.bus
            .sent_containing("claude@two")
            .iter()
            .any(|n| n.body.contains("same or unresolved account"))
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_login_refusal_does_not_probe_native_account() {
    let mut h = harness();
    let state = h.root.join("lost-login");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        state.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    h.cfg.profile.insert(
        "lost".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(state.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        profile: Some("lost".into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback.clear();
    h.script(
        "claude-usage",
        r#"echo '{"loggedIn":true,"email":"native@example.test"}'"#,
    );
    h.script("claude", &format!(r#"rm -f "$CLAUDE_CONFIG_DIR/.credentials.json"; rmdir "$CLAUDE_CONFIG_DIR"; cat '{}'; exit 1"#, fixture("claude-quota.synthetic.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 16, "[claude] Assign: demo#16 Sixteen"),
    );
    eventually("no fallback notice", || {
        !h.bus.sent_containing("no fallback left").is_empty()
    })
    .await;
    stop(tx, j).await;
    assert!(h.bus.quota_refusals().is_empty());
    assert!(h.calls("claude-usage").is_empty());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn login_profile_is_refused_on_non_linux() {
    let mut h = harness();
    let state = h.root.join("state-check");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    h.cfg.profile.insert(
        "one".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(state.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    assert_eq!(
        hgl_ai_seats::seatbelt::checked_login_dir(&h.cfg, "one"),
        Err("login profiles require Linux")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn invalid_login_profiles_are_not_used_for_account_probes() {
    use std::os::unix::fs::symlink;
    let mut h = harness();
    let state = h.root.join("state-check");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    h.cfg.profile.insert(
        "one".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(state.display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    assert!(hgl_ai_seats::seatbelt::checked_login_dir(&h.cfg, "one").is_ok());
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(hgl_ai_seats::seatbelt::checked_login_dir(&h.cfg, "one").is_err());
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let alias = h.root.join("state-link");
    symlink(&state, &alias).unwrap();
    h.cfg.profile.get_mut("one").unwrap().config_dir = Some(alias.display().to_string());
    assert!(hgl_ai_seats::seatbelt::checked_login_dir(&h.cfg, "one").is_err());
    h.cfg.profile.get_mut("one").unwrap().config_dir = Some(state.display().to_string());
    h.cfg.profile.insert(
        "two".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: Some(state.join("child").display().to_string()),
            oauth_token_file: None,
            rotation_limit: None,
        },
    );
    assert!(hgl_ai_seats::seatbelt::checked_login_dir(&h.cfg, "one").is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_fallback_is_never_probed_by_failover_or_collector() {
    let mut h = harness();
    h.opts.usage_every = Duration::from_millis(150);
    h.opts.usage_min_every = Duration::from_millis(100);
    for (name, mode) in [("good", 0o700), ("bad", 0o755)] {
        let dir = h.root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::write(
            dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
        )
        .unwrap();
        h.cfg.profile.insert(
            name.into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
    }
    let binding = |name: &str| Binding {
        runtime: Runtime::Claude,
        profile: Some(name.into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].binding = binding("good");
    h.cfg.seats[0].fallback = vec![binding("bad")];
    let marker = h.root.join("bad-probed");
    h.script(
        "claude-usage",
        &format!(
            r#"
case "$CLAUDE_CONFIG_DIR" in */bad) touch '{}';; esac
case "$1 $2" in
  'auth status') echo '{{"loggedIn":true,"orgId":"org","email":"good@example.test"}}' ;;
  '-p /usage') echo 'Current week (all models): 20% used' ;;
  *) exit 2 ;;
esac
"#,
            marker.display()
        ),
    );
    h.script(
        "claude",
        &format!("cat '{}'; exit 1", fixture("claude-quota.synthetic.jsonl")),
    );
    let (tx, j) = h.start(&["w1"]);
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 17, "[claude] Assign: demo#17 Seventeen"),
    );
    eventually("invalid fallback skipped and valid login collected", || {
        !h.bus.sent_containing("invalid login directory").is_empty()
            && h.bus
                .usage()
                .iter()
                .any(|r| r.profile.as_deref() == Some("good"))
    })
    .await;
    stop(tx, j).await;
    assert!(!marker.exists());
    assert_eq!(h.calls("claude").len(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oauth_token_profile_turn_masks_the_token_and_rejects_bad_files() {
    let mut h = harness();
    let token_path = h.root.join("seat.token");
    std::fs::write(&token_path, "sk-fixture-oauth-0123456789\n").unwrap();
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    h.cfg.profile.insert(
        "tok".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: None,
            oauth_token_file: Some(token_path.display().to_string()),
            rotation_limit: None,
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        profile: Some("tok".into()),
        family: None,
        model: Some("claude-sonnet".into()),
        tier: None,
        effort: None,
    };
    h.cfg.seats[0].fallback.clear();
    h.script(
        "claude",
        r#"
test "$CLAUDE_CODE_OAUTH_TOKEN" = 'sk-fixture-oauth-0123456789' || exit 8
test -z "${ANTHROPIC_API_KEY+x}" || exit 8
test -z "${ANTHROPIC_AUTH_TOKEN+x}" || exit 8
test -z "${ANTHROPIC_BASE_URL+x}" || exit 8
printf '%s\n' '{"type":"result","is_error":false,"result":"sk-fixture-oauth-0123456789","session_id":"token-session"}'
printf 'sk-fixture-' >&2; printf 'oauth-0123456789\n' >&2
"#,
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 14, "[claude] Assign: demo#14 Fourteen"),
    );
    eventually("token assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    let task_dir = h.work().join("w1/demo-14");
    let saved = hgl_ai_tree::read_task(&task_dir).unwrap();
    assert_eq!(saved.sessions["claude@tok"], "token-session");
    assert!(h.bus.provider_turns().is_empty());
    for entry in std::fs::read_dir(task_dir.join("log")).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("sk-fixture-oauth-0123456789"));
    }
}
