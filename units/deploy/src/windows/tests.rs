use super::files::Program;
use super::*;
use crate::slots::Slot::{A, B};
use hgl_ai_kit::Up;
use sha2::{Digest as _, Sha256};
use std::fs;
use std::sync::Mutex;

const V1: &str = "1111111111111111111111111111111111111111.20261201-000000-000001";
const V2: &str = "2222222222222222222222222222222222222222.20261202-000000-000002";
const V3: &str = "3333333333333333333333333333333333333333.20261203-000000-000003";

/// A program is a file with its release as text.
fn sum(release: &str) -> String {
    hex::encode(Sha256::digest(release))
}

/// What a program does once it is started.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Windows does not even start it.
    Refused,
    Crashes,
    Hangs,
    FailsACheck,
    /// It runs and takes no request.
    Silent,
    /// It gets healthy, and Windows starts it again right after.
    Restarts,
    /// The same, and its last answer is a good one.
    AnswersAndRestarts,
    AnswersAndEnds,
    /// It ends by itself after one more look at it.
    AnswersAndEndsLater,
    /// Its good answer comes after the time for it.
    AnswersLate,
}

struct Svc {
    state: State,
    process: Option<Process>,
    /// The program that the process was started from.
    runs: String,
    failed: bool,
    startup: Startup,
    /// Windows will start it again after a crash, unless it is disabled then.
    recovers: bool,
}

impl Inner {
    fn way(&self, slot: Slot, release: &str) -> Option<Way> {
        let way = self.ways.iter().find(|(of, _)| *of == release);
        way.filter(|_| self.only.is_none_or(|only| only == slot))
            .map(|(_, way)| *way)
    }
}

struct Inner {
    slots: [Svc; 2],
    ups: Vec<Up>,
    pids: u32,
    ways: Vec<(&'static str, Way)>,
    /// The ways hold for this slot alone.
    only: Option<Slot>,
    away: bool,
    /// The hub does not even refuse.
    stalls: bool,
    /// Another service holds up the service manager, so each start ends with a timeout.
    held_up: bool,
    /// After this many looks at it an old process has done its work.
    drains: Option<usize>,
    /// So many looks later the slot has ended.
    ends: Option<(Slot, usize)>,
    /// The service manager does not say how a service is.
    mute: bool,
    /// The service manager does not change how a service starts.
    fixed: bool,
    /// Who takes the next request.
    turn: usize,
    log: Vec<String>,
}

/// A host with a played service manager and hub, and real files.
struct World {
    dir: tempfile::TempDir,
    began: tokio::time::Instant,
    inner: Mutex<Inner>,
}

impl World {
    /// As the setup leaves it.
    fn empty() -> Self {
        let idle = || Svc {
            state: State::Stopped,
            process: None,
            runs: String::new(),
            failed: false,
            startup: Startup::Never,
            recovers: false,
        };
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
            began: tokio::time::Instant::now(),
            inner: Mutex::new(Inner {
                slots: [idle(), idle()],
                ups: vec![],
                pids: 100,
                ways: vec![],
                only: None,
                away: false,
                stalls: false,
                held_up: false,
                drains: None,
                ends: None,
                mute: false,
                fixed: false,
                turn: 0,
                log: vec![],
            }),
        };
        for slot in ["a", "b"] {
            fs::create_dir(world.path(slot)).unwrap();
        }
        fs::write(world.path("journal"), "a\n").unwrap();
        world
    }

    /// Slot a is in charge with `V2`, and `V1` was before it.
    fn new() -> Self {
        let world = Self::empty();
        world.proved(A, V2);
        world.proved(B, V1);
        world.inner.lock().unwrap().slots[0].startup = Startup::Boot;
        world.start("unit-a").unwrap();
        world
    }

    fn proved(&self, slot: Slot, release: &str) {
        let (file, files) = (self.package(release), self.files().unwrap());
        files.stage(slot, &file, &sum(release)).unwrap();
        files.put(slot, release, &sum(release)).unwrap();
        let noted = files.noted(slot).unwrap().unwrap();
        let mark = Mark::Proved;
        files.note(slot, &Program { mark, ..noted }).unwrap();
    }

    fn with(way: Way, release: &'static str) -> Self {
        let world = Self::new();
        world.inner.lock().unwrap().ways.push((release, way));
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn files(&self) -> Result<Files> {
        Files::open(self.dir.path(), "unit.exe")
    }

    fn config(&self) -> Config {
        Config {
            root: self.dir.path().into(),
            program: "unit.exe".into(),
            a: "unit-a".into(),
            b: "unit-b".into(),
            healthy_seconds: 30,
            ask_seconds: 1,
        }
    }

    fn pair(&self) -> Pair<'_> {
        Pair::open(&self.config(), self, self).unwrap()
    }

    fn package(&self, release: &str) -> PathBuf {
        let path = self.path("package.exe");
        fs::write(&path, release).unwrap();
        path
    }

    async fn roll(&self, release: &str) -> Result<Done> {
        let file = self.package(release);
        let digest = sum(release);
        let verb = Verb::Roll {
            release,
            file: &file,
            digest: &digest,
        };
        self.call(verb).await
    }

    async fn call(&self, verb: Verb<'_>) -> Result<Done> {
        call("unit", verb, &self.config(), self, self).await
    }

    async fn look(&self) -> (Seen, Look) {
        self.pair().look().await.unwrap()
    }

    fn pid(&self, slot: Slot) -> Option<u32> {
        let inner = self.inner.lock().unwrap();
        inner.slots[at(slot)].process.map(|p| p.pid)
    }

    fn startup(&self, slot: Slot) -> Startup {
        self.inner.lock().unwrap().slots[at(slot)].startup
    }

    /// The process that was told to stop has done its work.
    fn drained(&self, slot: Slot) {
        let mut inner = self.inner.lock().unwrap();
        let svc = &mut inner.slots[at(slot)];
        assert_eq!(svc.state, State::Stopping);
        (svc.state, svc.process) = (State::Stopped, None);
    }

    /// The restart delay after a crash is over.
    fn recover(&self, slot: Slot) {
        let starts = {
            let svc = &self.inner.lock().unwrap().slots[at(slot)];
            svc.recovers && svc.state == State::Stopped && svc.startup != Startup::Never
        };
        if starts {
            self.start(["unit-a", "unit-b"][at(slot)]).unwrap();
        }
    }

    fn reboot(&self) {
        let mut inner = self.inner.lock().unwrap();
        let mut boots = vec![];
        for (svc, name) in inner.slots.iter_mut().zip(["unit-a", "unit-b"]) {
            (svc.state, svc.process, svc.failed) = (State::Stopped, None, false);
            svc.recovers = false;
            if svc.startup == Startup::Boot {
                boots.push(name);
            }
        }
        drop(inner);
        for name in boots {
            // One without a program does not start.
            let _ = self.start(name);
        }
    }

    async fn stalled(&self) {
        if self.inner.lock().unwrap().stalls {
            std::future::pending::<()>().await;
        }
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().log)
    }
}

fn index(service: &str) -> usize {
    match service {
        "unit-a" => 0,
        "unit-b" => 1,
        other => panic!("{other}"),
    }
}

impl Manager for World {
    fn status(&self, service: &str, program: &Path) -> Result<Status> {
        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;
        ensure!(!inner.mute, "the service manager does not answer");
        let svc = &mut inner.slots[index(service)];
        if let Some((slot, looks)) = &mut inner.ends
            && at(*slot) == index(service)
        {
            if *looks == 0 {
                (svc.state, svc.process, svc.failed) = (State::Stopped, None, true);
                inner.ends = None;
            } else {
                *looks -= 1;
            }
        }
        if let Some(looks) = &mut inner.drains
            && svc.state == State::Stopping
        {
            *looks = looks.saturating_sub(1);
            if *looks == 0 {
                (svc.state, svc.process) = (State::Stopped, None);
            }
        }
        assert_eq!(
            program,
            self.path(["a", "b"][index(service)]).join("unit.exe")
        );
        Ok(Status {
            state: svc.state,
            process: svc.process,
            failed: svc.failed,
            startup: svc.startup,
            command: format!("\"{}\" serve --service", program.display()),
            account: r".\unit".into(),
            own: true,
        })
    }

    fn set_startup(&self, service: &str, startup: Startup) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        ensure!(!inner.fixed, "cannot set the start of {service}");
        inner.log.push(format!("{service} {startup:?}"));
        inner.slots[index(service)].startup = startup;
        Ok(())
    }

    fn start(&self, service: &str) -> Result<Started> {
        let program = self.path(["a", "b"][index(service)]).join("unit.exe");
        let release = fs::read_to_string(program)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.held_up {
            return Ok(Started::of(std::io::Error::from_raw_os_error(1053))?);
        }
        inner.log.push(format!("{service} start"));
        inner.pids += 1;
        let process = Process {
            pid: inner.pids,
            began: self.now(),
        };
        let way = inner.way([A, B][index(service)], &release);
        let svc = &mut inner.slots[index(service)];
        if svc.state != State::Stopped {
            return Ok(Started::Yes);
        }
        if way == Some(Way::Refused) {
            return Ok(Started::of(std::io::Error::from_raw_os_error(1069))?);
        }
        if svc.startup == Startup::Never {
            return Ok(Started::of(std::io::Error::from_raw_os_error(1058))?);
        }
        (svc.runs, svc.failed) = (release.clone(), way == Some(Way::Crashes));
        svc.recovers = svc.failed;
        (svc.state, svc.process) = match way {
            Some(Way::Crashes) => (State::Stopped, None),
            Some(Way::Hangs) => (State::Starting, Some(process)),
            _ => (State::Running, Some(process)),
        };
        if svc.state == State::Running {
            let up = up(&release, process);
            inner.ups.push(up);
        }
        Ok(Started::Yes)
    }

    fn stop(&self, service: &str) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.log.push(format!("{service} stop"));
        let svc = &mut inner.slots[index(service)];
        if svc.state == State::Running {
            svc.state = State::Stopping;
        }
        Ok(())
    }

    fn kill(&self, service: &str, _: &Path) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.log.push(format!("{service} kill"));
        let svc = &mut inner.slots[index(service)];
        if svc.process.take().is_some() {
            // Windows would start it again, and nobody would stop it.
            assert_eq!(svc.startup, Startup::Never);
            (svc.state, svc.failed, svc.recovers) = (State::Stopped, true, true);
        }
        Ok(())
    }
}

fn up(release: &str, process: Process) -> Up {
    Up {
        running_version: "0.1.0".into(),
        boot: String::new(),
        boot_id: None,
        host: None,
        running_commit: Some(release[..40].into()),
        started_at: String::new(),
        id: format!("i-{}", process.pid),
        pid: process.pid,
    }
}

#[async_trait::async_trait]
impl Evidence for World {
    fn now(&self) -> Time {
        let start = "2026-12-31T00:00:00Z".parse::<Time>().unwrap();
        start + self.began.elapsed()
    }

    async fn tail(&self) -> Result<Place> {
        self.stalled().await;
        let inner = self.inner.lock().unwrap();
        gone(&inner)?;
        Ok(Place::new("EVT", inner.ups.len() as u64))
    }

    async fn up(&self, since: &mut Place, of: Process) -> Result<Option<Up>> {
        self.stalled().await;
        let inner = self.inner.lock().unwrap();
        gone(&inner)?;
        let new = inner.ups.iter().skip(since.seq as usize);
        Ok(new.clone().find(|up| up.pid == of.pid).cloned())
    }

    async fn health(&self, _: Duration) -> Result<Option<Said>> {
        self.stalled().await;
        let (answer, way, slot) = {
            let mut inner = self.inner.lock().unwrap();
            gone(&inner)?;
            inner.turn += 1;
            let turn = inner.turn;
            let live = |slot: &Slot| {
                let svc = &inner.slots[at(*slot)];
                let takes = inner.way(*slot, &svc.runs) != Some(Way::Silent);
                takes && matches!(svc.state, State::Running | State::Stopping)
            };
            let live: Vec<_> = [A, B].into_iter().filter(live).collect();
            if live.is_empty() {
                return Ok(None);
            }
            let slot = live[turn % live.len()];
            let svc = &inner.slots[at(slot)];
            let way = inner.way(slot, &svc.runs);
            let level = match way {
                Some(Way::FailsACheck) => "fail",
                _ => "ok",
            };
            let said: Said = serde_json::from_value(json!({
                "id": format!("i-{}", svc.process.unwrap().pid),
                "running_commit": svc.runs[..40],
                "checks": [{"name": "disk", "level": level}],
            }))?;
            (said, way, slot)
        };
        if way == Some(Way::AnswersLate) {
            tokio::time::advance(Duration::from_secs(31)).await;
        }
        if way == Some(Way::AnswersAndEndsLater) {
            self.inner.lock().unwrap().ends = Some((slot, 1));
        }
        let restarts = [Some(Way::Restarts), Some(Way::AnswersAndRestarts)].contains(&way);
        if restarts || way == Some(Way::AnswersAndEnds) {
            let svc = &mut self.inner.lock().unwrap().slots[at(slot)];
            (svc.state, svc.process) = (State::Stopped, None);
            (svc.failed, svc.recovers) = (true, restarts);
        }
        self.recover(slot);
        // The first ends before it answers.
        Ok((way != Some(Way::Restarts)).then_some(answer))
    }
}

/// As `mend` asks in a switch to slot b.
fn in_the_switch() -> Ask {
    let failed = vec![Step::Boots(B, false), Step::Journal(Selection::Failed(B))];
    Ask { slot: B, failed }
}

/// A `roll` of `V3` into the slot `new`, up to the word `switch`.
async fn switching(world: &World, new: Slot) -> Pair<'_> {
    let mut pair = world.pair();
    let file = world.package(V3);
    pair.files.stage(new, &file, &sum(V3)).unwrap();
    pair.digest = Some(sum(V3));
    let plan = pair::roll(&pair.seen().await.unwrap(), V3).unwrap();
    pair.steps(&plan.steps).await.unwrap();
    let rest = pair.ask(&plan.asks.unwrap()).await.unwrap();
    let switch = Step::Journal(Selection::Switching(new));
    let cut = rest.iter().position(|s| *s == switch).unwrap();
    pair.steps(&rest[..=cut]).await.unwrap();
    pair
}

/// Do a command up to its cut: that many steps, and the word on health counts as one. What it
/// did last, or None if the command is over by then.
async fn cut_off(pair: &mut Pair<'_>, plan: &Plan, cut: usize) -> Option<String> {
    let first = plan.steps.len();
    pair.steps(&plan.steps[..cut.min(first)]).await.unwrap();
    if cut <= first {
        return Some(format!("{:?}", plan.steps[cut - 1]));
    }
    let rest = pair.ask(plan.asks.as_ref()?).await.unwrap();
    let cut = cut - first - 1;
    if cut >= rest.len() {
        return None;
    }
    pair.steps(&rest[..cut]).await.unwrap();
    let last = cut.checked_sub(1).map(|last| format!("{:?}", rest[last]));
    Some(last.unwrap_or("good health".into()))
}

fn gone(inner: &Inner) -> Result<()> {
    if inner.away {
        let (url, reason) = ("nats://hub".into(), "no route".into());
        return Err(HubError::Unreachable { url, reason }.into());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_roll_is_one_command() {
    let world = World::new();
    world.log();
    let done = world.roll(V3).await.unwrap();
    let want = [
        "unit-b Demand",
        "unit-b start",
        "unit-b Boot",
        "unit-a stop",
        "unit-a Never",
    ];
    assert_eq!(world.log(), want);
    let value = done.value;
    assert_eq!(value["in_charge"], "b");
    assert_eq!(
        (&value["before"], &value["ending"]),
        (&json!(V2), &json!("a"))
    );
    assert_eq!(value["needs"], "nothing");
    let b = json!({"release": V3, "mark": "proved", "service": "runs", "boots": true, "health": "good"});
    assert_eq!(value["b"], b);
    assert!(done.text.contains("slot a: not in charge"), "{}", done.text);
    assert_eq!(fs::read_to_string(world.path("journal")).unwrap(), "b\n");
    // The old process still works.
    let e = world.roll(V1).await.unwrap_err();
    assert!(e.to_string().contains("still finishes its work"), "{e:#}");
    world.drained(A);
    world.roll(V1).await.unwrap();
    assert_eq!(world.look().await.1.in_charge, Some(A));
}

/// The setup makes the services, the directories and the journal, and no program.
#[tokio::test(start_paused = true)]
async fn the_first_version_of_a_pair_is_a_roll_too() {
    let world = World::empty();
    assert_eq!(world.look().await.1.needs, Needs::Roll);
    let done = world.roll(V1).await.unwrap();
    assert_eq!(done.value["in_charge"], "b");
    assert_eq!(done.value["a"]["release"], json!(null));
    world.roll(V2).await.unwrap();
    let look = world.look().await.1;
    assert_eq!(
        (look.in_charge, look.before.as_deref()),
        (Some(A), Some(V1))
    );
    // One that fails leaves the pair as it was.
    let world = World::empty();
    world.inner.lock().unwrap().ways.push((V1, Way::Crashes));
    assert!(world.roll(V1).await.is_err());
    assert_eq!(world.look().await.1.needs, Needs::Roll);
    world.roll(V2).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_file_with_another_digest_changes_nothing() {
    let world = World::new();
    world.log();
    let file = world.package("something else");
    for (release, digest, why) in [
        (V3, sum(V3), "has the SHA-256"),
        (V3, "12".into(), "64 hexadecimal digits"),
        ("v3", sum(V3), "COMMIT.BUILD"),
        // The idle slot has it already.
        (V1, sum(V3), "another SHA-256"),
    ] {
        let verb = Verb::Roll {
            release,
            file: &file,
            digest: &digest,
        };
        let e = world.call(verb).await.unwrap_err();
        assert!(format!("{e:#}").contains(why), "{e:#}");
        assert!(world.log().is_empty());
        let (seen, look) = world.look().await;
        assert_eq!(look.needs, Needs::Nothing);
        assert_eq!(look.before.as_deref(), Some(V1));
        assert_eq!(seen.journal, Some(Selection::Active(A)));
        assert!(!world.path("b/unit.exe.new").exists());
    }
}

/// The old process never stops to serve, and the next roll is possible at once.
#[tokio::test(start_paused = true)]
async fn a_version_that_does_not_get_healthy_goes_by_itself() {
    for (way, why) in [
        (Way::Refused, "Windows does not start it"),
        (Way::Crashes, "it ended"),
        (Way::Hangs, "does not report that it runs"),
        (Way::FailsACheck, "its check disk fails"),
        (Way::Restarts, "Windows started it again"),
        (Way::AnswersAndRestarts, "Windows started it again"),
        (Way::AnswersAndEnds, "it ended"),
        // The look at the pair still finds it, and the switch does not come.
        (Way::AnswersAndEndsLater, "it ended"),
        (Way::AnswersLate, "too late"),
    ] {
        let world = World::with(way, V3);
        let old = world.pid(A);
        let e = world.roll(V3).await.unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains(why) && text.contains("is mended"), "{text}");
        assert_eq!(world.pid(A), old);
        assert_eq!((world.pid(B), world.startup(B)), (None, Startup::Never));
        assert!(!world.path("b/unit.exe").exists());
        let (seen, look) = world.look().await;
        assert_eq!((look.in_charge, look.needs), (Some(A), Needs::Nothing));
        assert_eq!(seen.b.release, None);
        world.roll(V1).await.unwrap();
    }
}

/// A version that is good would go back otherwise, only as the old process was quicker.
#[tokio::test(start_paused = true)]
async fn silence_is_bad_after_its_time_and_answers_of_the_other_process_are_not() {
    let world = World::new();
    world.roll(V3).await.unwrap();
    world.inner.lock().unwrap().ways.push((V3, Way::Silent));
    tokio::time::advance(Duration::from_secs(29)).await;
    assert_eq!(world.look().await.0.b.health, Health::Unknown);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(world.look().await.0.b.health, Health::Unknown);
    world.drained(A);
    let (seen, look) = world.look().await;
    assert_eq!((seen.b.health, look.needs), (Health::Bad, Needs::Back));
    world.call(Verb::Back).await.unwrap();
    assert_eq!(world.look().await.1.needs, Needs::Nothing);
}

#[tokio::test(start_paused = true)]
async fn a_program_of_another_commit_than_the_release_is_refused() {
    let world = World::new();
    let file = world.package(V3);
    // The digest is right, and the release is not.
    let release = V3.replace('3', "4");
    let digest = sum(V3);
    let verb = Verb::Roll {
        release: &release,
        file: &file,
        digest: &digest,
    };
    let e = world.call(verb).await.unwrap_err();
    assert!(format!("{e:#}").contains("its program is of 3333"), "{e:#}");
    assert_eq!(world.look().await.1.in_charge, Some(A));
}

#[tokio::test(start_paused = true)]
async fn back_is_one_command_and_leaves_an_old_process_alone() {
    let world = World::new();
    world.call(Verb::Back).await.unwrap();
    let (seen, look) = world.look().await;
    assert_eq!(look.in_charge, Some(B));
    assert_eq!(seen.b.release.as_deref(), Some(V1));
    // Slot a still works. The version of slot b was wrong too.
    let old = world.pid(A);
    let done = world.call(Verb::Back).await.unwrap();
    assert_eq!(done.value["in_charge"], "b");
    assert_eq!(done.value["b"]["release"], V2);
    // Two processes of one version: only the instance tells them apart.
    assert_eq!(done.value["b"]["health"], "good");
    assert_eq!(world.pid(A), old);
    assert_eq!(world.look().await.1.ending, Some(A));
}

#[tokio::test(start_paused = true)]
async fn each_cut_of_a_command_is_mended_by_one_command() {
    enum What {
        Roll,
        Back,
        BackBesideOld,
    }
    for what in [What::Roll, What::Back, What::BackBesideOld] {
        for reboot in [false, true] {
            for cut in 1.. {
                let world = World::new();
                if let What::BackBesideOld = what {
                    world.roll(V3).await.unwrap();
                }
                let mut pair = world.pair();
                let seen = pair.seen().await.unwrap();
                let plan = match what {
                    What::Roll => pair::roll(&seen, V3).unwrap(),
                    _ => pair::back(&seen).unwrap(),
                };
                if let What::Roll = what {
                    let file = world.package(V3);
                    pair.files.stage(B, &file, &sum(V3)).unwrap();
                    pair.digest = Some(sum(V3));
                }
                let Some(last) = cut_off(&mut pair, &plan, cut).await else {
                    break;
                };
                drop(pair);
                if reboot {
                    world.reboot();
                    let runs = [A, B].map(|slot| world.pid(slot).is_some());
                    assert!(runs.contains(&true), "nothing serves after {cut}");
                }
                let case = format!("cut after {last}, reboot {reboot}");
                let done = world.call(Verb::Mend).await;
                let done = done.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                assert_eq!(done.value["needs"], "nothing", "{case}");
                let slot = done.value["in_charge"].as_str().unwrap();
                let now = &done.value[slot];
                assert_eq!(
                    (&now["mark"], &now["health"]),
                    (&json!("proved"), &json!("good"))
                );
                assert_eq!(now["boots"], true, "{case}");
                // Nothing is left to do.
                world.log();
                world.call(Verb::Mend).await.unwrap();
                assert!(world.log().is_empty(), "{case}");
            }
        }
    }
}

/// Windows starts a crashed or killed service again after a delay, which can end at any moment.
#[tokio::test(start_paused = true)]
async fn no_restart_by_windows_gets_between_the_end_of_a_slot_and_its_new_program() {
    for crashed in [false, true] {
        let world = World::new();
        world.roll(V3).await.unwrap();
        if crashed {
            let svc = &mut world.inner.lock().unwrap().slots[at(B)];
            (svc.state, svc.process) = (State::Stopped, None);
            (svc.failed, svc.recovers) = (true, true);
        }
        let mut pair = world.pair();
        let Plan { steps, asks } = pair::back(&pair.seen().await.unwrap()).unwrap();
        let place = |step| steps.iter().position(|s| *s == step).unwrap();
        let (end, start) = (place(Step::End(B)), place(Step::Start(B)));
        assert!(end < place(Step::Copy(B)) && place(Step::Copy(B)) < start);
        for (i, step) in steps.iter().enumerate() {
            pair.step(step).await.unwrap();
            world.recover(B);
            if (end..start).contains(&i) {
                assert_eq!(world.pid(B), None, "{step:?}, crashed {crashed}");
            }
        }
        for step in pair.ask(&asks.unwrap()).await.unwrap() {
            pair.step(&step).await.unwrap();
            world.recover(B);
        }
        // From then on Windows starts it again after a crash, and at boot.
        assert_eq!(world.startup(B), Startup::Boot);
        assert_eq!(world.startup(A), Startup::Never);
        let (seen, look) = world.look().await;
        assert_eq!(
            (seen.b.release.as_deref(), look.needs),
            (Some(V2), Needs::Nothing)
        );
    }
}

/// It is on demand until then, so Windows would start it again after its crash.
#[tokio::test(start_paused = true)]
async fn a_cut_right_before_the_word_that_a_slot_failed_does_not_let_windows_start_it() {
    let world = World::with(Way::Crashes, V1);
    let mut pair = world.pair();
    let plan = pair::back(&pair.seen().await.unwrap()).unwrap();
    assert_eq!(plan.steps.last(), Some(&Step::Start(B)));
    pair.steps(&plan.steps).await.unwrap();
    assert_eq!(world.startup(B), Startup::Demand);
    let plan = pair::mend(&pair.seen().await.unwrap()).unwrap();
    assert_eq!(plan.steps[..2], in_the_switch().failed);
    pair.steps(&plan.steps[..1]).await.unwrap();
    drop(pair);
    world.recover(B);
    assert_eq!(world.pid(B), None);
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "a");
    // It was proved, so its program stays.
    assert_eq!(done.value["b"]["release"], V1);
    assert_eq!(world.startup(B), Startup::Never);
    world.recover(B);
    assert_eq!(world.pid(B), None);
}

#[tokio::test(start_paused = true)]
async fn a_staged_program_that_changed_is_not_installed() {
    let world = World::new();
    let mut pair = world.pair();
    let file = world.package(V3);
    pair.files.stage(B, &file, &sum(V3)).unwrap();
    pair.digest = Some(sum(V3));
    fs::write(world.path("b/unit.exe.new"), V2).unwrap();
    let e = pair.step(&Step::Put(B, V3.into())).await.unwrap_err();
    assert!(e.to_string().contains("has the SHA-256"), "{e:#}");
    let has = pair.files.whole(B).unwrap().unwrap();
    assert_eq!(has.release, V1);
    // The move was done before a failure, and the text beside it was not.
    pair.files.stage(B, &file, &sum(V3)).unwrap();
    fs::rename(world.path("b/unit.exe.new"), world.path("b/unit.exe")).unwrap();
    assert!(pair.files.put(B, V3, &sum(V2)).is_err());
    pair.files.put(B, V3, &sum(V3)).unwrap();
    assert_eq!(pair.files.whole(B).unwrap().unwrap().release, V3);
}

/// A script reads the exit code, so `look` has the same ones.
#[tokio::test(start_paused = true)]
async fn look_ends_with_the_exit_code_of_a_pair_that_needs_something() {
    let world = World::new();
    world.call(Verb::Look).await.unwrap();
    for (journal, needs) in [("start b\n", "needs: `mend`"), ("?", "cannot be read")] {
        fs::write(world.path("journal"), journal).unwrap();
        let e = world.call(Verb::Look).await.unwrap_err();
        assert_eq!(cli::exit_code_for(&e), cli::EXIT_NOT_READY);
        assert!(format!("{e:#}").contains(needs), "{e:#}");
    }
}

/// The hub went away and its error is still to come, or the version ends as it finds no hub.
#[tokio::test(start_paused = true)]
async fn a_silent_hub_is_no_failure_of_a_version() {
    for (way, stalls) in [
        (None, true),
        (Some(Way::Hangs), true),
        (Some(Way::Hangs), false),
        (Some(Way::Crashes), true),
        (Some(Way::Crashes), false),
    ] {
        let world = World::new();
        world
            .inner
            .lock()
            .unwrap()
            .ways
            .extend(way.map(|way| (V3, way)));
        let mut pair = world.pair();
        let file = world.package(V3);
        pair.files.stage(B, &file, &sum(V3)).unwrap();
        pair.digest = Some(sum(V3));
        let plan = pair::roll(&pair.seen().await.unwrap(), V3).unwrap();
        pair.steps(&plan.steps).await.unwrap();
        pair.files.write_journal(Selection::Switching(B)).unwrap();
        {
            let inner = &mut world.inner.lock().unwrap();
            (inner.stalls, inner.away) = (stalls, !stalls);
        }
        let e = pair.ask(&in_the_switch()).await.unwrap_err();
        assert!(hub_away(&e), "{e:#}");
        assert_eq!(cli::exit_code_for(&e), cli::EXIT_UNREACHABLE);
        assert_eq!(pair.files.journal().unwrap(), Some(Selection::Switching(B)));
        assert_ne!(world.startup(B), Startup::Never);
    }
}

/// `back` beside an old process is cut off on either side of `Copy`, and the host restarts. So
/// the other slot serves, and the version before does not get up in the slot in charge.
#[tokio::test(start_paused = true)]
async fn a_replacement_that_fails_leaves_the_slot_that_serves() {
    for way in [
        Way::Refused,
        Way::Crashes,
        Way::Hangs,
        Way::FailsACheck,
        Way::Silent,
    ] {
        for cut in [Step::End(B), Step::Copy(B)] {
            let world = World::new();
            world.roll(V3).await.unwrap();
            let mut pair = world.pair();
            let steps = pair::back(&pair.seen().await.unwrap()).unwrap().steps;
            let cut = steps.iter().position(|s| *s == cut).unwrap();
            pair.steps(&steps[..=cut]).await.unwrap();
            drop(pair);
            world.reboot();
            let serves = world.pid(A).unwrap();
            {
                let inner = &mut world.inner.lock().unwrap();
                (inner.only, inner.ways) = (Some(B), vec![(V2, way)]);
            }
            let done = world.call(Verb::Mend).await.unwrap();
            assert_eq!(world.pid(A), Some(serves));
            assert_eq!(world.startup(A), Startup::Boot);
            assert_eq!((world.pid(B), world.startup(B)), (None, Startup::Never));
            assert_eq!(done.value["in_charge"], "a");
            assert_eq!(done.value["a"]["release"], V2);
            world.roll(V1).await.unwrap();
        }
    }
}

/// The version before starts in the slot where it was, once its old process is done, and a roll
/// is possible then. `cut`: the command before `mend` ended there, or did not.
#[tokio::test(start_paused = true)]
async fn a_replacement_that_windows_does_not_start_leaves_a_way_out() {
    for cut in [None, Some(Step::Copy(B)), Some(Step::Start(B))] {
        let world = World::new();
        world.roll(V3).await.unwrap();
        {
            let inner = &mut world.inner.lock().unwrap();
            (inner.only, inner.ways) = (Some(B), vec![(V2, Way::Refused)]);
            inner.drains = Some(3600);
        }
        if let Some(cut) = &cut {
            let mut pair = world.pair();
            let steps = pair::back(&pair.seen().await.unwrap()).unwrap().steps;
            let cut = steps.iter().position(|s| s == cut).unwrap();
            pair.steps(&steps[..=cut]).await.unwrap();
            drop(pair);
            world.call(Verb::Mend).await.unwrap();
        } else {
            let e = world.call(Verb::Back).await.unwrap_err();
            assert!(format!("{e:#}").contains("the pair is mended"), "{e:#}");
        }
        let (seen, look) = world.look().await;
        assert_eq!((look.in_charge, look.needs), (Some(A), Needs::Nothing));
        assert_eq!(seen.a.release.as_deref(), Some(V2));
        assert_eq!(world.startup(A), Startup::Boot);
        assert_eq!((world.pid(B), world.startup(B)), (None, Startup::Never));
        world.roll(V1).await.unwrap();
    }
}

/// The host restarted in the switch, and Windows does not start the new version any more.
#[tokio::test(start_paused = true)]
async fn a_switch_to_a_version_that_windows_does_not_start_goes_back() {
    let world = World::new();
    drop(switching(&world, B).await);
    world.inner.lock().unwrap().ways.push((V3, Way::Refused));
    world.reboot();
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "a");
    assert_eq!(world.startup(B), Startup::Never);
}

/// No look at the pair comes between the word on health and the two writes.
#[tokio::test(start_paused = true)]
async fn a_failure_is_written_down_also_while_nobody_can_tell_how_the_services_are() {
    let world = World::new();
    world.roll(V3).await.unwrap();
    {
        let inner = &mut world.inner.lock().unwrap();
        (inner.only, inner.ways) = (Some(B), vec![(V2, Way::Refused)]);
    }
    let mut pair = world.pair();
    let plan = pair::back(&pair.seen().await.unwrap()).unwrap();
    pair.steps(&plan.steps).await.unwrap();
    world.inner.lock().unwrap().mute = true;
    let e = pair.ask(&plan.asks.unwrap()).await.unwrap_err();
    assert!(e.is::<Unhealthy>(), "{e:#}");
    assert_eq!(pair.files.journal().unwrap(), Some(Selection::Failed(B)));
    assert_eq!(world.startup(B), Startup::Never);
}

/// Only what the service itself is to blame for makes its version fail.
#[test]
fn a_start_error_that_another_service_can_cause_is_no_refusal() {
    let of = |code| Started::of(std::io::Error::from_raw_os_error(code));
    assert!(matches!(of(1056), Ok(Started::Yes)));
    // No file, no path, no access, no program, a disabled service, a failed logon, a deleted
    // service.
    for code in [2, 3, 5, 193, 1058, 1069, 1072] {
        assert!(matches!(of(code), Ok(Started::Refused(_))), "{code}");
    }
    // A timeout of the service manager, its locked database, a failed other service, a
    // shutdown, no memory, a file in use, and one that nobody knows.
    for code in [1053, 1055, 1068, 1115, 8, 32, 99_999] {
        let error = of(code).err().map(|e| e.raw_os_error());
        assert_eq!(error, Some(Some(code)));
    }
}

/// It says nothing of the version, so that one is not judged.
#[tokio::test(start_paused = true)]
async fn a_service_manager_that_takes_no_start_now_is_no_failure_of_a_version() {
    let world = World::new();
    world.roll(V3).await.unwrap();
    world.inner.lock().unwrap().held_up = true;
    let e = world.call(Verb::Back).await.unwrap_err();
    assert!(format!("{e:#}").contains("`mend` is needed"), "{e:#}");
    let journal = world.files().unwrap().journal().unwrap();
    assert_eq!(journal, Some(Selection::Active(B)));
    assert_eq!(world.startup(A), Startup::Boot);
    world.inner.lock().unwrap().held_up = false;
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "b");
    assert_eq!(done.value["b"]["release"], V2);
}

/// Windows was quicker than the command, so the `up` is there before the start.
#[tokio::test(start_paused = true)]
async fn a_start_by_windows_after_the_look_is_found_too() {
    let world = World::new();
    {
        let svc = &mut world.inner.lock().unwrap().slots[at(A)];
        (svc.state, svc.process) = (State::Stopped, None);
        (svc.failed, svc.recovers) = (true, true);
    }
    let mut pair = world.pair();
    pair.before = Some(world.tail().await.unwrap());
    let plan = pair::mend(&pair.seen().await.unwrap()).unwrap();
    assert_eq!(
        (&plan.steps[..], plan.asks.as_ref().map(|ask| ask.slot)),
        (&[Step::Start(A)][..], Some(A))
    );
    world.recover(A);
    pair.run(&plan).await.unwrap();
}

/// Nobody can tell then whether a version is healthy, so none is judged.
#[tokio::test(start_paused = true)]
async fn no_version_goes_because_the_hub_is_away() {
    let world = World::new();
    let mut pair = world.pair();
    let file = world.package(V3);
    pair.files.stage(B, &file, &sum(V3)).unwrap();
    pair.digest = Some(sum(V3));
    let mut plan = pair::roll(&pair.seen().await.unwrap(), V3).unwrap();
    pair.steps(&std::mem::take(&mut plan.steps)).await.unwrap();
    world.inner.lock().unwrap().away = true;
    let e = pair.go(&plan).await.unwrap_err();
    assert!(e.to_string().contains("the hub is away"), "{e:#}");
    assert_eq!(cli::exit_code_for(&e), cli::EXIT_UNREACHABLE);
    assert_eq!(pair.files.journal().unwrap(), Some(Selection::Starting(B)));
    // Also where `mend` asks.
    pair.step(&Step::Boots(B, true)).await.unwrap();
    pair.files.write_journal(Selection::Switching(B)).unwrap();
    let e = pair.ask(&in_the_switch()).await.unwrap_err();
    assert!(hub_away(&e), "{e:#}");
    assert_eq!(pair.files.journal().unwrap(), Some(Selection::Switching(B)));
    world.inner.lock().unwrap().away = false;
    drop(pair);
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "b");
}

/// A cut comes between the two writes of a failure, or right after them, in a switch to either
/// slot. `asked`: `mend` asks for the health itself, or has found it bad already. Then the host
/// restarts, or the same process gives good health again before the next `mend`.
#[tokio::test(start_paused = true)]
async fn a_cut_within_the_word_that_a_version_failed_leaves_only_the_good_slot() {
    let mut cases = vec![];
    for new in [A, B] {
        for asked in [false, true] {
            for writes in [1, 2] {
                cases.extend([false, true].map(|reboot| (new, asked, writes, reboot)));
            }
        }
    }
    for (new, asked, writes, reboot) in cases {
        let case = format!("to {new:?}, asked {asked}, {writes} writes, reboot {reboot}");
        let (world, old) = (World::new(), new.other());
        if new == A {
            world.call(Verb::Back).await.unwrap();
            world.drained(A);
        }
        let good = world.look().await.0.at(old).release.clone();
        let mut pair = switching(&world, new).await;
        assert_eq!(world.startup(new), Startup::Boot, "{case}");
        let bad = (V3, Way::FailsACheck);
        world.inner.lock().unwrap().ways.push(bad);
        // In the way of the next write of the journal.
        let block = world.path("journal.new");
        if writes == 1 {
            fs::create_dir(&block).unwrap();
        }
        let plan = if asked {
            // Without the word of the hub.
            let plan = pair::mend(&pair.found().unwrap().0).unwrap();
            assert!(plan.steps.is_empty(), "{case}");
            plan
        } else {
            let plan = pair::mend(&pair.seen().await.unwrap()).unwrap();
            let steps = plan.steps[..2].to_vec();
            steps.into()
        };
        let done = pair.run(&plan).await;
        if writes == 2 && asked {
            let e = done.unwrap_err();
            assert!(e.is::<Unhealthy>(), "{case}: {e:#}");
            assert!(format!("{e:#}").contains("its check disk fails"), "{e:#}");
        } else {
            assert_eq!(done.is_err(), writes == 1, "{case}");
        }
        let journal = match writes {
            1 => Selection::Switching(new),
            _ => Selection::Failed(new),
        };
        assert_eq!(pair.files.journal().unwrap(), Some(journal), "{case}");
        assert_eq!(world.startup(new), Startup::Never, "{case}");
        drop(pair);
        if writes == 1 {
            fs::remove_dir(&block).unwrap();
        }
        if reboot {
            world.reboot();
            assert_eq!(world.pid(new), None, "{case}");
        } else {
            world.inner.lock().unwrap().ways.clear();
            let health = world.look().await.0.at(new).health;
            assert_eq!(health, Health::Good, "{case}");
        }
        let serves = world.pid(old);
        assert!(serves.is_some(), "{case}");
        // `mend` does not try the version again, also where the journal still says `switch`.
        world.log();
        let done = world.call(Verb::Mend).await.unwrap();
        let start = format!("{} start", world.config().service(new));
        assert!(!world.log().contains(&start), "{case}");
        assert_eq!(done.value["in_charge"], old.letter(), "{case}");
        assert_eq!(done.value[old.letter()]["release"], json!(good), "{case}");
        assert_eq!(world.pid(old), serves, "{case}");
        let gone = (world.pid(new), world.startup(new));
        assert_eq!(gone, (None, Startup::Never), "{case}");
    }
}

/// The journal never says `fail` of a slot that still starts at boot.
#[tokio::test(start_paused = true)]
async fn a_failure_is_not_written_down_before_the_slot_is_disabled() {
    let world = World::new();
    let mut pair = switching(&world, B).await;
    {
        let inner = &mut world.inner.lock().unwrap();
        inner.ways.push((V3, Way::FailsACheck));
        inner.fixed = true;
    }
    let e = pair.ask(&in_the_switch()).await.unwrap_err();
    assert!(e.to_string().contains("cannot set the start"), "{e:#}");
    assert_eq!(pair.files.journal().unwrap(), Some(Selection::Switching(B)));
    assert_eq!(world.startup(B), Startup::Boot);
    drop(pair);
    let e = world.call(Verb::Mend).await.unwrap_err();
    assert!(e.to_string().contains("cannot set the start"), "{e:#}");
    let journal = world.files().unwrap().journal().unwrap();
    assert_eq!(journal, Some(Selection::Switching(B)));
    world.inner.lock().unwrap().fixed = false;
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "a");
    assert_eq!((world.pid(B), world.startup(B)), (None, Startup::Never));
}

#[tokio::test(start_paused = true)]
async fn a_version_that_fails_in_the_switch_gives_way_to_the_one_before() {
    let world = World::with(Way::FailsACheck, V3);
    let mut pair = world.pair();
    let file = world.package(V3);
    pair.files.stage(B, &file, &sum(V3)).unwrap();
    pair.digest = Some(sum(V3));
    let plan = pair::roll(&pair.seen().await.unwrap(), V3).unwrap();
    pair.steps(&plan.steps).await.unwrap();
    // It was healthy then.
    let rest = pair::good(&pair.found().unwrap().0, B).unwrap();
    let stop = rest.iter().position(|s| *s == Step::Stop(A)).unwrap();
    pair.steps(&rest[..=stop]).await.unwrap();
    world.drained(A);
    drop(pair);
    let done = world.call(Verb::Mend).await.unwrap();
    assert_eq!(done.value["in_charge"], "a");
    assert_eq!(done.value["a"]["release"], V2);
    assert_eq!(world.startup(B), Startup::Never);
}

#[tokio::test(start_paused = true)]
async fn one_command_works_on_a_pair_and_look_does_not_wait() {
    let world = World::new();
    let lock = world.files().unwrap().lock().unwrap();
    for verb in [Verb::Back, Verb::Mend] {
        let e = world.call(verb).await.unwrap_err();
        assert!(e.to_string().contains("another command"), "{e:#}");
    }
    world.log();
    let done = world.call(Verb::Look).await.unwrap();
    assert_eq!(done.value["needs"], "nothing");
    assert!(world.log().is_empty());
    drop(lock);
    world.call(Verb::Mend).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_mend_says_what_it_cannot_do() {
    let world = World::with(Way::FailsACheck, V2);
    fs::remove_file(world.path("b/unit.exe")).unwrap();
    let e = world.call(Verb::Mend).await.unwrap_err();
    assert_eq!(cli::exit_code_for(&e), cli::EXIT_NOT_READY, "{e:#}");
    assert!(format!("{e:#}").contains("needs: a `roll`"), "{e:#}");
    fs::write(world.path("journal"), "?").unwrap();
    let e = world.call(Verb::Mend).await.unwrap_err();
    assert!(
        e.to_string().contains("the journal cannot be read"),
        "{e:#}"
    );
}

#[test]
fn a_cut_between_the_two_files_of_a_slot_leaves_no_program() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(Files::open(root, "unit.exe").is_err());
    for slot in ["a", "b"] {
        fs::create_dir(root.join(slot)).unwrap();
    }
    let files = Files::open(root, "unit.exe").unwrap();
    assert_eq!(files.whole(A).unwrap(), None);
    let new = root.join("new");
    fs::write(&new, V1).unwrap();
    files.stage(A, &new, &sum(V1)).unwrap();
    // The stage alone is no program.
    assert_eq!(files.whole(A).unwrap(), None);
    files.put(A, V1, &sum(V1)).unwrap();
    let program = files.whole(A).unwrap().unwrap();
    assert_eq!((program.release.as_str(), program.mark), (V1, Mark::Fresh));
    assert_eq!(program.commit().unwrap(), V1[..40]);
    // The new file is there and the text is still that of the old one, or the other way.
    fs::write(root.join("a/unit.exe"), V2).unwrap();
    assert_eq!(files.whole(A).unwrap(), None);
    for text in [
        "none\n",
        "",
        "v1 12 proved\n",
        &format!("{V1} {} good\n", sum(V2)),
    ] {
        fs::write(root.join("a/program"), text).unwrap();
        assert_eq!(files.whole(A).unwrap(), None, "{text}");
    }
    files.clear(A).unwrap();
    assert!(!root.join("a/unit.exe").exists());
    files.clear(A).unwrap();
}

#[test]
fn a_service_has_to_start_the_program_of_its_slot() {
    let plain = Path::new(r"C:\hgl\unit\a\unit.exe");
    let blank = Path::new(r"C:\my hgl\a\unit.exe");
    for (command, program, right) in [
        (r#""C:\hgl\unit\a\unit.exe" serve --service"#, plain, true),
        (r#""c:\HGL\unit\a\unit.exe""#, plain, true),
        (r"C:\hgl\unit\a\unit.exe serve", plain, true),
        (r"C:\hgl\unit\a\unit.exe", plain, true),
        (r"C:\hgl\unit\a\unit.exe.old serve", plain, false),
        (r#""C:\hgl\unit\a\unit.exe.old" serve"#, plain, false),
        (r"C:\hgl\unit\b\unit.exe serve", plain, false),
        (r#""C:\my hgl\a\unit.exe" serve"#, blank, true),
        (r"C:\my hgl\a\unit.exe serve", blank, false),
        ("", plain, false),
    ] {
        assert_eq!(starts(command, program), right, "{command}");
    }
}

#[test]
fn the_settings_and_the_words_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "[deploy]\nhost = 'win'\nhub = 'nats://hub'\ncredential = 'key'\nrepo = 'r'\n\
         [deploy.windows.unit]\nroot = '{}'\nprogram = 'unit.exe'\na = 'unit-a'\nb = 'unit-b'\n",
        dir.path().display()
    );
    let read = |text: &str| -> Result<Config> {
        let path = Path::new("host.toml");
        let settings: Settings = hgl_ai_kit::settings::parse_at(text, path, "deploy")?;
        let config = settings.windows["unit"].clone();
        config.check()?;
        Ok(config)
    };
    let config = read(&text).unwrap();
    assert_eq!((config.healthy_seconds, config.ask_seconds), (300, 10));
    for (from, to) in [
        ("program = 'unit.exe'", r"program = 'x\unit.exe'"),
        ("b = 'unit-b'", "b = 'UNIT-A'"),
        ("b = 'unit-b'", "b = 'unit-b'\nhealthy_seconds = 0"),
        ("b = 'unit-b'", "b = 'unit-b'\nask_seconds = 61"),
        ("b = 'unit-b'", "b = 'unit-b'\nother = 1"),
    ] {
        assert!(read(&text.replace(from, to)).is_err(), "{to}");
    }
    for args in [&["look"][..], &["roll", "unit", V3], &["stop", "unit"], &[]] {
        assert!(parse(args).is_err(), "{args:?}");
    }
    assert!(matches!(parse(&["back", "unit"]), Ok(("unit", Verb::Back))));
}
