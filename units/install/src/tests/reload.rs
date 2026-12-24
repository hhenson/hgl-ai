//! A hub that runs takes what is added while every v3 service stays connected, and what is
//! taken away only once they are stopped (hgl-ai#4080).
use super::*;
use crate::managed::CUT;
use std::sync::{Arc, atomic::Ordering};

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

impl Live {
    async fn start(layout: Layout) -> Result<Self> {
        let (dir, p, paths, server) = setup()?;
        let manager = FixtureManager::new(&dir, server, &p);
        run_with(&p, &manager, Mode::Apply, layout).await?;
        manager.busy.replace(vec!["rules".into(), "state".into()]);
        enabled(&paths, "rules")?;
        let mut all = vec![];
        for entry in fs::read_dir(paths.root.join("credentials"))? {
            let text = fs::read_to_string(entry?.path())?;
            let key = Credential::parse(&text).map_err(|_| anyhow::anyhow!("key"))?;
            let options = async_nats::ConnectOptions::new()
                .nkey(key.keypair().seed()?)
                .custom_inbox_prefix(key.inbox_prefix());
            all.push((key.identity.clone(), options.connect(manager.url()).await?));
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
    let deploy = live.connect("deploy").await?;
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
    let (answer, done) = tokio::join!(live.health(&deploy), served(&state, &mut asks, change));
    done?;
    assert!(matches!(answer?, hgl_ai_kit::Answer::Reply(_)));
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

    // A larger store, which `health` reads from the running hub.
    for more in [
        |p: &mut Profile| p.file_mib *= 2,
        |p: &mut Profile| p.memory_mib *= 2,
    ] {
        more(&mut live.p);
        more(&mut live.manager.profile);
        live.run(Mode::Apply, &layout).await?;
    }
    live.untouched(4).await?;

    // A host more, and all kinds at once.
    live.p.other_hosts = vec!["two".into()];
    live.p.file_mib += 1;
    live.manager.profile.file_mib += 1;
    let mut row = layout.requests[0].clone();
    row.name = "req.state.extra".into();
    row.senders = vec!["rules".into()];
    layout.requests.push(row);
    live.run(Mode::Apply, &layout).await?;
    live.untouched(5).await?;
    live.connect("bridge.two").await?;
    live.run(Mode::Verify, &layout).await?;
    live.run(Mode::Apply, &layout).await?;
    live.untouched(5).await?;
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
