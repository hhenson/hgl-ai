//! v3's hub as the second server of a host (hgl-ai#2426), beside a stand-in
//! of v2's: another server with its own keys, store, commands and skills.
use super::*;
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
    let builder = plan
        .keys
        .users
        .iter()
        .find(|k| k.identity == "builder")
        .context("builder key")?;
    let clock = std::sync::Arc::new(ScriptedClock::at_epoch());
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    let saved = {
        let hub = NatsHub::connect_with(&manager.url(), builder, clock.clone()).await?;
        hub.doc_create("doc.builder.keep", serde_json::json!({"n": 1}))
            .await?;
        let foreign = hub
            .publish(Draft::new("evt.lander.landed", serde_json::json!({})))
            .await;
        assert!(matches!(foreign, Err(HubError::Denied { .. })));
        hub.doc_get("doc.builder.keep").await?.context("document")?
    };

    // A repeated apply starts no second server. A change restarts the one.
    let first = manager.hub.borrow().as_ref().unwrap().pid();
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.hub.borrow().as_ref().unwrap().pid(), first);
    p.file_mib += 1;
    manager.profile.file_mib = p.file_mib;
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.starts.get(), 2);
    v2.untouched().await?;

    // Stopped, v3 leaves v2 at work. Started again, it has its data, keys and grants.
    manager.hub.take().unwrap().stop_graceful();
    v2.untouched().await?;
    run(&p, &manager, Mode::Apply).await?;
    let hub = NatsHub::connect_with(&manager.url(), builder, clock).await?;
    let kept = hub.doc_get("doc.builder.keep").await?.context("lost")?;
    assert_eq!((kept.value, kept.revision), (saved.value, saved.revision));
    let accounts = |conf: &str| conf.split_once("accounts").unwrap().1.to_owned();
    let now = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert_eq!(accounts(&now), accounts(&conf));
    v2.untouched().await?;
    assert_eq!(v2.hub.pid(), pid);
    Ok(())
}

#[tokio::test]
async fn first_starts_are_judged_by_the_hubs_own_records() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let plan = Plan::build(&p, &paths, &manager.server, &hub::contracts()?)?;
    let (_, js) = plan.keys.admin(&manager.url()).await?;
    let mut s = crate::client::Settings::default();
    let row = async |s: &crate::client::Settings, name: &str, lander: bool| -> Result<_> {
        let rows = crate::components::records(&js, s, |unit| lander && unit == "lander").await?;
        Ok(rows
            .into_iter()
            .find(|c| c.name == format!("{name} first start")))
    };
    let level = |c: Option<hgl_ai_kit::Check>| c.map(|c| c.level);

    assert_eq!(level(row(&s, "tester", false).await?), Some(Level::Ok));
    assert_eq!(level(row(&s, "lander", false).await?), Some(Level::Ok));

    js.publish("evt.rules.changed", "one".into()).await?.await?;
    let dated = row(&s, "lander", false).await?.context("no date")?;
    let info = js.get_stream("EVT").await?.cached_info().clone();
    let end = info.state.first_timestamp.unix_timestamp() + info.config.max_age.as_secs() as i64;
    let end = hgl_ai_kit::Time::from_timestamp(end, 0).unwrap();
    assert_eq!(dated.level, Level::Warn);
    assert!(
        dated
            .detail
            .contains(&hgl_ai_kit::clock::utc_stamp(end).to_string()),
        "{dated:?}"
    );
    // Place 1 is gone, with a later event and with none.
    js.publish("evt.rules.changed", "two".into()).await?.await?;
    let events = js.get_stream("EVT").await?;
    events.delete_message(1).await?;
    assert_eq!(level(row(&s, "lander", false).await?), Some(Level::Fail));
    events.purge().await?;
    assert_eq!(level(row(&s, "lander", false).await?), Some(Level::Fail));
    // A lander that runs reports its evidence itself.
    assert_eq!(level(row(&s, "lander", true).await?), None);

    let kv = js.get_key_value("doc_tester").await?;
    kv.put("run.old", "older tester".into()).await?;
    assert_eq!(level(row(&s, "tester", false).await?), Some(Level::Fail));
    s.program.insert("tester".into(), "sha".into());
    assert_eq!(level(row(&s, "tester", false).await?), None);

    // A stopped service gets no ask, which would wait for its first start.
    s.host = p.host.clone();
    for app in ["rules", "lander"] {
        s.program.insert(app.into(), "sha".into());
    }
    let operator = plan.keys.users.iter().find(|k| k.identity == "operator");
    let clock = std::sync::Arc::new(hgl_ai_kit::UtcClock);
    let operator =
        NatsHub::connect_with(&manager.url(), operator.context("operator")?, clock).await?;
    let req = js.get_stream("REQ").await?;
    crate::doctor::service_checks(&req, &operator, &hub::contracts()?, &p.hosts(), &s, |_| {
        false
    })
    .await?;
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 0);
    Ok(())
}
