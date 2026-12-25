//! The agent as systemd starts it under `Type=notify`.
use super::*;
use std::os::fd::AsRawFd as _;

#[tokio::test]
async fn the_agent_tells_systemd_once_its_report_is_saved() {
    jetstream(async |f| {
        let dir = f.dir.path();
        let text = std::fs::read_to_string(dir.join("host.toml")).unwrap();
        let mut settings: toml::Table = text.parse().unwrap();
        let agent = json!({"platform": "linux-x86_64", "units": {},
            "reboot": "disabled", "lock": dir.join("agent.lock")});
        let deploy = settings["deploy"].as_table_mut().unwrap();
        deploy.insert("agent".into(), toml::Value::try_from(agent).unwrap());
        let path = dir.join("agent.toml");
        std::fs::write(&path, settings.to_string()).unwrap();
        // By a descriptor of the directory: a socket's address holds about 100 bytes. The
        // tester's sandbox takes only a process's own `self/fd`, so the agent inherits this
        // descriptor: a duplicate stays open across exec.
        let open = rustix::io::dup(std::fs::File::open(dir).unwrap()).unwrap();
        let name = format!("/proc/self/fd/{}/notify", open.as_raw_fd());
        let manager = tokio::net::UnixDatagram::bind(&name).unwrap();
        let mut agent = tokio::process::Command::new(program())
            .arg("agent")
            .env("HGL_AI_HOST_FILE", path)
            .env("NOTIFY_SOCKET", &name)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut buf = [0; 64];
        tokio::select! {
            n = manager.recv(&mut buf) => assert_eq!(&buf[..n.unwrap()], b"READY=1"),
            ended = agent.wait() => panic!("the agent ended first: {ended:?}"),
        }
        assert_eq!(f.report().await["pid"], agent.id().unwrap());
        agent.kill().await.unwrap();
    })
    .await;
}
