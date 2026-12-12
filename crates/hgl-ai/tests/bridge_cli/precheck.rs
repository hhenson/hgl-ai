use super::*;
use hgl_ai_bus::{Bus, parse_credential};
use hgl_ai_install::{
    nats::{Auth, render_conf},
    users::{Registry, Role as HubRole},
};
use hgl_ai_proto::precheck::{ModelStatus, RunId, RunRequest};
use std::os::unix::fs::PermissionsExt as _;

#[tokio::test]
async fn precheck_worker_reuses_a_durable_result_after_restart() {
    let scratch = Scratch::new("precheck-service");
    let root = &scratch.0;
    let mut users = Registry::default();
    let issue = |users: &mut Registry, name, role| users.issue(name, role, false).unwrap();
    let admin_credential = issue(&mut users, "admin", HubRole::Admin);
    let host_credential = issue(&mut users, "host", HubRole::Seat);
    let worker_credential = issue(&mut users, "precheck", HubRole::Precheck);
    let coord_credential = issue(&mut users, "coord", HubRole::Coord);
    std::fs::create_dir_all(root.join("store")).unwrap();
    let conf = render_conf("127.0.0.1", 0, &root.join("store"), &Auth::Accounts(&users));
    let Some(hub) = Hub::start_conf(root, conf, String::new()) else {
        return;
    };
    let admin = Bus::connect_with(&hub.url, parse_credential(&admin_credential).unwrap())
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let worker = Bus::connect_with(&hub.url, parse_credential(&worker_credential).unwrap())
        .await
        .unwrap();
    let coord = Bus::connect_with(&hub.url, parse_credential(&coord_credential).unwrap())
        .await
        .unwrap();

    let save_credential = |name: &str, credential: &str| {
        let path = root.join(name);
        std::fs::write(&path, credential).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    };
    let host_path = save_credential("host.cred", &host_credential);
    let worker_path = save_credential("precheck.cred", &worker_credential);
    let (mut cfg, config_path) = config(root, &hub.url, &host_path);
    let binding = Seat::new("fast").unwrap();
    cfg.precheck.models.push(binding.clone());
    cfg.precheck.bindings.insert(
        binding.clone(),
        Binding {
            profile: None,
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        },
    );
    cfg.precheck.credential_file = Some(worker_path.display().to_string());
    cfg.save(&config_path).unwrap();

    let saved_login = config_path.with_extension("codex-home");
    std::fs::create_dir_all(&saved_login).unwrap();
    std::fs::write(
        saved_login.join("auth.json"),
        r#"{"OPENAI_API_KEY":"test-login"}"#,
    )
    .unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cli = bin.join("codex");
    std::fs::write(
        &cli,
        r#"#!/bin/sh
set -eu
test -z "${GH_TOKEN-}${HGL_AI_HUB_CREDENTIAL-}${HGL_AI_CONFIG-}${OPENAI_API_KEY-}"
test ! -d .git
case " $* " in
  *" --sandbox read-only "*" --disable shell_tool "*) ;;
  *) exit 2 ;;
esac
prompt=$(cat)
printf '%s\n' "$prompt" >> "$CODEX_HOME/invocations"
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"scripted reply"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":2,"output_tokens":3}}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let log_path = root.join("precheck.log");
    let logs = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let start = || {
        let mut cmd = hgl(&config_path, &["bridge", "run", "--seat", "precheck"]);
        isolate_runtime(&mut cmd, root);
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        Daemon(
            cmd.env("PATH", &path)
                .env("HGL_AI_HUB_CREDENTIAL", &host_path)
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        )
    };
    let request = |digit: &str, prompt: &str| RunRequest {
        id: RunId {
            digest: digit.repeat(40),
            binding: binding.clone(),
        },
        model: (&cfg.precheck_binding(&binding).unwrap()).into(),
        prompt: prompt.into(),
    };
    let started = request("a", "interrupted");
    let first = request("b", "initial");
    let second = request("c", "after restart");
    let reply = |id: RunId| {
        let coord = &coord;
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if let Some(reply) = coord.precheck_reply_get(&id).await.unwrap() {
                        assert_eq!(reply.status, ModelStatus::Complete);
                        assert_eq!(reply.text, "scripted reply");
                        assert_eq!(reply.tokens.unwrap().input, 2);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no reply for run {}:\n{}", id.digest, logs()));
        }
    };

    // An interrupted worker has claimed one run and has not made a reply durable.
    coord.precheck_request_create(&started).await.unwrap();
    assert!(worker.precheck_claim(&started.id).await.unwrap());
    coord.precheck_request_create(&first).await.unwrap();
    let mut daemon = start();
    reply(first.id.clone()).await;
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();

    let daemon = start();
    coord.precheck_request_create(&first).await.unwrap();
    coord.precheck_request_create(&second).await.unwrap();
    reply(second.id.clone()).await;
    reply(first.id.clone()).await;
    stop_bridge(daemon, &logs);
    assert!(
        coord
            .precheck_reply_get(&started.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(saved_login.join("invocations")).unwrap(),
        "initial\nafter restart\n"
    );
}
