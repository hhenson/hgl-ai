//! The real helper verbs below the sudo boundary. The only launchd targets
//! are two fresh labels in the invoking user's domain.
use super::*;
use Slot::{A, B};
use std::cell::RefCell;
use std::os::unix::net::UnixDatagram;

const CTL: &str = "/bin/launchctl";
const REQUEST: Duration = Duration::from_secs(30);
const SLEEP: &str = "/bin/sleep";

struct Login {
    mac: Mac,
    domain: String,
    labels: [String; 2],
    kills: RefCell<Vec<String>>,
}

impl System for Login {
    fn domain(&self) -> &str {
        &self.domain
    }

    fn run(&self, program: &str, args: &[&str], most: Duration) -> Result<Output> {
        let out = self.mac.run(program, args, most)?;
        if program == CTL {
            if let ["kill", "SIGKILL", target] = args
                && out.ok()
            {
                self.kills.borrow_mut().push(target.to_string());
            }
            if !out.ok() && args.first() != Some(&"print") {
                eprintln!("launchctl {args:?}: {:?} {}", out.code, out.stderr);
            }
        }
        Ok(out)
    }

    fn order(&self, _: &str, _: &[&str]) -> Result<()> {
        bail!("unexpected shutdown order")
    }

    fn now(&self) -> Duration {
        self.mac.now()
    }

    fn pause(&self) {
        self.mac.pause();
    }
}

impl Drop for Login {
    fn drop(&mut self) {
        // Independent of the journal, plist parser and the test's assertions.
        for label in &self.labels {
            let target = format!("{}/{label}", self.domain);
            let _ = self.mac.run(CTL, &["bootout", &target], REQUEST);
            let _ = self.mac.run(CTL, &["kill", "SIGKILL", &target], REQUEST);
        }
    }
}

struct Service {
    login: Login,
    place: Place,
    events: UnixDatagram,
    _dir: tempfile::TempDir,
}

impl Service {
    fn new(first: &Path, hands_over: bool) -> Result<Self> {
        // SAFETY: neither call has a precondition.
        let (uid, effective) = unsafe { (libc::getuid(), libc::geteuid()) };
        ensure!(uid != 0 && uid == effective, "run as an ordinary login");
        let mac = Mac(Instant::now());
        let domain = format!("user/{uid}");
        let probe = mac.run(CTL, &["print", &domain], REQUEST)?;
        ensure!(
            probe.ok(),
            "no usable launchd domain {domain}: {:?} {}",
            probe.code,
            probe.stderr
        );
        let id = mac.run("/usr/bin/id", &["-un"], REQUEST)?;
        ensure!(id.ok(), "cannot name the login");
        let user = account(id.stdout.trim())?;

        // Short enough for sockaddr_un, with the same spelling launchd prints.
        let dir = tempfile::Builder::new()
            .prefix("deploy-")
            .tempdir_in("/tmp")?;
        let root = dir.path().canonicalize()?;
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let prefix = format!("org.example.{}", files::name(&root)?);
        let labels = ["a", "b"].map(|s| format!("{prefix}.{s}"));
        let place = Place {
            base: root.join("helper"),
            boot: root.join("boot"),
            root,
            owner: uid,
        };
        let base = &place.base;
        let stage = place.root.join("stage");
        let binary = place.root.join("program");
        let state = base.join("private");
        let live = state.join("a");
        let new = live.join("new");
        for path in [base, &state, &live, &new, &stage, &place.boot] {
            files::private_dir(path)?;
        }
        let policy = if hands_over { "hands_over yes\n" } else { "" };
        let profile = format!(
            "deploy_user {user}\nstage {}\nbinary {}\nmanager launchd-pair\n{policy}",
            stage.display(),
            binary.display()
        );
        files::publish(&base.join("profile"), profile.as_bytes(), 0o644)?;
        fs::write(base.join("labels"), labels.join(" "))?;
        fs::write(base.join("service-user"), format!("{user} {uid}\n"))?;
        fs::write(state.join("slot"), "a\n")?;
        std::os::unix::fs::symlink("a", state.join("live"))?;
        fs::write(
            live.join("journal"),
            format!("bootstrap {} over none\n", ticket(1)),
        )?;
        fs::write(live.join("phase"), "complete\n")?;
        for path in [binary.clone(), new.join("program")] {
            files::copy(&File::open(first)?, &path, 0o755, u64::MAX)?;
        }
        for (slot, label) in [A, B].into_iter().zip(&labels) {
            let plist = base.join(format!("{}.plist", slot.letter()));
            let definition = serde_json::json!({
                "Label": label, "ProgramArguments": [binary, "86400"],
                "LimitLoadToSessionType": "Background",
                "WorkingDirectory": place.root, "RunAtLoad": true,
                "KeepAlive": {"SuccessfulExit":false}, "ExitTimeOut": 180
            });
            fs::write(&plist, serde_json::to_vec(&definition)?)?;
            let path = plist.to_str().context("invalid plist path")?;
            let out = mac.run(
                "/usr/bin/plutil",
                &["-convert", "xml1", "--", path],
                REQUEST,
            )?;
            ensure!(
                out.ok(),
                "plist conversion failed: {} {}",
                out.stdout,
                out.stderr
            );
        }
        let events = UnixDatagram::bind(place.root.join("events"))?;
        // test-sleeps: exception: hang guard for the worker's event messages
        events.set_read_timeout(Some(REQUEST))?;
        let login = Login {
            mac,
            domain,
            labels,
            kills: RefCell::default(),
        };
        {
            let unit = Unit::open(&place, &login)?;
            fs::write(new.join("digests"), unit.manifest(None)?)?;
            let pair = unit.pair()?;
            pair.boots(A)?;
            pair.up(A)?;
            pair.settled(A)?;
        }
        Ok(Self {
            login,
            place,
            events,
            _dir: dir,
        })
    }

    fn unit(&self) -> Result<Unit<'_>> {
        Unit::open(&self.place, &self.login)
    }

    fn call(&self, verb: Verb) -> Result<String> {
        run(&self.place, &self.login, verb, None)
    }

    fn install(&self, path: &Path, version: u8) -> Result<()> {
        let stage = self.place.root.join("stage");
        let program = stage.join("program");
        files::remove(&program)?;
        files::copy(&File::open(path)?, &program, 0o600, u64::MAX)?;
        fs::write(stage.join("commit"), format!("{}\n", ticket(version)))?;
        self.call(Verb::Check)?;
        let held = File::open(self.place.root.join("program"))?;
        held.try_lock()?;
        run(&self.place, &self.login, Verb::Install, Some(&held))?;
        Ok(())
    }

    fn pid(&self, slot: Slot) -> Result<i32> {
        self.unit()?.pair()?.pid(slot)?.context("missing service")
    }

    fn drain(&self, slot: Slot) -> Result<()> {
        let pid = self.pid(slot)?;
        fs::write(
            self.place.root.join("stage").join(PROVED),
            format!("{pid}\n"),
        )?;
        self.call(Verb::Drain)?;
        assert_eq!(self.call(Verb::Selection)?.trim(), slot.letter());
        assert_eq!(self.pid(slot)?, pid);
        Ok(())
    }

    // On success also verify removal. Drop covers a failed setup, error or panic.
    fn finish(&self) -> Result<()> {
        let unit = self.unit()?;
        let pair = unit.pair()?;
        ensure!(pair.end(B, |_| Ok(Some(true)))?, "could not unload B");
        ensure!(pair.idle(A)? && pair.idle(B)?, "test service left loaded");
        Ok(())
    }

    fn event(&self, expected: &[u8]) -> Result<()> {
        let mut data = [0; 32];
        let n = self
            .events
            .recv(&mut data)
            .with_context(|| format!("waiting for {expected:?}"))?;
        assert_eq!(&data[..n], expected);
        Ok(())
    }
}

fn ticket(version: u8) -> String {
    format!("{version:040x}.20261218-161000-{version:06x}")
}

pub fn rolls() -> Result<()> {
    let worker = std::env::current_exe()?;
    {
        let service = Service::new(Path::new(SLEEP), false)?;
        service.install(&worker, 2)?;
        service.call(Verb::Start(B))?;
        service.event(&service.pid(B)?.to_be_bytes())?;
        service.drain(B)?;
        service.call(Verb::Verify)?;
        service.finish()?;
    }

    let service = Service::new(&worker, true)?;
    let old = service.pid(A)?;
    service.event(&old.to_be_bytes())?;
    service.install(Path::new("/usr/bin/false"), 2)?;
    let failure = service.call(Verb::Start(B)).unwrap_err().to_string();
    ensure!(
        failure.contains("failed at its start") || failure.contains("ended right after its start"),
        "{failure}"
    );
    service.call(Verb::Rollback)?;
    assert_eq!(service.call(Verb::Abandon)?, "alone\n");
    assert_eq!(service.pid(A)?, old);

    service.install(Path::new(SLEEP), 3)?;
    {
        let unit = service.unit()?;
        let pair = unit.pair()?;
        assert_eq!(unit.version_of(&pair, old)?, Some(hash(&worker)?));
        assert!(
            !pair
                .files_of(old)?
                .contains(&files::identity(&unit.profile.binary)?)
        );
    }
    service.call(Verb::Start(B))?;
    service.drain(B)?;
    service.event(b"draining")?;
    assert_eq!(service.pid(A)?, old);
    let survivor = service.pid(B)?;
    let socket = service.place.root.join("worker");
    service.events.send_to(&[1], &socket)?;
    service.event(b"finished")?;
    service.unit()?.pair()?.gone(A)?;
    fs::remove_file(socket)?;
    service.call(Verb::Verify)?;

    service.install(&worker, 4)?;
    service.call(Verb::Start(A))?;
    service.event(&service.pid(A)?.to_be_bytes())?;
    service.call(Verb::Rollback)?;
    service.login.kills.borrow_mut().clear();
    assert_eq!(service.call(Verb::Abandon)?, "alone\n");
    let login = &service.login;
    assert_eq!(
        *login.kills.borrow(),
        [format!("{}/{}", login.domain, login.labels[0])]
    );
    assert_eq!(service.pid(B)?, survivor);
    service.call(Verb::Verify)?;
    service.finish()
}
