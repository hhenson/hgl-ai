//! The guard of deploy's own agent on a Mac, with a shell as the agent.
use super::*;
use hgl_ai_deploy::mac::guard::run;
use std::os::fd::OwnedFd;
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

const HOUR: Duration = Duration::from_secs(3600);

struct Host {
    dir: tempfile::TempDir,
    local: Fake,
}
impl Host {
    /// MAIN was installed over OLD, by an agent that noted it.
    fn new() -> Self {
        let local = Fake::new(false);
        let image = |version: &str, build: &str| Image {
            version: version.into(),
            build: build.into(),
        };
        *local.image.lock().unwrap() = Inspection::Complete {
            installed: image(MAIN, BUILD),
            previous: Some(image(OLD, BASE)),
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("program"), "new").unwrap();
        let host = Self { dir, local };
        host.note(&format!("{MAIN}.{BUILD}\n"));
        host
    }
    fn note(&self, stamp: &str) {
        std::fs::write(self.dir.path().join("rolling"), stamp).unwrap();
    }
    fn shell(&self, script: &str) -> Command {
        let mut agent = Command::new("/bin/sh");
        agent.args(["-c", script]).current_dir(self.dir.path());
        agent
    }
    async fn run(&self, agent: Command, start: Duration, stop: impl Future<Output = ()>) -> u8 {
        let at = |name| self.dir.path().join(name);
        run(
            agent,
            &at("program"),
            &at("rolling"),
            &self.local,
            start,
            stop,
        )
        .await
        .unwrap()
    }
    fn went_back(&self) -> bool {
        *self.local.calls.lock().unwrap() == ["rollback"]
    }
}

#[tokio::test]
async fn an_agent_that_fails_right_after_its_own_roll_is_put_back() {
    for (script, code, back) in [
        ("exit 3", 3, true),
        ("kill -9 $$", 1, true),
        // Ready says that it started, not that the order is over.
        ("printf . >&0; exit 1", 1, true),
        ("exit 0", 0, false),
        ("exit 75", 75, false),
        // The old agent, which fails once the new program is there.
        ("echo newer > other; mv other program; exit 1", 1, false),
        // The new one ended its order.
        ("rm rolling; exit 1", 1, false),
    ] {
        let host = Host::new();
        let agent = host.shell(script);
        let got = host.run(agent, HOUR, std::future::pending()).await;
        assert_eq!((got, host.went_back()), (code, back), "{script}");
    }
}

#[tokio::test]
async fn only_the_version_of_the_note_is_put_back() {
    let host = Host::new();
    host.note(&format!("{OLD}.{BASE}\n"));
    let agent = host.shell("exit 1");
    assert_eq!(host.run(agent, HOUR, std::future::pending()).await, 1);
    assert!(!host.went_back());
}

#[tokio::test]
async fn an_agent_that_is_not_ready_in_time_or_cannot_run_is_put_back() {
    let host = Host::new();
    // It reads until the guard has gone.
    let agent = host.shell("exec cat");
    let code = host
        .run(agent, Duration::ZERO, std::future::pending())
        .await;
    assert_eq!((code, host.went_back()), (1, true));

    let host = Host::new();
    let agent = Command::new(host.dir.path().join("program"));
    let code = host.run(agent, HOUR, std::future::pending()).await;
    assert_eq!((code, host.went_back()), (1, true));
}

#[tokio::test]
async fn a_stop_reaches_the_agent_and_puts_nothing_back() {
    let host = Host::new();
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let mut ours = tokio::net::UnixStream::from_std(ours).unwrap();
    let mut agent = host.shell("exec 3<&0; trap 'exit 3' TERM; echo; cat <&3 & wait");
    agent.stdout(OwnedFd::from(theirs));
    let stop = async move {
        ours.read_u8().await.unwrap();
    };
    assert_eq!(host.run(agent, HOUR, stop).await, 3);
    assert!(!host.went_back());
}
