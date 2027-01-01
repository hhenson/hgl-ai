//! The sweep as apply installs it, on a live hub: the command of its own unit, as a process
//! that ends and is started again.
use super::{first::Beside, *};
use async_nats::{Subscriber, jetstream::Context as Jetstream};
use std::{
    io::{BufRead, BufReader, Lines},
    process::{Child, ChildStdout, Command, Stdio},
};

const LIVE: u64 = 3;
/// Four seconds of purges at the default pace, and a few in another bucket.
const MARKERS: [(&str, u64); 2] = [("builder", 400), ("state", 20)];

/// A hub after apply, with markers in two buckets and the program staged.
struct Installed {
    f: Beside,
    js: Jetstream,
    client: async_nats::Client,
    /// Each purge of the first bucket that somebody asks the hub for.
    purges: Subscriber,
    /// The lock of the other bucket, which is taken once the first is finished.
    later: Subscriber,
}

impl Installed {
    async fn new() -> Result<Self> {
        let f = Beside::with(hub::contracts()?, &[]).await?;
        let text = fs::read_to_string(f.base.join("nats/admin.cred"))?;
        let seed = Credential::parse(&text).unwrap().keypair().seed()?;
        let client = async_nats::ConnectOptions::new().nkey(seed);
        let client = client.connect(f.url()).await?;
        let js = async_nats::jetstream::new(client.clone());
        for (unit, markers) in MARKERS {
            let store = js
                .get_key_value(hgl_ai_kit::hub::nats::bucket(unit))
                .await?;
            for i in 0..markers {
                store.put(format!("old.{i}"), "x".into()).await?;
                store.purge(format!("old.{i}")).await?;
            }
            for i in 0..LIVE {
                store.put(format!("live.{i}"), "x".into()).await?;
            }
        }
        let purges = client
            .subscribe("$JS.API.STREAM.PURGE.KV_doc_builder")
            .await?;
        let later = client
            .subscribe("$JS.API.STREAM.CREATE.MAINT_doc_state")
            .await?;
        client.flush().await?;
        let it = Self {
            f,
            js,
            client,
            purges,
            later,
        };
        it.stage()?;
        Ok(it)
    }

    /// Put the program in its place as a stage does, which gives it another inode.
    fn stage(&self) -> Result<()> {
        let bin = self.f.base.join("bin");
        fs::copy(
            env!("CARGO_BIN_EXE_hgl-ai-install-fixture"),
            bin.join("next"),
        )?;
        fs::set_permissions(bin.join("next"), fs::Permissions::from_mode(0o700))?;
        fs::rename(bin.join("next"), bin.join("install"))?;
        Ok(())
    }

    async fn purged(&mut self, count: usize) -> Result<()> {
        for _ in 0..count {
            self.purges.next().await.context("the hub ended")?;
        }
        Ok(())
    }

    /// Forget the purges so far, which are those of a process that has ended.
    async fn again(&mut self) -> Result<()> {
        let subject = "$JS.API.STREAM.PURGE.KV_doc_builder";
        self.purges = self.client.subscribe(subject).await?;
        Ok(self.client.flush().await?)
    }

    async fn keys(&self, unit: &str) -> Result<u64> {
        let stream = self.js.get_stream(format!("KV_doc_{unit}")).await?;
        Ok(stream.cached_info().state.subjects_count)
    }
}

/// The process of the unit, which does not outlive the test.
struct Running(Child, Lines<BufReader<ChildStdout>>);

impl Running {
    /// As systemd starts it, by the unit's own line.
    fn start(f: &Beside) -> Result<Self> {
        let unit = Paths::open(&f.p)?.unit(sweep::ROLE);
        let text = fs::read_to_string(unit)?;
        let line = text.lines().find_map(|l| l.strip_prefix("ExecStart="));
        let line = line
            .context("no command")?
            .replace("%h", f.p.home.to_str().unwrap());
        let mut words = line.split(' ');
        let mut child = Command::new(words.next().unwrap())
            .args(words)
            .env_clear()
            .envs([
                ("HOME", f.p.home.as_os_str()),
                ("PATH", "/usr/bin:/bin".as_ref()),
            ])
            .stdout(Stdio::piped())
            .spawn()?;
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Ok(Self(child, lines))
    }

    fn end(mut self, signal: libc::c_int) -> Result<Option<i32>> {
        // SAFETY: it is a child of this process and not reaped yet.
        ensure!(unsafe { libc::kill(self.0.id() as libc::pid_t, signal) } == 0);
        Ok(self.0.wait()?.code())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn the_installed_command_ends_when_asked_and_finishes_after_a_kill() -> Result<()> {
    let mut it = Installed::new().await?;
    // Asked to end, it ends after the call under way and leaves no lock.
    let first = Running::start(&it.f)?;
    it.purged(20).await?;
    assert_eq!(first.end(libc::SIGTERM)?, Some(0));
    let left = it.keys("builder").await?;
    assert!(left > LIVE && left < LIVE + 400, "{left}");
    assert!(it.js.get_stream("MAINT_doc_builder").await.is_err());

    // Killed as it purges, it can leave the lock with purges on their way.
    it.again().await?;
    let second = Running::start(&it.f)?;
    it.purged(1).await?;
    assert_eq!(second.end(libc::SIGKILL)?, None);
    assert!(it.keys("builder").await? > LIVE);

    // The next one goes on to the end, and then makes room for another version.
    let mut third = Running::start(&it.f)?;
    it.stage()?;
    let lines = third.1.by_ref().collect::<std::io::Result<Vec<_>>>()?;
    println!("{}", lines.join("\n"));
    assert_eq!(third.0.wait()?.code(), Some(0));
    assert!(lines.last().unwrap().contains("another version"));
    for (unit, _) in MARKERS {
        assert_eq!(it.keys(unit).await?, LIVE, "{unit}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!(" {unit}: {LIVE} keys ("))),
            "{lines:?}"
        );
    }
    Ok(())
}

/// A user manager of its own, which knows only this home's units.
struct UserManager {
    child: Child,
    run: PathBuf,
}

impl UserManager {
    fn boot(it: &Installed) -> Result<Self> {
        let scope = ["--user", "--scope", "--quiet", "true"];
        ensure!(
            Command::new("systemd-run").args(scope).status()?.success(),
            "this login has no user manager"
        );
        let (run, played) = (it.f.dir.path().join("run"), it.f.dir.path().join("played"));
        for dir in [&run, &played, &played.join("hgl-v3-sweep.service.d")] {
            DirBuilder::new().mode(0o700).create(dir)?;
        }
        // The hub runs already, as a child of the test. Its service only stands for it.
        write(
            &played.join(SERVICE),
            "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\n\
             [Install]\nWantedBy=default.target\n",
        )?;
        write(
            &played.join("hgl-v3-sweep.service.d/soon.conf"),
            "[Service]\nRestartSec=1\n",
        )?;
        for target in ["basic", "default"] {
            write(&played.join(format!("{target}.target")), "[Unit]\n")?;
        }
        for file in ["shutdown.target", "exit.target", "systemd-exit.service"] {
            fs::copy(
                Path::new("/usr/lib/systemd/user").join(file),
                played.join(file),
            )?;
        }
        let units = it.f.p.home.join(".config/systemd/user");
        let child = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--property=Delegate=yes"])
            .args(["env", "-i", "PATH=/usr/bin:/bin"])
            .arg(format!("HOME={}", it.f.p.home.display()))
            .arg(format!("XDG_RUNTIME_DIR={}", run.display()))
            .arg(format!(
                "SYSTEMD_UNIT_PATH={}:{}",
                played.display(),
                units.display()
            ))
            .args(["/usr/lib/systemd/systemd", "--user"])
            .spawn()?;
        Ok(Self { child, run })
    }

    fn ask(&self, home: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", &self.run)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()?;
        ensure!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }
}

impl Drop for UserManager {
    fn drop(&mut self) {
        // SAFETY: systemd-run has become it, and it is not reaped yet.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

/// Nobody gives it a command: a boot starts it, and systemd starts it again after a kill.
#[tokio::test]
#[ignore = "needs a login with a user manager: cargo test --all-features --test \
            integration_engine systemd_starts -- --ignored"]
async fn systemd_starts_the_sweep_at_boot_and_after_a_kill() -> Result<()> {
    let mut it = Installed::new().await?;
    let paths = Paths::open(&it.f.p)?;
    // What `systemctl --user enable` makes, as apply calls it.
    let link = enabled(&paths, sweep::ROLE)?;
    let with_hub = paths.units.join(format!("{SERVICE}.wants"));
    paths.managed.mkdir(&with_hub)?;
    symlink(
        paths.unit(sweep::ROLE),
        with_hub.join(link.file_name().unwrap()),
    )?;

    let manager = UserManager::boot(&it)?;
    it.purged(120).await?;
    let ask = |args: &[&str]| manager.ask(&it.f.p.home, args);
    let show = |what: &str| ask(&["show", "-P", what, sweep::SERVICE]);
    assert_eq!(show("TimeoutStopUSec")?, "10min");
    let pid = show("MainPID")?;
    ask(&["kill", "--signal=KILL", sweep::SERVICE])?;
    // The next process takes the lock over and goes on with the other bucket.
    it.later.next().await.context("the hub ended")?;
    assert_eq!(it.keys("builder").await?, LIVE);
    let ask = |args: &[&str]| manager.ask(&it.f.p.home, args);
    let show = |what: &str| ask(&["show", "-P", what, sweep::SERVICE]);
    assert_ne!(show("MainPID")?, pid);
    assert_eq!(show("NRestarts")?, "1");

    // It goes and comes with the hub.
    ask(&["stop", SERVICE])?;
    assert_eq!(show("ActiveState")?, "inactive");
    ask(&["start", SERVICE])?;
    assert_eq!(show("ActiveState")?, "active");
    Ok(())
}
