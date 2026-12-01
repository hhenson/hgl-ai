use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_turn_gets_private_environment_and_session() {
    let mut h = harness();
    let state = h.root.join("provider-state");
    std::fs::create_dir(&state).unwrap();
    let env_path = h.root.join("provider.env");
    std::fs::write(&env_path, format!("ANTHROPIC_BASE_URL=https://example.invalid\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n", state.display())).unwrap();
    std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    h.cfg.provider.insert(
        "demo".into(),
        hgl_ai_config::Provider {
            runtime: Runtime::Claude,
            family: "provider-vendor".parse().unwrap(),
            env_file: env_path.display().to_string(),
        },
    );
    h.cfg.seats[0].binding = Binding {
        runtime: Runtime::Claude,
        provider: Some("demo".into()),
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
printf '%s\n' '{"type":"result","is_error":false,"result":"fake-token-123456789","usage":{"input_tokens":7,"output_tokens":2},"session_id":"provider-session"}'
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
        (Some(7), Some(2))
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
