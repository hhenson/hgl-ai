//! `install rights` on a hub that runs, with every v3 service connected (hgl-ai#4104).
use super::*;
use crate::rights::Request;

const EXTRA: &str = "req.state.extra";
const NOTES: &str =
    "[[access]]\ntarget = { kind = \"subjects\", subject = \"note.>\" }\naccess = \"w\"\n";

fn version(n: u8) -> String {
    format!("{n:040x}")
}

/// The files of a version, with a request more that `rules` may send, or without.
fn files(extra: bool) -> Result<serde_json::Value> {
    let mut out = serde_json::Map::new();
    for entry in fs::read_dir("../../contracts")? {
        let path = entry?.path().join("hub.toml");
        if !path.is_file() {
            continue;
        }
        let mut text = fs::read_to_string(&path)?;
        let name = path.strip_prefix("../..")?.to_str().context("path")?;
        if extra && name == "contracts/state/hub.toml" {
            text += &format!("[[request]]\nname = \"{EXTRA}\"\nsenders = [\"rules\"]\n");
        }
        if extra && name == "contracts/rules/hub.toml" {
            text += NOTES;
        }
        out.insert(name.into(), text.into());
    }
    out.insert("units/rules/unit.toml".into(), "name = \"rules\"\n".into());
    Ok(out.into())
}

fn request(in_use: &[u8], given: &[(u8, bool)]) -> Result<Request> {
    let mut texts = serde_json::Map::new();
    for (n, extra) in given {
        texts.insert(version(*n), files(*extra)?);
    }
    let in_use: Vec<_> = in_use.iter().map(|n| version(*n)).collect();
    let text = serde_json::json!({"in_use": {"rules": in_use}, "files": {"rules": texts}});
    Request::read(text.to_string().as_bytes())
}

impl Live {
    async fn give(&self, request: Request) -> Result<Vec<Left>> {
        give_rights(&self.p, &self.manager, request).await
    }

    async fn apply(&self) -> Result<()> {
        run(&self.p, &self.manager, Mode::Apply).await
    }
}

async fn may_ask(rules: &NatsHub) -> Result<bool> {
    // One that the hub takes waits in REQ, and nobody answers it.
    let ask = Draft::new(EXTRA, serde_json::json!({}));
    match rules.request(ask, rules.clock().now()).await {
        Err(HubError::Denied { .. }) => Ok(false),
        asked => Ok(asked.map(|_| true)?),
    }
}

async fn may_note(rules: &NatsHub) -> Result<bool> {
    let note = Draft::new("note.note", serde_json::json!({}));
    match rules.send_note("desk", note).await {
        Err(HubError::Denied { .. }) => Ok(false),
        sent => Ok(sent.map(|_| true)?),
    }
}

#[tokio::test]
async fn rights_come_and_go_while_every_connection_stays() -> Result<()> {
    let live = Live::start(hub::contracts()?).await?;
    let rules = live.connect("rules").await?;
    let receiver = live.connect("receiver").await?;
    assert!(!may_ask(&rules).await?);

    // The ordinary one of two rights.
    let left = live.give(request(&[1], &[(1, true)])?).await?;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!((&*left[0].of, &*left[0].right), ("rules", "writing note.>"));
    live.untouched(1).await?;
    assert!(may_ask(&rules).await? && !may_note(&rules).await?);
    // What was left out is no drift.
    run(&live.p, &live.manager, Mode::Verify).await?;
    // Again it changes nothing.
    live.give(request(&[1], &[])?).await?;
    live.untouched(1).await?;

    // A person gives the other, by an installer that is older than the version.
    live.apply().await?;
    live.untouched(2).await?;
    assert!(may_ask(&rules).await? && may_note(&rules).await?);
    assert_eq!(live.give(request(&[1, 2], &[(2, false)])?).await?, []);
    live.untouched(2).await?;
    assert!(may_ask(&rules).await? && may_note(&rules).await?);

    // Both go with the last version, from the same connection.
    live.give(request(&[2], &[])?).await?;
    live.untouched(3).await?;
    assert!(!may_ask(&rules).await? && !may_note(&rules).await?);
    live.apply().await?;
    run(&live.p, &live.manager, Mode::Verify).await?;
    live.untouched(3).await?;
    receiver.doc_get("doc.receiver.check").await?;
    Ok(())
}

#[tokio::test]
async fn doctor_takes_the_rights_of_the_record_for_the_hubs() -> Result<()> {
    let live = Live::start(hub::contracts()?).await?;
    live.give(request(&[1], &[(1, true)])?).await?;
    let conf = fs::read_to_string(live.paths.root.join("nats.conf"))?;
    assert!(conf.contains(EXTRA));
    let host = crate::client::Host::open_at(live.p.home.clone(), false)?;
    let p = &live.p;
    let settings = crate::client::Settings::bootstrap(&p.host, &p.account, &hub::endpoint(&conf)?);
    let (_, _, name) = host.audit(&settings)?;
    assert_eq!(name, live.name);
    // Without the record it is a drift.
    fs::remove_file(live.paths.root.join(rights::FILE))?;
    assert!(host.audit(&settings).is_err());
    // As long as it is open, it holds the hub's lock.
    let why = live.give(request(&[1], &[])?).await.unwrap_err();
    assert!(why.to_string().contains("another installer owns"), "{why}");
    drop(host);
    let why = live.give(request(&[1], &[])?).await.unwrap_err();
    assert!(why.to_string().contains("other rights than this"), "{why}");
    Ok(())
}

#[tokio::test]
async fn more_than_rights_is_refused_and_writes_nothing() -> Result<()> {
    let live = Live::start(before("receiver")?).await?;
    let files = live.files()?;
    let why = live.give(request(&[1], &[(1, true)])?).await.unwrap_err();
    assert!(why.to_string().contains("run install apply first"), "{why}");
    assert!(live.files()? == files);
    live.untouched(0).await?;
    live.apply().await?;
    live.give(request(&[1], &[(1, true)])?).await?;
    live.untouched(2).await?;

    // Another setting beside the rights, including one a reload could take.
    let files = live.files()?;
    for change in [
        |p: &mut Profile| p.memory_mib -= 1,
        |p: &mut Profile| p.memory_mib += 1,
        |p: &mut Profile| p.stream_consumers += 1,
    ] {
        let mut other = live.p.clone();
        change(&mut other);
        let req = request(&[2], &[(2, false)])?;
        let why = give_rights(&other, &live.manager, req).await;
        let why = why.unwrap_err().to_string();
        assert!(why.contains("run install apply first"), "{why}");
        assert!(live.files()? == files);
    }

    // A key that root keeps, and a hub that does not start with its host.
    let by_root = live.p.home.join("by-root");
    DirBuilder::new().mode(0o700).create(&by_root)?;
    let kept = hub::Kept {
        account: live.p.account.clone(),
        home: live.p.home.clone(),
        key: Credential::generate("release")?.public_key(),
    };
    let key = by_root.join(hub::kept_file("release"));
    write(&key, &toml::to_string(&kept)?)?;
    let nothing = || Request::read(&b"{\"in_use\": {}}"[..]);
    let why = live.give(nothing()?).await.unwrap_err().to_string();
    assert!(why.contains("more than rights would change"), "{why}");
    fs::remove_file(key)?;
    live.manager.enabled.set(false);
    let why = live.give(nothing()?).await.unwrap_err().to_string();
    assert!(why.contains("is not enabled"), "{why}");
    assert!(!live.manager.enabled.get() && live.files()? == files);
    live.manager.enabled.set(true);
    live.give(nothing()?).await?;
    live.untouched(2).await
}

/// hgl-ai#5418: a hub from before hgl-ai#5403 that already has a rights record must not
/// silently gain `jetstream.limits` from `install rights`.
#[tokio::test]
async fn pre_5403_hub_with_rights_record_refuses_install_rights() -> Result<()> {
    let live = Live::start(hub::contracts()?).await?;
    live.give(request(&[1], &[(1, true)])?).await?;
    live.untouched(1).await?;

    let conf = live.conf()?;
    let line = "  limits { default_max_consumers: 10000 }\n";
    let (_, orig_body) = conf.split_once('\n').unwrap();
    let body = orig_body.replacen(line, "", 1);
    assert_ne!(body, orig_body);
    let pre_name = hub::text_generation(&format!("server_name: x\n{body}"))?;
    let pre_conf = format!("server_name: {pre_name}\n{body}");
    write(&live.paths.root.join("nats.conf"), &pre_conf)?;
    write(&live.paths.root.join("generation"), &pre_name)?;
    live.manager.launch(&pre_conf);

    let files = live.files()?;
    let (_, synthesized) = profile(&live.p.home)?;
    assert_eq!(synthesized.stream_consumers, 10_000);
    let req = request(&[2], &[(2, false)])?;
    let why = give_rights(&synthesized, &live.manager, req)
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("more than rights would change"), "{why}");
    assert!(live.files()? == files);
    Ok(())
}

/// hgl-ai#5418: an interrupted `install apply` that wrote a new limit before `SIGHUP`
/// must not be activated by `install rights`.
#[tokio::test]
async fn pending_limit_reload_from_interrupted_apply_is_refused_by_install_rights() -> Result<()> {
    let live = Live::start(hub::contracts()?).await?;
    live.give(request(&[1], &[(1, true)])?).await?;
    live.untouched(1).await?;

    let mut raised = live.p.clone();
    raised.stream_consumers = 20_000;
    live.manager.interrupt.set(true);
    let err = run(&raised, &live.manager, Mode::Apply).await.unwrap_err();
    assert_eq!(err.to_string(), "interrupted");
    live.untouched(1).await?;

    let files = live.files()?;
    let (_, disk) = profile(&live.p.home)?;
    assert_eq!(disk.stream_consumers, 20_000);
    let req = request(&[2], &[(2, false)])?;
    let why = give_rights(&disk, &live.manager, req)
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("run install apply first"), "{why}");
    assert!(live.files()? == files);
    live.untouched(1).await?;

    let mut bigger = live.p.clone();
    bigger.memory_mib *= 2;
    live.manager.interrupt.set(true);
    let err = run(&bigger, &live.manager, Mode::Apply).await.unwrap_err();
    assert_eq!(err.to_string(), "interrupted");
    let files = live.files()?;
    let (_, disk) = profile(&live.p.home)?;
    assert_eq!(disk.memory_mib, bigger.memory_mib);
    let req = request(&[2], &[(2, false)])?;
    let why = give_rights(&disk, &live.manager, req)
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("run install apply first"), "{why}");
    assert!(live.files()? == files);
    live.untouched(1).await
}

/// Cut off before each file, and so also between the file and the reload.
#[tokio::test]
async fn a_cut_off_change_of_rights_ends_at_the_next_run() -> Result<()> {
    // Before the candidate, the record, the names that may run, the file and the name that
    // runs. The last run is whole.
    for cuts in [0, 1, 2, 3, 4, 5] {
        let live = Live::start(hub::contracts()?).await?;
        live.give(request(&[1], &[(1, true)])?).await?;
        let rules = live.connect("rules").await?;
        assert!(may_ask(&rules).await?);
        CUT.set(Some(cuts));
        let cut = live.give(request(&[2], &[(2, false)])?).await;
        CUT.set(None);
        live.untouched(live.manager.reloads.get() / 2).await?;
        match cut {
            Ok(_) => assert_eq!(cuts, 5),
            Err(e) => assert_eq!((e.to_string().as_str(), cuts < 5), ("cut off", true)),
        }
        live.give(request(&[2], &[(2, false)])?).await?;
        live.untouched(live.manager.reloads.get() / 2).await?;
        assert!(!may_ask(&rules).await?);
    }
    Ok(())
}

/// hgl-ai#7911: a hub from before the sweep.
#[tokio::test]
async fn the_sweep_keeps_no_right_back_and_joins_a_hub_in_use() -> Result<()> {
    let mut live = Live::start(hub::contracts()?).await?;
    let unit = live.paths.unit(sweep::ROLE);
    let text = fs::read_to_string(&unit)?;
    fs::remove_file(&unit)?;
    let sweeps = live.manager.sweeps.get();
    live.give(request(&[1], &[(1, false)])?).await?;
    live.untouched(0).await?;
    assert!(!unit.exists() && live.manager.sweeps.get() == sweeps);

    // No service stops for it, and the hub reads nothing again.
    live.apply().await?;
    live.untouched(0).await?;
    assert_eq!(fs::read_to_string(&unit)?, text);
    assert_eq!(live.manager.sweeps.get(), sweeps + 1);

    // So are its settings.
    let file = live.paths.root.join(sweep::FILE);
    assert!(!file.exists());
    let wanted = sweep::Settings::of(Some("marker_hours = 48"))?;
    live.p.sweep = Some(wanted.clone());
    let verify = run(&live.p, &live.manager, Mode::Verify).await;
    assert!(
        verify
            .unwrap_err()
            .to_string()
            .contains("run install apply")
    );
    live.apply().await?;
    run(&live.p, &live.manager, Mode::Verify).await?;
    // A profile that names none leaves them.
    live.p.sweep = None;
    live.apply().await?;
    assert_eq!(
        sweep::Settings::of(Some(&fs::read_to_string(&file)?))?,
        wanted
    );
    live.untouched(0).await
}
