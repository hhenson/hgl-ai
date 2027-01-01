//! A hub that runs takes what is added while every v3 service stays connected, and what is
//! taken away only once they are stopped (hgl-ai#4080).
use super::*;
use crate::managed::{BLOCKS, CUT};
use futures::{FutureExt, channel::oneshot};
use std::sync::{Arc, atomic::Ordering};
use tokio::task::JoinHandle;

#[path = "rights.rs"]
mod rights_given;

const HEALTH: &str = "req.*.health";

/// The contracts without the forge's receiver, and without the operator's right to ask for
/// a unit's health.
fn less() -> Result<Layout> {
    let mut layout = before("receiver")?;
    may_ask(&mut layout, false)?;
    Ok(layout)
}

fn may_ask(layout: &mut Layout, may: bool) -> Result<()> {
    let mut rows = layout.requests.iter_mut();
    let row = rows.find(|r| r.name == HEALTH).context("no health row")?;
    row.senders.retain(|s| s != "operator");
    if may {
        row.senders.push("operator".into());
    }
    Ok(())
}

struct Live {
    p: Profile,
    paths: Paths,
    manager: FixtureManager,
    /// A connection of each key, as each service has one.
    all: Vec<(String, async_nats::Client)>,
    name: String,
    pid: Option<u32>,
    // The hub ends before its directory goes.
    _dir: OwnedDir,
}

fn key_in(file: &Path) -> Result<Credential> {
    Credential::parse(&fs::read_to_string(file)?).map_err(|_| anyhow::anyhow!("key"))
}

fn options(key: &Credential) -> Result<async_nats::ConnectOptions> {
    Ok(async_nats::ConnectOptions::new()
        .nkey(key.keypair().seed()?)
        .custom_inbox_prefix(key.inbox_prefix()))
}

impl Live {
    async fn start(layout: Layout) -> Result<Self> {
        let (dir, p, paths, server) = setup()?;
        let manager = FixtureManager::new(&dir, server, &p);
        run_with(&p, &manager, Mode::Apply, layout).await?;
        manager.busy.replace(vec!["rules".into(), "state".into()]);
        enabled(&paths, "rules")?;
        let mut all = vec![];
        for entry in fs::read_dir(paths.root.join("credentials"))? {
            let key = key_in(&entry?.path())?;
            let client = options(&key)?.connect(manager.url()).await?;
            all.push((key.identity.clone(), client));
        }
        let name = hub::checked_name(&fs::read_to_string(paths.root.join("nats.conf"))?)?;
        let pid = manager.inspect(&paths, true)?;
        Ok(Self {
            p,
            paths,
            manager,
            all,
            name,
            pid,
            _dir: dir,
        })
    }

    async fn run(&self, mode: Mode, layout: &Layout) -> Result<()> {
        run_with(&self.p, &self.manager, mode, layout.clone()).await
    }

    async fn connect(&self, id: &str) -> Result<NatsHub> {
        let file = self.paths.root.join(format!("credentials/{id}.cred"));
        let key = Credential::load(id, &file)?;
        let clock = Arc::new(hgl_ai_kit::UtcClock);
        Ok(NatsHub::connect_with(&self.manager.url(), &key, clock).await?)
    }

    /// Every connection answers and is the first one of its client, and the process and its
    /// name are those of the start. Each apply that `reloads` does so twice.
    async fn untouched(&self, reloads: usize) -> Result<()> {
        for (id, client) in &self.all {
            client.flush().await?;
            let connects = client.statistics().connects.load(Ordering::Relaxed);
            assert_eq!(connects, 1, "{id}");
        }
        let counts = (self.manager.starts.get(), self.manager.reloads.get());
        assert_eq!(counts, (1, 2 * reloads));
        assert_eq!(self.manager.inspect(&self.paths, true)?, self.pid);
        let conf = fs::read_to_string(self.paths.root.join("nats.conf"))?;
        assert_eq!(hub::checked_name(&conf)?, self.name);
        Ok(())
    }

    /// All that the installer keeps of the hub, but for its store.
    fn files(&self) -> Result<BTreeSet<(PathBuf, String)>> {
        let mut out = BTreeSet::new();
        let creds = self.paths.root.join("credentials");
        for dir in [&self.paths.root, &creds, &self.paths.units] {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_file() {
                    out.insert((path.clone(), fs::read_to_string(path)?));
                }
            }
        }
        Ok(out)
    }

    async fn health(&self, sender: &NatsHub) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
        let until = sender.clock().now() + std::time::Duration::from_secs(60);
        let ask = Draft::new("req.state.health", serde_json::json!({}));
        sender.request(ask, until).await
    }
}

/// `state`'s health for the key in `file`, asked from a thread with a clock that stands still.
/// `Plan` computes on the test's own thread, and it waits there for memory while other tests
/// start processes (a fork holds the allocator's locks). Neither that time nor the pause of
/// the runtime may end this request (hgl-ai#6721). Dropping the sender cancels it.
fn asked_beside(
    url: String,
    file: PathBuf,
    clock: Arc<ScriptedClock>,
) -> (oneshot::Sender<()>, JoinHandle<Result<hgl_ai_kit::Answer>>) {
    let (cancel, cancelled) = oneshot::channel();
    let ask = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let request = async {
            let hub = NatsHub::connect_with(&url, &key_in(&file)?, clock.clone()).await?;
            let until = clock.now() + std::time::Duration::from_secs(60);
            let ask = Draft::new("req.state.health", serde_json::json!({}));
            Ok(hub.request(ask, until).await?)
        };
        runtime.block_on(async {
            tokio::select! {
                biased;
                _ = cancelled => anyhow::bail!("health request cancelled"),
                answer = request => answer,
            }
        })
    };
    (cancel, tokio::task::spawn_blocking(ask))
}

/// Keep cancellation tied to this future and leave any unjoined reader with the caller.
async fn serve_beside(
    _cancel: oneshot::Sender<()>,
    reader: &mut Option<JoinHandle<Result<hgl_ai_kit::Answer>>>,
    serve: impl Future<Output = Result<()>>,
) -> Result<hgl_ai_kit::Answer> {
    let join = async {
        let result = reader.as_mut().expect("reader has not been joined").await;
        *reader = None;
        result?
    };
    let (answer, ()) = tokio::try_join!(join, serve)?;
    Ok(answer)
}

/// The next request of `asks`, which `state` answers after `meanwhile`.
async fn served(
    state: &NatsHub,
    asks: &mut (impl futures::Stream<Item = hgl_ai_kit::hub::Result<hgl_ai_kit::Delivery>> + Unpin),
    meanwhile: impl Future<Output = Result<()>>,
) -> Result<()> {
    let taken = asks.next().await.context("no request")??;
    meanwhile.await?;
    let request = taken.message.as_ref().ok().context("malformed")?;
    let body = serde_json::json!({"id": request.env.id, "state": "done"});
    state.answer(request, body).await?;
    taken.ack().await?;
    Ok(())
}

#[tokio::test]
async fn what_is_added_reaches_a_running_hub_and_every_connection_stays() -> Result<()> {
    let mut layout = less()?;
    let mut live = Live::start(layout.clone()).await?;
    let state = live.connect("state").await?;
    let operator = live.connect("operator").await?;
    let mut asks = state.requests("state").await?;
    let denied = live.health(&operator).await;
    assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");

    // A right more, while a request is under way.
    may_ask(&mut layout, true)?;
    let change = async {
        live.run(Mode::Prepare, &layout).await?;
        let why = live.run(Mode::Verify, &layout).await.unwrap_err();
        assert!(why.to_string().contains("run install apply"), "{why}");
        live.untouched(0).await?;
        live.run(Mode::Apply, &layout).await
    };
    let deploy = live.paths.root.join("credentials/deploy.cred");
    let clock = Arc::new(ScriptedClock::new(hgl_ai_kit::UtcClock.now()));
    let (cancel, reader) = asked_beside(live.manager.url(), deploy, clock);
    let mut reader = Some(reader);
    let answer = serve_beside(cancel, &mut reader, served(&state, &mut asks, change)).await?;
    assert!(matches!(answer, hgl_ai_kit::Answer::Reply(_)));
    live.untouched(1).await?;
    // The same connections have it, and the reader that waited goes on.
    let none = async { Ok(()) };
    let (answer, done) = tokio::join!(live.health(&operator), served(&state, &mut asks, none));
    done?;
    assert!(matches!(answer?, hgl_ai_kit::Answer::Reply(_)));

    // A unit more: its key and its bucket.
    let mut layout = hub::contracts()?;
    assert!(live.connect("receiver").await.is_err());
    live.run(Mode::Apply, &layout).await?;
    live.untouched(2).await?;
    let receiver = live.connect("receiver").await?;
    receiver
        .doc_create("doc.receiver.begun", serde_json::json!({}))
        .await?;
    assert!(state.doc_get("doc.receiver.begun").await?.is_some());

    // A larger store or another consumer limit, which `health` reads from the running hub.
    for more in [
        |p: &mut Profile| p.file_mib *= 2,
        // Above 64 GiB, the earlier bound (hgl-ai#8401).
        |p: &mut Profile| p.file_mib = 131_072,
        |p: &mut Profile| p.memory_mib *= 2,
        |p: &mut Profile| p.stream_consumers *= 2,
        |p: &mut Profile| p.stream_consumers -= 5000,
    ] {
        more(&mut live.p);
        more(&mut live.manager.profile);
        live.run(Mode::Apply, &layout).await?;
    }
    live.untouched(7).await?;
    let mut wrong = live.manager.monitored()?;
    wrong.stream_consumers += 1;
    assert!(crate::linux::health(&wrong, &live.paths).is_err());

    // A host more, and all kinds at once.
    live.p.other_hosts = vec!["two".into()];
    live.p.file_mib += 1;
    live.manager.profile.file_mib += 1;
    let mut row = layout.requests[0].clone();
    row.name = "req.state.extra".into();
    row.senders = vec!["rules".into()];
    layout.requests.push(row);
    live.run(Mode::Apply, &layout).await?;
    live.untouched(8).await?;
    live.connect("bridge.two").await?;
    live.run(Mode::Verify, &layout).await?;
    live.run(Mode::Apply, &layout).await?;
    live.untouched(8).await?;
    Ok(())
}

async fn check_reload_cancellation(
    change: impl AsyncFnOnce(&Live) -> Result<()>,
) -> Result<std::thread::Result<Result<hgl_ai_kit::Answer>>> {
    let live = Live::start(less()?).await?;
    let state = live.connect("state").await?;
    let mut asks = state.requests("state").await?;
    let deploy = live.paths.root.join("credentials/deploy.cred");
    let clock = Arc::new(ScriptedClock::new(hgl_ai_kit::UtcClock.now()));
    let (cancel, reader) = asked_beside(live.manager.url(), deploy, clock.clone());
    let mut reader = Some(reader);
    let failure = std::panic::AssertUnwindSafe(serve_beside(
        cancel,
        &mut reader,
        served(&state, &mut asks, change(&live)),
    ))
    .catch_unwind()
    .await;

    let Some(mut reader) = reader else {
        match failure {
            Ok(result) => {
                result?;
                anyhow::bail!("health reader completed before cancellation could be checked");
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    };

    // test-sleeps: exception: guard a hang if cancellation fails to wake the reader.
    let joined = tokio::time::timeout(std::time::Duration::from_secs(60), &mut reader).await;
    let result = match joined {
        Ok(result) => result?,
        Err(_) => {
            // Expire the unanswered request independently before Tokio shuts down.
            clock.set(clock.now() + std::time::Duration::from_secs(120));
            reader.await??;
            anyhow::bail!("dropping the serving future did not cancel the health request");
        }
    };
    assert_eq!(result.unwrap_err().to_string(), "health request cancelled");
    Ok(failure)
}

#[tokio::test]
async fn a_reload_assertion_cancels_the_waiting_health_request() -> Result<()> {
    let failure = check_reload_cancellation(async |live| {
        assert!(live.manager.interrupt.get(), "reload assertion failed");
        Ok(())
    })
    .await?;
    let panic = failure.expect_err("the reload assertion should panic");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"reload assertion failed")
    );
    Ok(())
}

#[tokio::test]
async fn a_reload_error_cancels_the_waiting_health_request() -> Result<()> {
    let full = hub::contracts()?;
    let failure = check_reload_cancellation(async |live| {
        live.manager.interrupt.set(true);
        live.run(Mode::Apply, &full).await
    })
    .await?;
    let error = failure.expect("apply should return an error").unwrap_err();
    assert_eq!(error.to_string(), "interrupted");
    Ok(())
}

#[tokio::test]
async fn nothing_is_taken_away_while_services_run() -> Result<()> {
    let full = hub::contracts()?;
    let mut live = Live::start(full.clone()).await?;
    live.p.other_hosts = vec!["two".into()];
    live.run(Mode::Apply, &full).await?;
    live.untouched(1).await?;
    let files = live.files()?;
    let state = live.connect("state").await?;
    let mut asks = state.requests("state").await?;
    let operator = live.connect("operator").await?;

    let mut fewer = full.clone();
    may_ask(&mut fewer, false)?;
    // Together with something new too.
    let mut row = full.requests[0].clone();
    row.name = "req.state.extra".into();
    fewer.requests.push(row);
    let same = live.p.clone();
    let mut smaller = same.clone();
    smaller.file_mib -= 1;
    let mut gone = same.clone();
    gone.remove_hosts = std::mem::take(&mut gone.other_hosts);
    let mut moved = same.clone();
    moved.client += 1;
    let cases = [
        (&same, &fewer, "req.*.health (operator)"),
        (&same, &before("receiver")?, "the account receiver"),
        (&smaller, &full, "jetstream.max_file_store gets smaller"),
        (&gone, &full, "the host two is removed"),
        (&moved, &full, "client is 0 here and 1 in the profile"),
    ];
    for (p, layout, what) in cases {
        for mode in [Mode::Prepare, Mode::Apply, Mode::Verify] {
            let why = run_with(p, &live.manager, mode, layout.clone()).await;
            let why = why.unwrap_err().to_string();
            assert!(why.contains(what), "{what}: {why}");
            assert!(p.client != 0 || why.contains("rules, state"), "{why}");
        }
        assert!(live.files()? == files, "{what}");
    }
    live.untouched(1).await?;
    let none = async { Ok(()) };
    let (answer, done) = tokio::join!(live.health(&operator), served(&state, &mut asks, none));
    done?;
    assert!(matches!(answer?, hgl_ai_kit::Answer::Reply(_)));
    Ok(())
}

/// hgl-ai#8401
#[tokio::test]
async fn a_store_that_the_disk_cannot_hold_is_refused_before_anything_is_written() -> Result<()> {
    let layout = hub::contracts()?;
    let mut live = Live::start(layout.clone()).await?;
    let files = live.files()?;
    live.manager.free.set(Some(1000 << 20));
    for p in [&mut live.p, &mut live.manager.profile] {
        p.file_mib = 131_072;
    }
    for mode in [Mode::Prepare, Mode::Apply] {
        let why = live.run(mode, &layout).await.unwrap_err().to_string();
        assert!(why.contains("file_mib is 131072"), "{why}");
        assert!(why.contains("1000 MiB are free"), "{why}");
        assert!(live.files()? == files);
    }
    live.untouched(0).await?;
    // The same change, once the disk has the room.
    live.manager.free.set(Some(131_072 << 20));
    live.run(Mode::Prepare, &layout).await?;
    live.run(Mode::Apply, &layout).await?;
    live.run(Mode::Verify, &layout).await?;
    live.untouched(1).await
}

/// hgl-ai#8401
#[tokio::test]
async fn the_store_of_a_stopped_hub_counts_toward_what_its_disk_can_hold() -> Result<()> {
    let layout = hub::contracts()?;
    let mut live = Live::start(layout.clone()).await?;
    let state = live.connect("state").await?;
    let text = "x".repeat(32 << 10);
    let body = serde_json::json!({ "text": text });
    state.doc_create("doc.state.kept", body).await?;
    live.manager.busy.replace(vec![]);
    live.manager.hub.take().unwrap().stop_graceful();
    let used = || live.paths.managed.check_store(&live.paths.root);
    BLOCKS.set(Some(u64::MAX));
    let length = used()?;
    assert!(length >= 32 << 10, "{length}");
    // As on a compressed filesystem, no file takes more than 4 KiB of the disk.
    BLOCKS.set(Some(8));
    let used = used()?;
    assert!(used > 0 && used < length, "{used} of {length}");
    for p in [&mut live.p, &mut live.manager.profile] {
        p.file_mib = 131_072;
    }
    let files = live.files()?;
    let free = live.p.file_bytes() - used;
    for mode in [Mode::Prepare, Mode::Apply] {
        live.manager.free.set(Some(free - 1));
        let why = live.run(mode, &layout).await.unwrap_err().to_string();
        assert!(why.contains("may be at most 131071"), "{why}");
        assert!(live.files()? == files);
        live.manager.free.set(Some(free));
        live.run(mode, &layout).await?;
    }
    live.run(Mode::Verify, &layout).await
}

/// The hub keeps its name when it takes more. So the way back must not have the name that
/// the hub still runs under, or nothing would tell it to give the right up.
#[tokio::test]
async fn with_the_services_stopped_an_earlier_state_comes_back_by_a_restart() -> Result<()> {
    let first = less()?;
    let live = Live::start(first.clone()).await?;
    let mut more = first.clone();
    may_ask(&mut more, true)?;
    live.run(Mode::Apply, &more).await?;
    live.untouched(1).await?;

    live.manager.busy.replace(vec![]);
    live.manager.interrupt.set(true);
    assert!(live.run(Mode::Apply, &first).await.is_err());
    // Started again meanwhile, the services hold the restart up.
    live.manager.busy.replace(vec!["rules".into()]);
    let why = live.run(Mode::Apply, &first).await.unwrap_err().to_string();
    assert!(why.contains("waits for a restart of the hub"), "{why}");
    live.manager.busy.replace(vec![]);
    live.run(Mode::Apply, &first).await?;
    live.run(Mode::Verify, &first).await?;
    let counts = (live.manager.starts.get(), live.manager.reloads.get());
    assert_eq!(counts, (2, 2));
    let operator = live.connect("operator").await?;
    let denied = live.health(&operator).await;
    assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");

    // A unit that went and comes back still has its bucket on record, and not its account.
    let full = hub::contracts()?;
    live.run(Mode::Apply, &full).await?;
    live.run(Mode::Apply, &first).await?;
    assert!(live.connect("receiver").await.is_err());
    live.manager.busy.replace(vec!["rules".into()]);
    live.run(Mode::Apply, &full).await?;
    let receiver = live.connect("receiver").await?;
    receiver.doc_get("doc.receiver.check").await?;
    assert_eq!(live.manager.starts.get(), 3);
    Ok(())
}

/// Cut off before each file that it writes, and so also between the file and the reload.
#[tokio::test]
async fn an_apply_cut_off_at_any_write_ends_at_the_next_run() -> Result<()> {
    let full = hub::contracts()?;
    let (mut cuts, mut unread) = (0, 0);
    loop {
        let live = Live::start(less()?).await?;
        CUT.set(Some(cuts));
        let cut = live.run(Mode::Apply, &full).await;
        CUT.set(None);
        let whole = cut.is_ok();
        if let Err(e) = cut {
            assert_eq!(e.to_string(), "cut off");
            cuts += 1;
        }
        // Every service goes on meanwhile.
        let before = live.manager.reloads.get() / 2;
        live.untouched(before).await?;
        live.run(Mode::Apply, &full).await?;
        live.run(Mode::Verify, &full).await?;
        live.untouched(live.manager.reloads.get() / 2).await?;
        unread += usize::from(before == 0);
        live.connect("receiver").await?;
        if whole {
            assert_eq!(live.manager.reloads.get(), 2);
            break;
        }
    }
    // The candidate, the key, the names that may run and the file come before the reload.
    // After it come the name that runs and the record of the bucket.
    assert_eq!((cuts, unread), (6, 4));

    let live = Live::start(less()?).await?;
    live.manager.interrupt.set(true);
    assert!(live.run(Mode::Apply, &full).await.is_err());
    live.untouched(0).await?;
    assert!(live.connect("receiver").await.is_err());
    live.run(Mode::Apply, &full).await?;
    live.untouched(1).await?;
    live.connect("receiver").await?;
    Ok(())
}

/// The intent of a second change takes the place of the first's record that the hub still has
/// to read its file (hgl-ai#4646).
#[tokio::test]
async fn a_second_cut_off_apply_keeps_the_reload_that_waits() -> Result<()> {
    let full = hub::contracts()?;
    let live = Live::start(less()?).await?;
    let journal = || fs::read_to_string(live.paths.root.join("generation"));
    // The file has the new key, and the hub has not read it.
    live.manager.interrupt.set(true);
    assert!(live.run(Mode::Apply, &full).await.is_err());
    assert_eq!(journal()?, format!("{0}\n{0}", live.name));

    // A smaller store, cut off between its intent and its file.
    live.manager.busy.replace(vec![]);
    let mut smaller = live.p.clone();
    smaller.file_mib -= 1;
    CUT.set(Some(2));
    let cut = run_with(&smaller, &live.manager, Mode::Apply, full.clone()).await;
    CUT.set(None);
    assert_eq!(cut.unwrap_err().to_string(), "cut off");
    let names = journal()?;
    let names: Vec<_> = names.lines().collect();
    assert!(names.len() == 2 && names[0] == live.name && names[1] != live.name);
    live.untouched(0).await?;
    assert!(live.connect("receiver").await.is_err());

    let why = live.run(Mode::Verify, &full).await.unwrap_err();
    assert!(why.to_string().contains("service drift"), "{why}");
    live.run(Mode::Apply, &full).await?;
    live.untouched(1).await?;
    live.connect("receiver").await?;
    assert_eq!(journal()?, live.name);
    live.run(Mode::Verify, &full).await?;
    live.run(Mode::Apply, &full).await?;
    live.untouched(1).await
}

/// hgl-ai#2777: a hub with the bridges of two hosts more, and the deploy agent of each.
async fn with_agents() -> Result<Live> {
    let full = hub::contracts()?;
    let mut live = Live::start(full.clone()).await?;
    live.p.other_hosts = vec!["two".into(), "three".into()];
    live.run(Mode::Apply, &full).await?;
    // Their bridges bring none.
    for host in ["two", "three"] {
        live.connect(&format!("bridge.{host}")).await?;
        assert!(!live.agent(host).exists());
    }
    live.p.deploy_agents = vec!["two".into(), "three".into()];
    live.run(Mode::Apply, &full).await?;
    live.untouched(2).await?;
    // From here on it is one of those that stay.
    let key = key_in(&live.agent("three"))?;
    let client = options(&key)?.connect(live.manager.url()).await?;
    live.all.push(("deploy-agent.three".into(), client));
    Ok(live)
}

impl Live {
    fn agent(&self, host: &str) -> PathBuf {
        Revocation::file(&self.paths.root, host)
    }

    fn conf(&self) -> Result<String> {
        Ok(fs::read_to_string(self.paths.root.join("nats.conf"))?)
    }

    /// The profile that ends the agent of `two`.
    fn without_two(&self) -> Profile {
        let mut p = self.p.clone();
        p.deploy_agents = vec!["three".into()];
        p.remove_deploy_agents = vec!["two".into()];
        p
    }

    /// The key of `two` is refused and gone, and all others are as they were.
    async fn two_is_out(&self, key: &Credential, others: &[(PathBuf, Vec<u8>)]) -> Result<()> {
        hub::refused(&self.manager.url(), key).await?;
        assert!(!self.agent("two").exists());
        assert!(!Revocation::record(&self.paths.root, "two").exists());
        assert!(!self.conf()?.contains(&key.public_key()));
        for (file, text) in others {
            assert!(fs::read(file)? == *text, "{}", file.display());
        }
        let left = agents(&self.paths.managed, &self.paths.root, &self.conf()?)?;
        assert_eq!(left, ["three"]);
        self.untouched(self.manager.reloads.get() / 2).await
    }

    /// Every key but that of the agent of `two`.
    fn others(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut out = vec![];
        for entry in fs::read_dir(self.paths.root.join("credentials"))? {
            let file = entry?.path();
            if file != self.agent("two") {
                out.push((file.clone(), fs::read(file)?));
            }
        }
        Ok(out)
    }
}

#[tokio::test]
async fn a_remote_deploy_agent_gets_and_loses_a_key_of_its_own() -> Result<()> {
    let full = hub::contracts()?;
    let live = with_agents().await?;
    let [key, three] = [key_in(&live.agent("two"))?, key_in(&live.agent("three"))?];
    assert_ne!(key.public_key(), three.public_key());
    // Each has the identity of deploy and exactly its rights.
    let conf = live.conf()?;
    let rights: Vec<_> = conf
        .lines()
        .filter(|l| l.ends_with("  # deploy"))
        .filter_map(|l| l.split_once("nkey: \"")?.1.split_once('"'))
        // Its inbox has the name of its key.
        .map(|(key, may)| may.replace(key, "KEY"))
        .collect();
    assert_eq!(rights.len(), 4);
    assert!(rights.iter().all(|may| *may == rights[0]));
    let clock = Arc::new(hgl_ai_kit::UtcClock);
    let agent = NatsHub::connect_with(&live.manager.url(), &key, clock).await?;
    assert_eq!(agent.identity(), "deploy");
    agent.doc_get("doc.deploy.check").await?;

    // The same profile again changes nothing.
    let files = live.files()?;
    live.run(Mode::Apply, &full).await?;
    live.run(Mode::Verify, &full).await?;
    assert!(live.files()? == files);
    live.untouched(2).await?;

    // Left out by mistake, it stays and the profile is refused.
    let mut omitted = live.p.clone();
    omitted.deploy_agents = vec!["three".into()];
    for mode in [Mode::Prepare, Mode::Apply, Mode::Verify] {
        let why = run_with(&omitted, &live.manager, mode, full.clone()).await;
        let why = why.unwrap_err().to_string();
        assert!(why.contains("the deploy agent of two has a key"), "{why}");
    }
    assert!(live.files()? == files);

    // It ends while its connection is open.
    let others = live.others()?;
    let (tell, mut events) = futures::channel::mpsc::unbounded();
    let connected = options(&key)?.event_callback(move |event| {
        let _ = tell.unbounded_send(event);
        async {}
    });
    let open = connected.connect(live.manager.url()).await?;
    open.flush().await?;
    let ends = live.without_two();
    run_with(&ends, &live.manager, Mode::Prepare, full.clone()).await?;
    assert!(live.files()? == files);
    run_with(&ends, &live.manager, Mode::Apply, full.clone()).await?;
    while let Some(event) = events.next().await {
        if matches!(event, async_nats::Event::Disconnected) {
            break;
        }
    }
    live.untouched(3).await?;
    live.two_is_out(&key, &others).await?;

    // The same profile again finds nothing to end. A new key is another one.
    run_with(&ends, &live.manager, Mode::Apply, full.clone()).await?;
    run_with(&ends, &live.manager, Mode::Verify, full.clone()).await?;
    live.untouched(3).await?;
    live.run(Mode::Apply, &full).await?;
    live.untouched(4).await?;
    let new = key_in(&live.agent("two"))?;
    assert_ne!(new.public_key(), key.public_key());
    options(&new)?.connect(live.manager.url()).await?;
    hub::refused(&live.manager.url(), &key).await?;

    // Another key in its file is not taken for it.
    let file = live.agent("two");
    let text = fs::read_to_string(&file)?;
    write(&file, &key.render())?;
    for p in [&live.p, &live.without_two()] {
        let why = run_with(p, &live.manager, Mode::Apply, full.clone()).await;
        assert!(why.unwrap_err().to_string().contains("foreign"));
    }
    write(&file, &text)?;
    live.run(Mode::Verify, &full).await?;
    live.untouched(4).await
}

/// Cut off before each file that it writes, and between the file and the reload.
#[tokio::test]
async fn a_removal_of_an_agent_that_is_cut_off_ends_at_the_next_run() -> Result<()> {
    let full = hub::contracts()?;
    let (mut cuts, mut recorded) = (0, 0);
    loop {
        let live = with_agents().await?;
        let (key, others) = (key_in(&live.agent("two"))?, live.others()?);
        let ends = live.without_two();
        CUT.set(Some(cuts));
        let cut = run_with(&ends, &live.manager, Mode::Apply, full.clone()).await;
        CUT.set(None);
        let whole = cut.is_ok();
        if let Err(e) = cut {
            assert_eq!(e.to_string(), "cut off");
            cuts += 1;
        }
        live.untouched(live.manager.reloads.get() / 2).await?;
        // Once it has begun, no other profile goes on in its place.
        if Revocation::record(&live.paths.root, "two").exists() {
            recorded += 1;
            let why = live.run(Mode::Apply, &full).await.unwrap_err().to_string();
            assert!(
                why.contains("pending removal of the deploy agent of two"),
                "{why}"
            );
            let why = run_with(&ends, &live.manager, Mode::Verify, full.clone()).await;
            assert!(why.is_err());
        }
        run_with(&ends, &live.manager, Mode::Apply, full.clone()).await?;
        run_with(&ends, &live.manager, Mode::Verify, full.clone()).await?;
        live.two_is_out(&key, &others).await?;
        if whole {
            break;
        }
    }
    // Before the reload come the names that may run and the file, after it the name that runs.
    assert!(recorded >= 3 && cuts > recorded, "{cuts} {recorded}");

    let live = with_agents().await?;
    let (key, others) = (key_in(&live.agent("two"))?, live.others()?);
    let ends = live.without_two();
    live.manager.interrupt.set(true);
    let cut = run_with(&ends, &live.manager, Mode::Apply, full.clone()).await;
    assert_eq!(cut.unwrap_err().to_string(), "interrupted");
    // The file is without the key, and the hub has not read it.
    assert!(!live.conf()?.contains(&key.public_key()));
    options(&key)?.connect(live.manager.url()).await?;
    assert!(live.agent("two").exists());
    run_with(&ends, &live.manager, Mode::Apply, full.clone()).await?;
    live.two_is_out(&key, &others).await
}

#[tokio::test]
#[ignore = "needs the units' programs: sh real.sh"]
async fn a_worker_cannot_start_the_real_builder_or_tester_directly() -> Result<()> {
    use hgl_ai_kit::{adaptor::proc::NOTE_TOKEN_ENV, hub::relay::RELAY_ENV};

    let programs = PathBuf::from(std::env::var_os("HGL_V3_PROGRAMS").context("use real.sh")?);
    let live = Live::start(hub::contracts()?).await?;
    // A turn gets a relay endpoint and token. Its host file carries no hub login.
    let dir = OwnedDir::new("worker-direct-serve")?;
    let relay = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let config = dir.path().join("host.toml");
    write(&config, "")?;

    // If the worker supplies a host file and key of its own, the real hub
    // rejects the key. Never give the child the bridge or service credential.
    let worker = Credential::generate("worker")?;
    let url = live.manager.url();
    hub::refused(&url, &worker).await?;
    let key = dir.path().join("worker.cred");
    write(&key, &worker.render())?;
    let supplied = dir.path().join("supplied.toml");
    write(
        &supplied,
        &format!(
            "[hub]\nurl = {url:?}\ncredential = {:?}\n",
            key.to_str().context("worker key path")?,
        ),
    )?;

    for (unit, group) in [("builder", "build"), ("tester", "test")] {
        for (file, code, reason) in [
            (&config, 1, "[hub] of"),
            (&supplied, 10, "authorization violation"),
        ] {
            let mut command = tokio::process::Command::new(programs.join(unit));
            command
                .env_clear()
                .env("HOME", dir.path())
                .env("PATH", "/usr/bin:/bin")
                .env("HGL_AI_HOST_FILE", file)
                .env(RELAY_ENV, relay.local_addr()?.to_string())
                .env(NOTE_TOKEN_ENV, "fixture-turn-token")
                .args([group, "serve"])
                .kill_on_drop(true);
            // test-sleeps: exception: guard a hang while waiting for the service process to exit.
            let out = tokio::time::timeout(std::time::Duration::from_secs(60), command.output())
                .await
                .with_context(|| format!("{unit} did not exit"))??;
            let stderr = String::from_utf8(out.stderr)?;
            assert_eq!(out.status.code(), Some(code), "{unit}: {stderr}");
            assert!(
                stderr.to_ascii_lowercase().contains(reason),
                "{unit}: {stderr}"
            );
        }
    }
    Ok(())
}
