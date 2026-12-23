//! v3's hub as the second server of a host (hgl-ai#2426), beside a stand-in
//! of v2's: another server with its own keys, store, commands and skills.
use super::*;
use crate::{
    client::{Host, Settings, Stage},
    components::{self, Local},
    doctor,
};
use async_nats::jetstream;
use hgl_ai_kit::Level;
use std::collections::BTreeMap;

struct V2 {
    root: PathBuf,
    hub: hgl_ai_kit::testing::hub_process::TestHub,
    key: Credential,
    before: BTreeMap<PathBuf, (u32, Vec<u8>)>,
}

const FILES: [(&str, &str); 5] = [
    (".local/bin/hgl-ai", "#!/bin/sh\necho v2\n"),
    (".local/share/hgl-ai/hub.cred", "v2 key"),
    (".config/hgl-ai/host.toml", "[hub]\nurl = 'v2'\n"),
    (".config/systemd/user/hgl-ai-hub.service", "[Service]\n"),
    (".config/skills/hgl-ai/SKILL.md", "v2 commands"),
];

fn tree(dir: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let m = path.symlink_metadata()?;
        if m.is_dir() {
            tree(&path, out)?;
        } else {
            out.insert(path.clone(), (m.mode(), fs::read(&path)?));
        }
    }
    Ok(())
}

impl V2 {
    async fn start(dir: &Path) -> Result<Self> {
        let root = dir.join("v2-home");
        for (name, text) in FILES {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            write(&path, text)?;
        }
        let key = Credential::generate("v2")?;
        // The server writes its store and ports file outside the home.
        let run = dir.join("v2-run");
        let hub = HubOptions::conf(format!(
            "host: 127.0.0.1\nport: -1\njetstream {{ store_dir: \"{}\" }}\nauthorization {{ users: [ {{ nkey: \"{}\" }} ] }}\n",
            run.join("store").display(),
            key.public_key()
        ))
        .dir(run)
        .start();
        let mut before = BTreeMap::new();
        tree(&root, &mut before)?;
        let v2 = Self {
            root,
            hub,
            key,
            before,
        };
        // The same names as v3's, so a mix-up of the two would show.
        let js = v2.connect().await?;
        js.create_stream(jetstream::stream::Config {
            name: "EVT".into(),
            subjects: vec!["evt.>".into()],
            ..Default::default()
        })
        .await?;
        js.publish("evt.builder.built", "v2 work".into())
            .await?
            .await?;
        Ok(v2)
    }

    async fn connect(&self) -> Result<jetstream::Context> {
        let seed = self.key.keypair().seed()?;
        let client = async_nats::ConnectOptions::new()
            .nkey(seed)
            .connect(self.hub.url())
            .await?;
        Ok(jetstream::new(client))
    }

    // It answers on a new connection, with its one event and its files as before.
    async fn untouched(&self) -> Result<()> {
        let stream = self.connect().await?.get_stream("EVT").await?;
        assert_eq!(stream.cached_info().state.messages, 1);
        assert_eq!(&stream.get_raw_message(1).await?.payload[..], b"v2 work");
        let mut now = BTreeMap::new();
        tree(&self.root, &mut now)?;
        assert!(now == self.before, "v2's files changed");
        Ok(())
    }
}

async fn refused(url: &str, key: &Credential) -> Result<()> {
    let e = async_nats::ConnectOptions::new()
        .nkey(key.keypair().seed()?)
        .connect(url)
        .await
        .err()
        .context("a key of the other stack connected")?;
    assert_eq!(
        e.kind(),
        async_nats::ConnectErrorKind::AuthorizationViolation
    );
    Ok(())
}

#[tokio::test]
async fn v3_installs_restarts_and_stops_beside_v2() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let v2 = V2::start(dir.path()).await?;
    let pid = v2.hub.pid();

    // v2's port is taken, for the client and for the monitor.
    let mut taken = p.clone();
    taken.client = v2.hub.port();
    assert!(crate::linux::vacant(&taken).is_err());
    taken.client = 0;
    crate::linux::vacant(&taken)?;
    taken.monitor = v2.hub.port();
    assert!(crate::linux::vacant(&taken).is_err());

    let mut manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Prepare).await?;
    manager.interrupt.set(true);
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    v2.untouched().await?;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    v2.untouched().await?;

    let layout = hub::contracts()?;
    let plan = Plan::build(&p, &paths, &manager.server, &layout)?;
    for key in plan.keys.users.iter().chain([&plan.keys.admin]) {
        refused(v2.hub.url(), key).await?;
    }
    refused(&manager.url(), &v2.key).await?;
    let state = plan
        .keys
        .users
        .iter()
        .find(|k| k.identity == "state")
        .context("state key")?;
    let clock = std::sync::Arc::new(ScriptedClock::at_epoch());
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    let saved = {
        let hub = NatsHub::connect_with(&manager.url(), state, clock.clone()).await?;
        hub.doc_create("doc.state.keep", serde_json::json!({"n": 1}))
            .await?;
        let foreign = hub
            .publish(Draft::new("evt.lander.landed", serde_json::json!({})))
            .await;
        assert!(matches!(foreign, Err(HubError::Denied { .. })));
        hub.doc_get("doc.state.keep").await?.context("document")?
    };

    // A repeated apply starts no second server. A smaller store restarts the one.
    let first = manager.hub.borrow().as_ref().unwrap().pid();
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.hub.borrow().as_ref().unwrap().pid(), first);
    p.file_mib -= 1;
    manager.profile.file_mib = p.file_mib;
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.starts.get(), 2);
    v2.untouched().await?;

    // Stopped, v3 leaves v2 at work. Started again, it has its data, keys and grants.
    manager.hub.take().unwrap().stop_graceful();
    v2.untouched().await?;
    run(&p, &manager, Mode::Apply).await?;
    let hub = NatsHub::connect_with(&manager.url(), state, clock).await?;
    let kept = hub.doc_get("doc.state.keep").await?.context("lost")?;
    assert_eq!((kept.value, kept.revision), (saved.value, saved.revision));
    let accounts = |conf: &str| conf.split_once("accounts").unwrap().1.to_owned();
    let now = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert_eq!(accounts(&now), accounts(&conf));
    v2.untouched().await?;
    assert_eq!(v2.hub.pid(), pid);
    Ok(())
}

type Rows = Vec<(String, Level)>;

// The rows on the first starts and the restart, by name.
async fn records(js: &jetstream::Context, s: &Settings, lander: Local) -> Result<Rows> {
    let local = |unit: &str| {
        if unit == "lander" {
            lander
        } else {
            Local::Stopped
        }
    };
    let rows = components::records(js, s, local).await?;
    Ok(rows.into_iter().map(|c| (c.name, c.level)).collect())
}

const CHANGES: [(&str, &str); 2] = [
    ("tester", "hgl-ai#3193"),
    ("lander", "hgl-ai#2410/evt-made"),
];

#[tokio::test]
async fn first_starts_are_judged_by_the_hubs_own_records() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let plan = Plan::build(&p, &paths, &manager.server, &hub::contracts()?)?;
    let (_, js) = plan.keys.admin(&manager.url()).await?;
    let host = Host::open_at(p.home.clone(), false)?;
    let bootstrap = host.checked()?;
    let url = manager.url();
    let stage = async |unit: &str, change: &str| {
        let profile = format!(
            "host='one'\nuser='x'\nmachine='x'\nendpoint='x'\n[program.{unit}]\nincludes=['{change}']\nmanifest='x'\npath='x'\nsha256='x'\n"
        );
        let profile: Stage = toml::from_str(&profile)?;
        host.check_first_at(&profile, &bootstrap, &url).await
    };
    // `landing` asks before the upgrade that makes the newest key. That a key
    // is missing refuses a stage, and not this.
    let key = paths.root.join("credentials/receiver.cred");
    let admission = async |unit: &str, change: &str| {
        let stated = [(unit.to_owned(), vec![change.to_owned()])].into();
        let saved = fs::read(&key)?;
        fs::remove_file(&key)?;
        let staged = stage(unit, change).await.unwrap_err().to_string();
        assert!(!staged.contains("never admitted"), "{staged}");
        let asked = host
            .check_admission_on(&stated, async || Ok(js.clone()))
            .await;
        write(&key, std::str::from_utf8(&saved)?)?;
        asked
    };
    let mut s = Settings::default();
    let row = |name: &str, level| (name.to_owned(), level);
    let tester = |level| row("tester first start", level);
    let lander = |level| row("lander first start", level);
    let restart = row("lander restart", Level::Warn);

    let fresh = [tester(Level::Ok), lander(Level::Ok)];
    assert_eq!(records(&js, &s, Local::Stopped).await?, fresh);
    for (unit, change) in CHANGES {
        stage(unit, change).await?;
        admission(unit, change).await?;
    }

    js.publish("evt.rules.changed", "one".into()).await?.await?;
    let rows = components::records(&js, &s, |_| Local::Stopped).await?;
    let info = js.get_stream("EVT").await?.cached_info().clone();
    let end = info.state.first_timestamp.unix_timestamp() + info.config.max_age.as_secs() as i64;
    let end = hgl_ai_kit::Time::from_timestamp(end, 0).unwrap();
    let end = hgl_ai_kit::clock::utc_stamp(end).to_string();
    assert!(rows[1].level == Level::Warn && rows[1].detail.contains(&end));
    // Place 1 is gone, with a later event and with none.
    js.publish("evt.rules.changed", "two".into()).await?.await?;
    let events = js.get_stream("EVT").await?;
    let lost = [tester(Level::Ok), lander(Level::Fail)];
    events.delete_message(1).await?;
    assert_eq!(records(&js, &s, Local::Stopped).await?, lost);
    events.purge().await?;
    assert_eq!(records(&js, &s, Local::Unsure).await?, lost);
    // A lander that runs reports its evidence itself.
    assert_eq!(records(&js, &s, Local::Running).await?, [tester(Level::Ok)]);

    // An older tester's state. A program pin from an installer that did not
    // ask for the statement hides nothing, and no first stage passes over it.
    for (unit, change) in CHANGES {
        let kv = js.get_key_value(format!("doc_{unit}")).await?;
        kv.put("old", "state".into()).await?;
        let e = stage(unit, change).await.unwrap_err().to_string();
        assert!(e.contains("never admitted here"), "{e}");
        let e = admission(unit, change).await.unwrap_err().to_string();
        assert!(e.contains("never admitted here"), "{e}");
        // Deleted state was state.
        kv.purge("old").await?;
        assert!(stage(unit, change).await.is_err());
    }
    let foreign = [tester(Level::Fail), lander(Level::Fail)];
    for staged in [false, true] {
        if staged {
            s.program.insert("tester".into(), "sha".into());
            s.program.insert("lander".into(), "sha".into());
        }
        for state in [Local::Running, Local::Stopped] {
            assert_eq!(records(&js, &s, state).await?, foreign, "{staged}");
        }
    }

    // Admitted before it wrote: its own state, and a stop is no first start.
    for (unit, change) in CHANGES {
        components::admit(&mut s, unit, &[change.to_owned()])?;
    }
    assert_eq!(records(&js, &s, Local::Stopped).await?, [restart]);
    assert_eq!(records(&js, &s, Local::Running).await?, []);
    Ok(())
}

// An ask to a service that does not run would wait in REQ for its next start.
#[tokio::test]
async fn doctor_asks_no_service_that_it_cannot_see_running() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    p.other_hosts = vec!["second".into()];
    let manager = FixtureManager::new(&dir, server, &p);
    let layout = hub::workers(false)?;
    run_with(&p, &manager, Mode::Apply, layout.clone()).await?;
    let plan = Plan::build(&p, &paths, &manager.server, &layout)?;
    let (_, js) = plan.keys.admin(&manager.url()).await?;
    let mut s = Settings::default();
    s.host = p.host.clone();
    for app in ["rules", "lander", "bridge"] {
        s.program.insert(app.into(), "sha".into());
    }
    let operator = plan.keys.users.iter().find(|k| k.identity == "operator");
    let clock = std::sync::Arc::new(hgl_ai_kit::UtcClock);
    let operator =
        NatsHub::connect_with(&manager.url(), operator.context("operator")?, clock).await?;
    let req = js.get_stream("REQ").await?;
    for state in [Local::Stopped, Local::Unsure] {
        let checks =
            doctor::service_checks(&req, &operator, &layout, &p.hosts(), &s, |_| state).await?;
        let of = |name: &str| checks.iter().find(|c| c.name == name).map(|c| c.level);
        // The bridge of the second host has a key and no process here.
        assert_eq!(of("second bridge"), Some(Level::Warn));
        let here = (state == Local::Unsure).then_some(Level::Fail);
        for app in ["rules", "lander", "bridge"] {
            assert_eq!(of(app), here, "{app} {state:?}");
        }
        assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 0);
    }

    // A worker makes its readers itself. Before its first start none is missing.
    let mut worker = Settings::default();
    worker.host = p.host.clone();
    worker.program.insert("builder".into(), "sha".into());
    let rows = async |state| {
        let hosts = p.hosts();
        doctor::service_checks(&req, &operator, &layout, &hosts, &worker, |_| state).await
    };
    let failed = |checks: &[hgl_ai_kit::Check]| checks.iter().any(|c| c.level == Level::Fail);
    let before = rows(Local::Stopped).await?;
    assert!(!failed(&before) && before.iter().any(|c| c.name == "builder REQ"));
    for state in [Local::Running, Local::Unsure] {
        assert!(failed(&rows(state).await?), "{state:?}");
    }
    let shared = hgl_ai_kit::hub::nats::request_consumer("builder");
    req.create_consumer(jetstream::consumer::pull::Config {
        durable_name: Some(shared.clone()),
        description: Some("the requests of builder".into()),
        filter_subject: "req.builder.>".into(),
        ack_wait: hgl_ai_kit::hub::nats::ACK_WAIT,
        ..Default::default()
    })
    .await?;
    // One that ran and lost a reader is not new.
    assert!(failed(&rows(Local::Stopped).await?));
    req.delete_consumer(&shared).await?;

    // The first read after the row, for the lander's records, is unsure. The
    // next ones agree with the row again.
    s.program.retain(|app, _| app == "lander");
    let state = |active: &str, file: &str| {
        components::units(&format!(
            "Id=hgl-v3-lander.service\nActiveState={active}\nUnitFileState={file}"
        ))
    };
    let (on, off) = (state("active", "enabled"), state("inactive", "disabled"));
    let gone = components::Units::new();
    for (row, between) in [
        (&on, &gone),
        (&on, &off),
        (&on, &state("active", "disabled")),
        (&off, &gone),
        (&off, &state("inactive", "enabled")),
    ] {
        let first = std::cell::Cell::new(true);
        let read = |_: &str| if first.replace(false) { between } else { row }.clone();
        let local = components::watch(row, read);
        components::records(&js, &s, &local).await?;
        assert!(!first.get());
        let checks =
            doctor::service_checks(&req, &operator, &layout, &p.hosts(), &s, &local).await?;
        let lander = checks.iter().find(|c| c.name == "lander");
        assert_eq!(lander.map(|c| c.level), Some(Level::Fail), "{between:?}");
        assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 0);
    }
    Ok(())
}
