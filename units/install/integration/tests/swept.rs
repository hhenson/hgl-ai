//! The sweep as apply installs it, on a live hub: the command of its own unit as a process
//! that ends and is started again, and the unit in the hands of a user manager.
use super::{
    first::{Beside, Port, port, said},
    *,
};
use async_nats::{Client, Subscriber, jetstream::Context as Jetstream};
use std::{
    os::{
        linux::net::SocketAddrExt as _,
        unix::net::{SocketAddr, UnixDatagram},
    },
    process::{Child as Process, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader, Lines},
    process::{Child, ChildStdout, Command},
};

const LIVE: u64 = 3;
/// Four seconds of purges at the default pace, and a few in another bucket.
const MARKERS: [(&str, u64); 2] = [("builder", 400), ("state", 20)];
/// Each purge of the first bucket that somebody asks the hub for.
const PURGE: &str = "$JS.API.STREAM.PURGE.KV_doc_builder";
/// The lock of the other bucket, which is taken once the first is finished.
const LATER: &str = "$JS.API.STREAM.CREATE.MAINT_doc_state";

/// What comes, or an error where nothing does: no wait here is without an end.
async fn soon<T>(what: &str, it: impl Future<Output = T>) -> Result<T> {
    // test-sleeps: exception: guard a hang. What `it` waits for is the condition.
    let out = tokio::time::timeout(Duration::from_secs(60), it).await;
    out.with_context(|| format!("waited 60 s for {what}"))
}

async fn asked(of: &mut Subscriber, times: usize) -> Result<()> {
    for _ in 0..times {
        let next = soon("a request to the hub", of.next()).await?;
        next.context("the hub ended")?;
    }
    Ok(())
}

/// Until a start of the sweep has gone over the `state` bucket, which it writes to its log.
/// `from` is the length of the log before that start, so a line that came first is read too.
async fn swept(log: &Path, from: u64) -> Result<()> {
    let mut tail = Command::new("tail")
        .arg(format!("--bytes=+{}", from + 1))
        .arg("--follow")
        .arg(log)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(tail.stdout.take().unwrap()).lines();
    let line = format!(" state: {LIVE} keys (");
    soon("the sweep's line on state", async {
        while let Some(next) = lines.next_line().await? {
            if next.contains(&line) {
                return Ok(());
            }
        }
        anyhow::bail!("the log is not followed any more")
    })
    .await?
}

/// The hub that apply made, as its administrator.
struct Admin {
    client: Client,
    js: Jetstream,
}

impl Admin {
    async fn of(p: &Profile) -> Result<Self> {
        let file = p.home.join(".local/share/hgl-v3/nats/admin.cred");
        let seed = Credential::parse(&fs::read_to_string(file)?).unwrap();
        let client = async_nats::ConnectOptions::new().nkey(seed.keypair().seed()?);
        let client = client.connect(p.url()).await?;
        let js = async_nats::jetstream::new(client.clone());
        Ok(Self { client, js })
    }

    async fn mark(&self) -> Result<()> {
        for (unit, markers) in MARKERS {
            let bucket = hgl_ai_kit::hub::nats::bucket(unit);
            let store = self.js.get_key_value(bucket).await?;
            for i in 0..markers {
                store.put(format!("old.{i}"), "x".into()).await?;
                store.purge(format!("old.{i}")).await?;
            }
            for i in 0..LIVE {
                store.put(format!("live.{i}"), "x".into()).await?;
            }
        }
        Ok(())
    }

    /// The requests on `subject` from now on.
    async fn requests(&self, subject: &'static str) -> Result<Subscriber> {
        let requests = self.client.subscribe(subject).await?;
        self.client.flush().await?;
        Ok(requests)
    }

    async fn keys(&self, unit: &str) -> Result<u64> {
        let stream = self.js.get_stream(format!("KV_doc_{unit}")).await?;
        Ok(stream.cached_info().state.subjects_count)
    }
}

/// Put the program in its place as a stage does, which gives it another inode.
fn stage(p: &Profile) -> Result<()> {
    let bin = p.home.join(".local/share/hgl-v3/bin");
    let next = bin.join("next");
    fs::copy(env!("CARGO_BIN_EXE_hgl-ai-install-fixture"), &next)?;
    fs::set_permissions(&next, fs::Permissions::from_mode(0o700))?;
    Ok(fs::rename(&next, bin.join("install"))?)
}

/// The process of the unit, which does not outlive the test.
struct Running(Child, Lines<BufReader<ChildStdout>>);

impl Running {
    /// As systemd starts it, by the unit's own line.
    fn start(p: &Profile) -> Result<Self> {
        let text = fs::read_to_string(Paths::open(p)?.unit(sweep::ROLE))?;
        let line = text.lines().find_map(|l| l.strip_prefix("ExecStart="));
        let line = line.context("no command")?;
        let line = line.replace("%h", p.home.to_str().unwrap());
        let mut words = line.split(' ');
        let mut child = Command::new(words.next().unwrap())
            .args(words)
            .env_clear()
            .env("HOME", &p.home)
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Ok(Self(child, lines))
    }

    async fn end(mut self, signal: libc::c_int) -> Result<Option<i32>> {
        let id = self.0.id().context("it has ended")?;
        // SAFETY: it is a child of this process and not reaped yet.
        ensure!(unsafe { libc::kill(id as libc::pid_t, signal) } == 0);
        Ok(soon("the end of the process", self.0.wait()).await??.code())
    }
}

#[tokio::test]
async fn the_installed_command_ends_when_asked_and_finishes_after_a_kill() -> Result<()> {
    let f = Beside::with(hub::contracts()?, &[]).await?;
    let hub = Admin::of(&f.p).await?;
    hub.mark().await?;
    stage(&f.p)?;
    // Asked to end, it ends after the call under way and leaves no lock.
    let mut purges = hub.requests(PURGE).await?;
    let first = Running::start(&f.p)?;
    asked(&mut purges, 20).await?;
    assert_eq!(first.end(libc::SIGTERM).await?, Some(0));
    let left = hub.keys("builder").await?;
    assert!(left > LIVE && left < LIVE + 400, "{left}");
    assert!(hub.js.get_stream("MAINT_doc_builder").await.is_err());

    // Killed as it purges, it can leave the lock with purges on their way.
    let mut purges = hub.requests(PURGE).await?;
    let second = Running::start(&f.p)?;
    asked(&mut purges, 1).await?;
    assert_eq!(second.end(libc::SIGKILL).await?, None);
    assert!(hub.keys("builder").await? > LIVE);

    // The next one goes on to the end, and then makes room for another version. That comes
    // once it purges, so it knows by then which program it is.
    let mut purges = hub.requests(PURGE).await?;
    let mut third = Running::start(&f.p)?;
    asked(&mut purges, 1).await?;
    stage(&f.p)?;
    let mut lines = vec![];
    while let Some(line) = soon("its next line", third.1.next_line()).await?? {
        println!("{line}");
        lines.push(line);
    }
    let end = soon("the end of the process", third.0.wait()).await??;
    assert_eq!(end.code(), Some(0));
    assert!(lines.last().unwrap().contains("another version"));
    for (unit, _) in MARKERS {
        assert_eq!(hub.keys(unit).await?, LIVE, "{unit}");
        let line = format!(" {unit}: {LIVE} keys (");
        assert!(lines.iter().any(|l| l.contains(&line)), "{lines:?}");
    }
    Ok(())
}

/// A user manager of its own, which knows the units of this home alone. Apply works with it
/// as with a login's.
struct UserManager<'a> {
    p: &'a Profile,
    server: PathBuf,
    /// With its `run` directory and the units of the login itself.
    dir: &'a Path,
    systemd: Process,
}

impl<'a> UserManager<'a> {
    /// What every login has, and a shorter pause before the sweep is started again.
    fn login(dir: &Path) -> Result<()> {
        for name in ["run", "login", "login/hgl-v3-sweep.service.d"] {
            DirBuilder::new().mode(0o700).create(dir.join(name))?;
        }
        let units = dir.join("login");
        write(
            &units.join("hgl-v3-sweep.service.d/soon.conf"),
            "[Unit]\nStartLimitIntervalSec=0\n[Service]\nRestartSec=1\n",
        )?;
        write(&units.join("basic.target"), "[Unit]\n")?;
        write(
            &units.join("default.target"),
            "[Unit]\nRequires=basic.target\nAfter=basic.target\n",
        )?;
        for file in ["shutdown.target", "exit.target", "systemd-exit.service"] {
            let of_systemd = Path::new("/usr/lib/systemd/user").join(file);
            fs::copy(of_systemd, units.join(file))?;
        }
        Ok(())
    }

    /// As a login or a boot starts it. It says itself when it is up.
    fn boot(p: &'a Profile, server: PathBuf, dir: &'a Path) -> Result<Self> {
        // An abstract name, as a path can be longer than a socket may have.
        let up = dir.file_name().unwrap().to_str().unwrap();
        let socket = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(up)?)?;
        socket.set_read_timeout(Some(Duration::from_secs(60)))?;
        let (run, login) = (dir.join("run"), dir.join("login"));
        let units = p.home.join(".config/systemd/user");
        let path = format!("{}:{}", login.display(), units.display());
        let systemd = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--property=Delegate=yes"])
            .args(["env", "-i", "PATH=/usr/bin:/bin"])
            .arg(format!("HOME={}", p.home.display()))
            .arg(format!("XDG_RUNTIME_DIR={}", run.display()))
            .arg(format!("NOTIFY_SOCKET=@{up}"))
            .arg(format!("SYSTEMD_UNIT_PATH={path}"))
            .args(["/usr/lib/systemd/systemd", "--user"])
            .spawn()?;
        let it = Self {
            p,
            server,
            dir,
            systemd,
        };
        let mut said = [0; 4096];
        loop {
            let size = socket.recv(&mut said);
            let size = size.context("no user manager came up")?;
            let said = String::from_utf8_lossy(&said[..size]);
            if said.lines().any(|line| line == "READY=1") {
                return Ok(it);
            }
        }
    }

    fn show(&self, unit: &str, what: &str) -> Result<String> {
        self.control(&["show", "-P", what, unit])
    }
}

impl Drop for UserManager<'_> {
    /// It ends its services first.
    fn drop(&mut self) {
        // SAFETY: systemd-run has become it, and it is not reaped yet.
        unsafe { libc::kill(self.systemd.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.systemd.wait();
    }
}

impl Manager for UserManager<'_> {
    fn control(&self, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "--no-ask-password", "--no-pager"])
            .args(args)
            .env("HOME", &self.p.home)
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()?;
        let why = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "{args:?}: {why}");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }
    fn server(&self) -> &Path {
        &self.server
    }
    fn url(&self) -> String {
        self.p.url()
    }
    fn inspect(&self, paths: &Paths, _: bool) -> Result<Option<u32>> {
        paths.managed.check_store(&paths.root)?;
        if !paths.unit(HUB).exists() {
            return Ok(None);
        }
        let pid = self.show(SERVICE, "MainPID")?.parse().unwrap_or(0);
        Ok(Some(pid).filter(|pid| *pid != 0))
    }
    fn busy(&self) -> Vec<String> {
        vec![]
    }
    fn capacity(&self, _: &Paths, _: u64, _: u64) -> Result<()> {
        Ok(())
    }
    fn health(&self, paths: &Paths) -> Result<()> {
        crate::linux::health(self.p, paths)
    }
    fn live_limits_match(&self, p: &Profile, paths: &Paths) -> Result<bool> {
        crate::linux::live_limits_match(p, paths)
    }
    fn loaded(&self) -> Result<String> {
        crate::linux::loaded(self.p)
    }
}

/// From apply on nobody gives the sweep a command: the manager starts it once its program is
/// staged, after a kill, with the hub and at a boot. It needs `systemd-run --user`, which the
/// tester's profile refuses a step, so only the integration tier runs it.
#[tokio::test]
async fn a_user_manager_starts_the_sweep_after_apply_a_kill_and_a_boot() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let ports: [Port; 2] = [port()?, port()?];
    [p.client, p.monitor] = [ports[0].0, ports[1].0];
    p.account = said("id", "-un")?;
    p.machine = said("uname", "-n")?;
    UserManager::login(dir.path())?;
    let manager = UserManager::boot(&p, server.clone(), dir.path())?;
    run(&p, &manager, Mode::Apply).await?;
    for (unit, enabled) in [(SERVICE, "enabled"), (sweep::SERVICE, "enabled")] {
        assert_eq!(manager.show(unit, "UnitFileState")?, enabled, "{unit}");
    }
    let file = manager.show(sweep::SERVICE, "FragmentPath")?;
    assert_eq!(Path::new(&file), paths.unit(sweep::ROLE));
    assert_eq!(manager.show(sweep::SERVICE, "TimeoutStopUSec")?, "10min");

    // The program comes after apply.
    let hub = Admin::of(&p).await?;
    hub.mark().await?;
    let mut before = vec![];
    for (unit, _) in MARKERS {
        before.push(hub.keys(unit).await?);
    }
    let mut later = hub.requests(LATER).await?;
    let mut purges = hub.requests(PURGE).await?;
    stage(&p)?;
    asked(&mut purges, 1).await?;
    let pid = manager.show(sweep::SERVICE, "MainPID")?;
    manager.control(&["kill", "--signal=KILL", sweep::SERVICE])?;
    asked(&mut later, 1).await?;
    assert_eq!(hub.keys("builder").await?, LIVE);
    let next = manager.show(sweep::SERVICE, "MainPID")?;
    assert!(next != pid && next != "0", "{pid} {next}");

    // It ends before the hub, after the call under way, and comes back with it.
    manager.control(&["stop", SERVICE])?;
    assert_eq!(manager.show(sweep::SERVICE, "ActiveState")?, "inactive");
    assert_eq!(manager.show(sweep::SERVICE, "Result")?, "success");
    let log = p.home.join(".local/state/hgl-v3/logs/sweep.log");
    let ended = fs::metadata(&log)?.len();
    manager.control(&["start", SERVICE])?;
    swept(&log, ended).await?;
    drop(manager);

    // A boot starts both.
    let ended = fs::metadata(&log)?.len();
    let manager = UserManager::boot(&p, server, dir.path())?;
    manager.control(&["is-system-running", "--wait"])?;
    swept(&log, ended).await?;
    let hub = Admin::of(&p).await?;
    for unit in [SERVICE, sweep::SERVICE] {
        assert_eq!(manager.show(unit, "ActiveState")?, "active", "{unit}");
    }
    for ((unit, _), before) in MARKERS.into_iter().zip(before) {
        println!(
            "{unit}: {before} keys before, {} after",
            hub.keys(unit).await?
        );
    }
    println!("{}", fs::read_to_string(&log)?);
    assert_eq!(hub.keys("builder").await?, LIVE);
    Ok(())
}
