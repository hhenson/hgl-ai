//! What the operator does around a first start (hgl-ai#2426): stage a service,
//! correct it later, and run commands of their own.
use super::*;
use crate::client::{Host, INTERRUPT, Repin, Stage, digest};
use futures::StreamExt;
use hgl_ai_kit::{About, Deliveries, Level, Reply, Seat};
use serde_json::json;
use std::{collections::BTreeMap, os::fd::AsRawFd as _, sync::Arc, time::Duration};

const LANDING: &str = "[landing]\noverriders=['operator']\n[github.gate.demo]\ntier3_paths=[]\n\
    [github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";

pub(super) struct Beside {
    pub(super) dir: OwnedDir,
    pub(super) p: Profile,
    pub(super) base: PathBuf,
    // Those of the hub, for as long as it can start again.
    _ports: [Port; 2],
    // The hub ends with it.
    pub(super) manager: FixtureManager,
}

pub(super) fn said(program: &str, arg: &str) -> Result<String> {
    let out = Command::new(program).arg(arg).output()?;
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// A port that is held for a server until it listens there, and after. The socket never
/// listens, so Linux lets one that also has SO_REUSEADDR, as every server's here, bind
/// beside it, and gives the port to nobody who asks for any.
pub(super) struct Port(pub(super) u16, #[allow(dead_code)] tokio::net::TcpSocket);

pub(super) fn port() -> Result<Port> {
    let socket = tokio::net::TcpSocket::new_v4().context("port: new_v4")?;
    socket.set_reuseaddr(true).context("port: reuseaddr")?;
    let addr = "127.0.0.1:0".parse()?;
    socket.bind(addr).context("port: bind 127.0.0.1:0")?;
    let local = socket.local_addr().context("port: local_addr")?;
    Ok(Port(local.port(), socket))
}

/// It fails if Linux did not hold the port, or refused it to its server.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "each test with such a port is Linux only"
)]
fn a_held_port_is_its_servers_alone() -> Result<()> {
    let Port(held, _socket) = port().context("hold a port")?;
    // Without SO_REUSEADDR as with it: both ask for any port, which is never this one.
    let any = tokio::net::TcpSocket::new_v4().context("any: new_v4")?;
    let addr = "127.0.0.1:0".parse()?;
    any.bind(addr).context("any: bind 127.0.0.1:0")?;
    let got = any.local_addr().context("any: local_addr")?;
    assert_ne!(got.port(), held);
    let other = tokio::net::TcpSocket::new_v4().context("other: new_v4")?;
    assert!(other.bind(([127, 0, 0, 1], held).into()).is_err());
    // Twice, as a server that starts again. The standard library sets it too.
    // Hold a duplicate descriptor across the next bind, as a child forked before its
    // exec would, so shutdown(SHUT_RDWR) is exercised too.
    let mut held_open = Vec::with_capacity(2);
    for attempt in 1..=2 {
        let what = |step| format!("{step} server listener #{attempt} on 127.0.0.1:{held}");
        let server = std::net::TcpListener::bind(("127.0.0.1", held));
        let server = server.with_context(|| what("bind"))?;
        held_open.push(server.try_clone().with_context(|| what("clone"))?);
        // Another test may be starting a process, which has a copy of this socket until
        // its exec. End the listening itself, not only this descriptor.
        // SAFETY: the descriptor is open for the whole call.
        let ended = unsafe { libc::shutdown(server.as_raw_fd(), libc::SHUT_RDWR) };
        if ended != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| what("shutdown"));
        }
    }
    drop(held_open);
    Ok(())
}

impl Beside {
    async fn new() -> Result<Self> {
        Self::with(hub::contracts()?, &[]).await
    }

    pub(super) async fn with(layout: Layout, others: &[&str]) -> Result<Self> {
        let (dir, mut p, _, server) = setup()?;
        p.other_hosts = others.iter().map(|h| h.to_string()).collect();
        let ports = [
            port().context("Beside: hold client port")?,
            port().context("Beside: hold monitor port")?,
        ];
        let [client, monitor] = [ports[0].0, ports[1].0];
        [p.client, p.monitor] = [client, monitor];
        p.account = said("id", "-un")?;
        p.machine = said("uname", "-n")?;
        let manager = FixtureManager::new(&dir, server, &p);
        let run = run_with(&p, &manager, Mode::Apply, layout).await;
        run.with_context(|| format!("Beside: hub on :{client} / :{monitor}"))?;
        let base = p.home.join(".local/share/hgl-v3");
        Ok(Self {
            dir,
            p,
            base,
            _ports: ports,
            manager,
        })
    }

    pub(super) fn url(&self) -> String {
        format!("nats://127.0.0.1:{}", self.p.client)
    }

    pub(super) fn head(&self) -> String {
        format!(
            "host='one'\nmachine='{}'\nuser='{}'\nendpoint='{}'\n",
            self.p.machine,
            self.p.account,
            self.url()
        )
    }

    // `unit`'s name in a profile here, and its host where each host has its own.
    fn role(unit: &str) -> Result<(String, Option<&'static str>)> {
        let mut units = hub::contracts()?.units.into_iter();
        Ok(match units.any(|u| u.unit == unit && u.per_host) {
            true => (format!("{unit}.one"), Some("one")),
            false => (unit.to_owned(), None),
        })
    }

    // `unit`'s table, with a private copy of `bytes` as its reviewed build.
    fn program(&self, unit: &str, bytes: &[u8], more: &str) -> Result<String> {
        let sha = digest(bytes);
        let path = self.dir.path().join(format!("{unit}-{}", &sha[..12]));
        fs::write(&path, bytes)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        // The packed tests have no other unit's directory.
        let text = match unit {
            "rules" => include_str!("../../../rules/unit.toml").to_owned(),
            "release" => include_str!("../../../release/unit.toml").to_owned(),
            _ => fs::read_to_string(Path::new("..").join(unit).join("unit.toml"))?,
        };
        let manifest = self.dir.path().join(format!("{unit}.toml"));
        write(&manifest, &text)?;
        Ok(format!(
            "[program.'{}']\npath='{}'\nsha256='{sha}'\nmanifest='{}'\n{more}",
            Self::role(unit)?.0,
            path.display(),
            manifest.display()
        ))
    }

    fn stage(&self, tables: &str, stopped: bool) -> Result<()> {
        let s: Stage = toml::from_str(&format!("{}{tables}", self.head()))?;
        Host::open_at(self.p.home.clone(), false)?.stage_with(s, |_, _| stopped)
    }

    pub(super) fn staged(&self, file: &str) -> Result<String> {
        Ok(fs::read_to_string(self.base.join("services").join(file))?)
    }

    /// Each file of the home, but for the hub's own store.
    fn files(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let (mut out, mut dirs) = (BTreeMap::new(), vec![self.p.home.clone()]);
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                let kind = path.symlink_metadata()?;
                if kind.is_dir() && !path.ends_with("jetstream") {
                    dirs.push(path);
                } else if kind.is_file() {
                    out.insert(path.strip_prefix(&self.p.home)?.into(), fs::read(&path)?);
                }
            }
        }
        Ok(out)
    }

    /// What `install release FILE` leaves for this home: root keeps the public half of the
    /// unit's key, and the hub knows it.
    async fn release_installed(&self) -> Result<Credential> {
        let key = Credential::generate("release")?;
        let by_root = self.p.home.join("by-root");
        DirBuilder::new().mode(0o755).create(&by_root)?;
        let kept = toml::to_string(&hub::Kept {
            account: self.p.account.clone(),
            home: self.p.home.clone(),
            key: key.public_key(),
        })?;
        write(&by_root.join("release-key.toml"), &kept)?;
        run(&self.p, &self.manager, Mode::Apply).await?;
        Ok(key)
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the hub's host is Linux only")]
async fn restaging_adds_the_scheduler_key_to_the_pinned_operator_file() -> Result<()> {
    let f = Beside::new().await?;
    let table = "[limits]\nadaptor_seconds=600\n";
    f.stage(table, false)?;
    let file = f.base.join("operator.toml");
    let wanted = fs::read_to_string(&file)?;
    let mut cfg: toml::Table = toml::from_str(&wanted)?;
    let scheduler = cfg.remove("scheduler").context("missing scheduler")?;
    for (id, hub) in [("operator", &cfg["hub"]), ("scheduler", &scheduler["hub"])] {
        let key = f.base.join(format!("nats/credentials/{id}.cred"));
        assert_eq!(hub["url"].as_str(), Some(f.url().as_str()));
        assert_eq!(hub["credential"].as_str(), key.to_str());
        Credential::load(id, &key)?;
    }
    for unit in ["rules", "state", "usage", "lander"] {
        assert_eq!(cfg[unit]["hub"], cfg["hub"]);
    }

    // Recreate the old file and its matching pin. A different pinned file
    // must not grant the installer permission to change the operator's key.
    let key = file.strip_prefix(&f.p.home)?.to_str().unwrap();
    let pin = |text: &str| -> Result<()> {
        let mut host = Host::open_at(f.p.home.clone(), false)?;
        let mut settings = host.tables["install"].clone();
        settings["files"][key]["sha"] = digest(text.as_bytes()).into();
        host.save(&settings.try_into()?)?;
        write(&file, text)
    };
    let old = toml::to_string(&cfg)?;
    cfg["hub"]["credential"] = "other.cred".into();
    pin(&toml::to_string(&cfg)?)?;
    let err = f.stage(table, false).unwrap_err();
    assert!(err.to_string().contains("staged artifact changed"), "{err}");
    pin(&old)?;
    INTERRUPT.set(Some("operator.toml"));
    let interrupted = f.stage(table, false);
    INTERRUPT.set(None);
    assert!(interrupted.unwrap_err().to_string().contains("interrupted"));
    assert_eq!(fs::read_to_string(&file)?, old);
    f.stage(table, false)?;
    assert_eq!(fs::read_to_string(&file)?, wanted);
    let staged = f.files()?;
    f.stage(table, false)?;
    assert_eq!(f.files()?, staged);
    Ok(())
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "services with settings are Linux only")]
async fn a_staged_service_is_replaced_only_where_its_table_says_so() -> Result<()> {
    let f = Beside::new().await?;
    let table = |code: &str, note: &str, replace: bool| {
        let more = format!("replace={replace}\n[program.rules.settings]\nnote='{note}'\n");
        f.program("rules", code.as_bytes(), &more)
    };
    let (old, new) = ("#!/bin/sh\necho old\n", "#!/bin/sh\necho new\n");
    let state =
        || -> Result<(String, String)> { Ok((f.staged("bin/rules")?, f.staged("rules.toml")?)) };
    f.stage(&table(old, "one", false)?, false)?;
    let first = state()?;
    // The same table again changes nothing, with the word and without.
    for replace in [true, false] {
        f.stage(&table(old, "one", replace)?, false)?;
        assert_eq!(state()?, first);
    }

    for (code, note) in [(old, "two"), (new, "one")] {
        let e = f.stage(&table(code, note, false)?, true).unwrap_err();
        assert!(e.to_string().contains("say replace = true"), "{e}");
        assert_eq!(state()?, first);
    }
    // Settings may change under a running service, which reads some of them live.
    f.stage(&table(old, "two", true)?, false)?;
    assert_eq!(f.staged("bin/rules")?, old);
    assert!(f.staged("rules.toml")?.contains("note = \"two\""));
    let second = state()?;
    let e = f.stage(&table(new, "two", true)?, false).unwrap_err();
    assert!(e.to_string().contains("rules is not seen stopped"), "{e}");
    assert_eq!(state()?, second);

    // Cut off between the program and its settings. Both sides are known, but
    // only the same table may go on.
    INTERRUPT.set(Some("services/rules.toml"));
    let next = table(new, "three", true)?;
    assert!(f.stage(&next, true).is_err());
    INTERRUPT.set(None);
    assert_eq!(state()?, (new.to_owned(), second.1.clone()));
    let other = f
        .stage("[limits]\nadaptor_seconds=600\n", true)
        .unwrap_err();
    assert!(
        other.to_string().contains("Repeat its stage first"),
        "{other}"
    );
    f.stage(&next, true)?;
    assert!(f.staged("rules.toml")?.contains("note = \"three\""));
    f.stage("[limits]\nadaptor_seconds=600\n", true)?;

    // A file that changed by itself is no replacement.
    write(&f.base.join("services/rules.toml"), "changed")?;
    let e = f.stage(&next, true).unwrap_err();
    assert!(e.to_string().contains("artifact drift"), "{e}");
    Ok(())
}

// hgl-ai#4444. The real program is in `the_operator_reads_a_run_with_the_real_release`.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the hub's host is Linux only")]
async fn the_releases_command_is_staged_without_its_service_or_a_key() -> Result<()> {
    let f = Beside::new().await?;
    let table = |code: &str, more: &str| f.program("release", code.as_bytes(), more);
    let (old, new) = ("#!/bin/sh\necho old\n", "#!/bin/sh\necho new\n");
    let before = f.files()?;
    let settings = "[program.release.settings]\nlist='/l'\n";
    let e = f.stage(&table(old, settings)?, false).unwrap_err();
    assert!(e.to_string().contains("install release FILE"), "{e}");
    assert!(f.files()? == before, "a refused stage wrote something");

    // Stopped between the program and its unit.toml, and staged again.
    INTERRUPT.set(Some("release/unit.toml"));
    let cut = f.stage(&table(old, "")?, false);
    INTERRUPT.set(None);
    assert!(cut.is_err());
    f.stage(&table(old, "")?, false)?;
    let unit = Path::new(".local/bin/v3/units/release");
    let (program, manifest) = (unit.join("bin/hgl-ai-release"), unit.join("unit.toml"));
    let of_the_unit = || -> Result<Vec<PathBuf>> {
        let all = f.files()?.into_keys();
        Ok(all
            .filter(|p| p.to_string_lossy().contains("release") && !p.starts_with("by-root"))
            .collect())
    };
    assert_eq!(of_the_unit()?, [program.clone(), manifest]);
    let staged = || fs::read_to_string(f.p.home.join(&program));
    assert_eq!(staged()?, old);
    let host = Host::open_at(f.p.home.clone(), false)?;
    let s = host.settings()?;
    assert!(!s.program.contains_key("release"));
    let groups = s.command_groups(&host)?;
    assert_eq!(groups, [("release".into(), "release".into())].into());
    // Doctor asks no service of it here, and only compares the command.
    let (rows, _) = crate::doctor::run(&host).await?;
    let names = rows.iter().map(|c| c.name.as_str());
    let names: Vec<_> = names.filter(|n| n.contains("release")).collect();
    assert_eq!(names, ["release command"]);
    drop(host);

    // No service has to stop for a newer program, but its table has to say so.
    let e = f.stage(&table(new, "")?, false).unwrap_err();
    assert!(e.to_string().contains("say replace = true"), "{e}");
    assert_eq!(staged()?, old);
    f.stage(&table(new, "replace=true\n")?, false)?;
    assert_eq!(staged()?, new);

    // The same after `install release FILE`, whose key and hub stay as they are.
    f.release_installed().await?;
    let hubs = || -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut all = f.files()?;
        all.retain(|p, _| p.starts_with("by-root") || p.starts_with(".local/share/hgl-v3/nats"));
        Ok(all)
    };
    let kept = hubs()?;
    f.stage(&table(new, "")?, false)?;
    f.stage(&table(old, "replace=true\n")?, false)?;
    assert_eq!(staged()?, old);
    assert!(
        hubs()? == kept,
        "a stage changed what root or the hub keeps"
    );
    assert_eq!(of_the_unit()?.len(), 2);
    Ok(())
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the hub's host is Linux only")]
async fn doctor_shows_the_running_hubs_store_against_the_figures_in_force() -> Result<()> {
    use hgl_ai_kit::Level;
    let f = Beside::new().await?;
    // As doctor does: each run opens the host and reads the settings again.
    let rows = || -> Result<Vec<hgl_ai_kit::Check>> {
        let host = Host::open_at(f.p.home.clone(), false)?;
        let limits = host.settings()?.limits;
        let sys = &crate::sys::RealSystem;
        Ok(crate::store::checks(sys, &host, &limits))
    };
    let row = || -> Result<hgl_ai_kit::Check> { Ok(rows()?.remove(0)) };
    f.stage("[limits]\nadaptor_seconds=600\n", true)?;
    let all = rows()?;
    assert_eq!(all.len(), 2);
    let first = &all[0];
    assert_eq!(first.level, Level::Ok, "{}", first.line());
    assert!(first.detail.contains("of 0.3 GB used"), "{}", first.detail);
    assert!(first.detail.contains("warns from 60%"), "{}", first.detail);
    assert_eq!(
        all[1].line(),
        "ok   hub consumers: 10000 per stream (stream_consumers of the hub's profile)"
    );

    // 3 MB of the store's 256 MiB, in the stream that filled the live hub.
    let host = Host::open_at(f.p.home.clone(), false)?;
    let (keys, ..) = host.audit(&host.settings()?)?;
    drop(host);
    let (_, js) = keys.admin(&f.url()).await?;
    for n in 0..6 {
        let subject = format!("{}.fill.{n}", hgl_ai_kit::hub::nats::REPLY_PREFIX);
        js.publish(subject, vec![b'x'; 500_000].into())
            .await?
            .await?;
    }
    f.stage(
        "[limits]\nstore_warn_percent=1\nstore_fail_percent=2\n",
        true,
    )?;
    let warned = row()?;
    assert_eq!(warned.level, Level::Warn, "{}", warned.line());
    assert!(warned.detail.contains(", 1%; warns from 1%"));

    // A refused figure leaves those in force.
    assert!(f.stage("[limits]\nstore_warn_percent=2\n", true).is_err());
    assert_eq!(row()?.line(), warned.line());
    Ok(())
}

// The v3 user's half of `install landing --policy`. Root's half is played in
// `owner::tests`.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "services with settings are Linux only")]
async fn the_pinned_policy_follows_the_file_and_no_stage_replaces_it() -> Result<()> {
    let f = Beside::new().await?;
    // This login stands for root, and this folder is the last that is checked.
    fs::set_permissions(f.dir.path(), fs::Permissions::from_mode(0o700))?;
    let policy = f.dir.path().join("landing.toml");
    let new = format!("{LANDING}[github.gate.demo.units.more]\nverdicts=['linux-x86_64']\n");
    let table = |text: &str| {
        let (path, sha) = (policy.display(), digest(text.as_bytes()));
        format!("[limits]\nadaptor_seconds=600\n[landing]\npath='{path}'\nsha256='{sha}'\n")
    };
    // The packed tests have no other unit's directory.
    let service = |name: &str, list: &str, more: &str| -> Result<String> {
        let (path, manifest) = (f.dir.path().join(name), f.dir.path().join("reader.toml"));
        let code = b"#!/bin/sh\n";
        fs::write(&path, code)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let text = format!(
            "name='{name}'\njob='x'\nplatforms=['linux-x86_64','linux-arm64']\ncommands=[]\n{list}\n"
        );
        write(&manifest, &text)?;
        Ok(format!(
            "[program.{name}]\npath='{}'\nsha256='{}'\nmanifest='{}'\n{more}",
            path.display(),
            digest(code),
            manifest.display()
        ))
    };
    let id = "file.lander.landing.v1";
    let lander = service(
        "lander",
        &format!("provides=['{id}']\nconsumes=[]"),
        "includes=['hgl-ai#2410/evt-made']\n",
    )?;
    write(&policy, LANDING)?;
    f.stage(&format!("{}{lander}", table(LANDING)), true)?;
    let list = format!("provides=[]\nconsumes=['{id}']");
    f.stage(&service("coordinator", &list, "")?, true)?;

    let pin = |now: &str, known: &str, write: bool| -> Result<()> {
        let sha = |text: &str| digest(text.as_bytes());
        Host::open_at(f.p.home.clone(), false)?.repin(&Repin {
            path: policy.clone(),
            now: sha(now),
            known: vec![sha(known)],
            write,
        })
    };
    let pinned = || -> Result<String> {
        let settings = Host::open_at(f.p.home.clone(), false)?.settings()?;
        Ok(settings.landing.context("no pin")?.sha256)
    };
    // Without root's file neither the pin nor a stage moves.
    assert!(pin(&new, LANDING, true).is_err());
    assert!(f.stage(&table(&new), true).is_err());
    assert_eq!(pinned()?, digest(LANDING.as_bytes()));
    write(&policy, &new)?;
    let e = f.stage(&table(&new), true).unwrap_err().to_string();
    assert!(
        e.contains("already pinned") && e.contains("--policy"),
        "{e}"
    );
    let e = pin(&new, "third", true).unwrap_err().to_string();
    assert!(e.contains("neither the old nor the new"), "{e}");
    pin(&new, LANDING, false)?;
    assert_eq!(pinned()?, digest(LANDING.as_bytes()));
    pin(&new, LANDING, true)?;
    pin(&new, LANDING, true)?;
    assert_eq!(pinned()?, digest(new.as_bytes()));
    // The readers keep their settings, which name the same path.
    f.stage(&table(&new), true)?;
    let e = f.stage(&table(LANDING), true).unwrap_err().to_string();
    assert!(e.contains("already pinned"), "{e}");
    let host = Host::open_at(f.p.home.clone(), false)?;
    let (rows, _) = crate::doctor::run(&host).await?;
    let row = rows.iter().find(|c| c.name == "landing");
    assert_eq!(row.context("landing")?.level, Level::Ok);
    drop(host);

    // The forge adaptor gets the path from the stage alone, by its own word for it.
    let own = service(
        "forge",
        &list,
        "[program.forge.settings]\nlanding_settings='/x'\n",
    )?;
    let e = f.stage(&own, true).unwrap_err().to_string();
    assert!(
        e.contains("reserved service setting landing_settings"),
        "{e}"
    );
    f.stage(&service("forge", &list, "")?, true)?;
    let mut host = Host::open_at(f.p.home.clone(), false)?;
    let settings = host.settings()?;
    let row = |host: &Host| crate::doctor::policy_row(host, &settings).context("landing");
    let named = crate::doctor::adaptor(&host)?;
    assert_eq!(named["landing_settings"].as_str(), policy.to_str());
    let same = row(&host)?;
    assert_eq!(same.level, Level::Ok, "{}", same.line());
    // One that an earlier release staged has no path. Doctor names each that differs.
    let file = f.base.join("services/forge.toml");
    let text = fs::read_to_string(&file)?;
    let less: Vec<_> = text
        .lines()
        .filter(|l| !l.starts_with("landing_settings"))
        .collect();
    let named = policy.display().to_string();
    let elsewhere = text.replace(&named, "/elsewhere/landing.toml");
    assert_ne!(elsewhere, text);
    let ask = Repin {
        path: policy.clone(),
        now: digest(new.as_bytes()),
        known: vec![],
        write: false,
    };
    host.repin(&ask)?;
    for (left, why) in [
        (Some(less.join("\n")), "forge: divergent policy"),
        (Some(elsewhere), "forge: divergent policy"),
        (None, "forge: missing service file"),
    ] {
        match left {
            Some(left) => write(&file, &left)?,
            None => fs::remove_file(&file)?,
        }
        let other = row(&host)?;
        assert_eq!(other.level, Level::Fail);
        assert!(other.detail.contains(why), "{}", other.line());
        // New rules wait for it: the first question of `--policy` is refused.
        let e = host.repin(&ask).unwrap_err().to_string();
        assert!(e.contains(why) && e.contains("replace = true"), "{e}");
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            DirBuilder::new().mode(0o700).recursive(true).create(&to)?;
            copy(&entry.path(), &to)?;
        } else {
            write(&to, &fs::read_to_string(entry.path())?)?;
        }
    }
    Ok(())
}

/// Take the bind that the coordinator asks for, as the bridge does, and give the
/// worker's seat, its login and its model.
async fn bound(bridge: &NatsHub, binds: &mut Deliveries) -> Result<(Seat, String, String)> {
    let d = binds.next().await.context("no bind")??;
    let request = d.message.clone().ok().context("a bind")?;
    assert_eq!(request.env.kind, "req.bridge.bind");
    let mut binding = request.body.clone();
    let worker = binding.as_object_mut().and_then(|b| b.remove("worker"));
    let seat: Seat = serde_json::from_value(worker.context("worker")?)?;
    let parts = json!(seat);
    let doc = json!({"seat": seat, "repo": parts["repo"], "issue": parts["issue"], "bindings": [binding]});
    let key = format!(
        "doc.bridge.seat.{}",
        seat.key().map_err(anyhow::Error::msg)?
    );
    bridge.doc_create(&key, doc).await?;
    let reply = Reply::done().body(&request.env.id);
    bridge.answer(&request, reply).await?;
    d.ack().await?;
    let word = |key: &str| -> Result<String> {
        Ok(request.body[key].as_str().context("binding")?.to_owned())
    };
    let (login, model) = (word("account")?, word("model")?);
    Ok((seat, login, model))
}

/// Take the seat's next note, of this kind, and give its place.
async fn noted(bridge: &NatsHub, seat: &Seat, kind: &str) -> Result<u64> {
    let durable = seat.key().map_err(anyhow::Error::msg)?.replace('.', "-");
    let mut notes = bridge.note_inbox(&durable, seat).await?.deliveries;
    let d = notes.next().await.context("no note")??;
    let note = d.message.as_ref().ok().context("a note")?;
    assert_eq!(note.env.kind, kind);
    let seq = note.place.seq;
    d.ack().await?;
    Ok(seq)
}

/// Wait until the lander's queue lists an ask for this pull request.
async fn asked(operator: &NatsHub, pr: u64) -> Result<serde_json::Value> {
    let mut queue = operator.doc_watch("doc.lander.queue.demo").await?;
    loop {
        let doc = queue.next().await.context("no queue")??;
        let mut asks = doc.value["asks"].as_array().into_iter().flatten();
        if let Some(ask) = asks.find(|a| a["pr"] == pr) {
            return Ok(ask.clone());
        }
    }
}

/// The event that the coordinator's first decision to land this pull request answers.
async fn land_trigger(js: &async_nats::jetstream::Context, pr: u64) -> Result<u64> {
    let config = async_nats::jetstream::consumer::pull::Config {
        filter_subject: "evt.coordinator.decision".into(),
        ..Default::default()
    };
    let events = js.get_stream("EVT").await?.create_consumer(config).await?;
    let mut decisions = events.messages().await?;
    loop {
        let message = decisions.next().await.context("no decision")??;
        let event: serde_json::Value = serde_json::from_slice(&message.payload)?;
        if event["env"]["about"]["pr"] == pr && event["body"]["action"] == "land" {
            return event["body"]["trigger"].as_u64().context("no trigger");
        }
    }
}

/// A pull request that is still open after its clean review.
struct Reviewed {
    /// Those of the author and the reviewer.
    logins: [String; 2],
    reviewer: Seat,
    change: About,
    repo: About,
    issue: u64,
}

impl Reviewed {
    /// Close it with its issue: other rules would review one that is open again.
    async fn close(self, forge: &NatsHub, bridge: &NatsHub) -> Result<()> {
        let at = "2026-12-20T09:00:00Z";
        let shut = json!({"kind": "pull-request-closed", "closed_at": at});
        let shut = Draft::new("evt.forge.pr", shut).about(self.change);
        forge.publish(shut).await?;
        let closed = json!({"kind": "issue-closed", "number": self.issue, "closed_at": at});
        let closed = Draft::new("evt.forge.issue", closed).about(self.repo);
        forge.publish(closed).await?;
        noted(bridge, &self.reviewer, "note.closed").await?;
        Ok(())
    }
}

/// Play the forge and the bridge from a ready issue through its clean review to the
/// lander's ask. It gives the place of the clean receipt too.
async fn first_review(
    [forge, bridge, operator]: [&NatsHub; 3],
    binds: &mut Deliveries,
    issue: u64,
) -> Result<(Reviewed, u64)> {
    let of = |kind: &str| -> Result<serde_json::Value> {
        let path = format!("../../contracts/{kind}.json");
        Ok(serde_json::from_str::<serde_json::Value>(&fs::read_to_string(path)?)?["body"].clone())
    };
    let repo = About {
        repo: Some("demo".into()),
        ..About::default()
    };
    let mut labels = of("forge/evt.forge.issue.v1.examples/ok/labelled")?;
    labels["number"] = json!(issue);
    labels["names"] = json!(["complexity:standard", "ready", "risk:ordinary"]);
    let labels = Draft::new("evt.forge.issue", labels).about(repo.clone());
    forge.publish(labels).await?;
    let (author, login, model) = bound(bridge, binds).await?;
    noted(bridge, &author, "note.assign").await?;

    let task = About {
        issue: Some(issue),
        ..repo.clone()
    };
    let head = format!("{issue:040x}");
    let change = About {
        pr: Some(issue + 100),
        head: Some(head.clone()),
        ..task.clone()
    };
    let family = |model: &str| match model {
        "model-a" | "model-b" => Ok("claude"),
        "model-c" => Ok("gpt"),
        "model-d" => Ok("gemini"),
        _ => anyhow::bail!("no family for {model}"),
    };
    let mut turn = of("bridge/evt.bridge.turn.v2.examples/ok/ended")?;
    turn["id"] = json!(format!("20261219T083000Z-one-impl-demo-{issue}-1-1"));
    turn["host"] = json!("one");
    turn["family"] = json!(family(&model)?);
    turn["model"] = json!(model);
    turn["account"] = json!(login);
    turn["seat"] = json!(author);
    turn["task"] = json!({"repo": "demo", "issue": issue});
    turn["target"] = json!({"kind": "tree", "repo": "demo", "issue": issue});
    turn["end_head"] = json!(head);
    let turn = Draft::new("evt.bridge.turn", turn).v(2).about(task);
    bridge.publish(turn).await?;
    for name in ["unlabelled", "opened-with-files", "read"] {
        let mut body = of(&format!("forge/evt.forge.pr.v1.examples/ok/{name}"))?;
        // A change to the contracts waits for the designer's read, and nobody plays that.
        if body["files"].is_array() {
            body["files"] = json!(["units/demo/src/main.rs"]);
        }
        let event = Draft::new("evt.forge.pr", body).about(change.clone());
        forge.publish(event).await?;
    }
    let ready = Draft::new("evt.roles.ready", json!({"text": "Ready"}))
        .from_parts(author, "implementor")
        .binding(&login, &model);
    bridge.publish(ready.about(change.clone())).await?;
    let (reviewer, second, model) = bound(bridge, binds).await?;
    let request = noted(bridge, &reviewer, "note.review").await?;
    let main = "b".repeat(40);
    let receipt = json!({
        "repo": "demo", "pr": issue + 100, "head": head, "main": main, "reviewer": reviewer,
        "family": family(&model)?, "model": model, "verdict": "clean", "evidence": "Read whole.",
        "receipt_checkout": {"request": request, "base": "main", "main": main},
    });
    let receipt = Draft::new("evt.roles.receipt", receipt)
        .v(2)
        .from_parts(reviewer.clone(), "reviewer")
        .binding(&second, &model);
    let clean = bridge.publish(receipt.about(change.clone())).await?;
    let ask = asked(operator, issue + 100).await?;
    assert_eq!((&ask["issue"], &ask["head"]), (&json!(issue), &json!(head)));
    let reviewed = Reviewed {
        logins: [login, second],
        reviewer,
        change,
        repo,
        issue,
    };
    Ok((reviewed, clean.place.seq))
}

struct Running(Vec<(&'static str, std::process::Child)>);
impl Drop for Running {
    fn drop(&mut self) {
        for (_, child) in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The staged launcher and the operator command use distinct keys. A real
/// scheduler answers doctor and publishes a tick deploy can read.
#[tokio::test]
#[ignore = "needs the scheduler program: sh real.sh"]
async fn the_real_scheduler_serves_from_a_stage() -> Result<()> {
    let bin = PathBuf::from(std::env::var_os("HGL_V3_PROGRAMS").context("use real.sh")?);
    let f = Beside::new().await?;
    let table = f.program("scheduler", &fs::read(bin.join("scheduler"))?, "")?;
    f.stage(&table, false)?;
    let service: toml::Table = toml::from_str(&f.staged("scheduler.toml")?)?;
    let commands: toml::Table = toml::from_str(&fs::read_to_string(f.base.join("operator.toml"))?)?;
    assert_eq!(service.len(), 1);
    assert_eq!(service["scheduler"], commands["scheduler"]);
    let unit = fs::read_to_string(
        f.p.home
            .join(".config/systemd/user/hgl-v3-scheduler.service"),
    )?;
    assert!(unit.contains("After=hgl-v3-rules.service hgl-v3-deploy.service "));
    assert!(unit.contains("hgl-v3-rules-b.service"));
    assert!(unit.contains("ExecStart=%h/.local/share/hgl-v3/bin/scheduler\n"));
    let connect = async |id: &str| -> Result<NatsHub> {
        let key = Credential::load(id, &f.base.join(format!("nats/credentials/{id}.cred")))?;
        Ok(NatsHub::connect_with(&f.url(), &key, Arc::new(hgl_ai_kit::UtcClock)).await?)
    };
    let operator = connect("operator").await?;
    let deploy = connect("deploy").await?;
    let rules = connect("rules").await?;
    let now = rules.clock().now();
    let at = hgl_ai_kit::clock::utc_stamp(now);
    // No automatic slot can race this manual one.
    let later = now.timestamp() + 86400;
    rules
        .doc_create(
            "doc.rules.rules",
            json!({"schedules": {"roll": {
                "name": "roll", "by": "operator", "at": at,
                "spec": {"schedule": {"at": {"at": later}},
                         "grace": 60, "not_after": 120}
            }}}),
        )
        .await?;
    let child = Command::new(f.base.join("bin/scheduler"))
        .env_clear()
        .env("HOME", &f.p.home)
        .spawn()?;
    let _running = Running(vec![("scheduler", child)]);
    let checks =
        crate::doctor::service_within(&operator, "scheduler", None, Duration::from_secs(120))
            .await?;
    assert!(
        checks
            .iter()
            .any(|row| row.name == "scheduler lease" && row.detail.starts_with("held"))
    );
    let command =
        f.p.home
            .join(".local/bin/v3/units/scheduler/bin/hgl-ai-scheduler");
    let mut ticks = deploy
        .consume("deploy", &["evt.scheduler.tick".into()])
        .await?;
    let out = tokio::process::Command::new(command)
        .args(["schedule", "trigger", "roll"])
        .env_clear()
        .env("HOME", &f.p.home)
        .env("HGL_AI_HOST_FILE", f.base.join("operator.toml"))
        .output()
        .await?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tick = ticks.next().await.context("no tick")??;
    let event = tick.message.as_ref().ok().context("malformed tick")?;
    assert_eq!(event.env.kind, "evt.scheduler.tick");
    assert_eq!(event.env.sender, "scheduler");
    assert_eq!(event.body["schedule"], "roll");
    assert_eq!(event.body["manual"], true);
    tick.ack().await?;
    Ok(())
}

const COMMANDS: [&str; 7] = [
    "cap",
    "tree",
    "checks",
    "cli",
    "roles",
    "seat-claude",
    "seat-codex",
];
const SERVICES: [&str; 14] = [
    "rules",
    "state",
    "usage",
    "coordinator",
    "lander",
    "builder",
    "tester",
    "deploy",
    "notifier",
    "console",
    "scheduler",
    "watcher",
    "owner",
    "forge",
];

/// The README's first block of this language below these words.
fn example(below: &'static str, language: &str) -> Result<&'static str> {
    let text = include_str!("../../README.md").split_once(below);
    text.and_then(|(_, text)| text.split_once(&format!("```{language}\n")))
        .and_then(|(_, text)| text.split_once("```"))
        .map(|(block, _)| block)
        .context(below)
}

/// hgl-ai#4444: the operator's `hgl-ai release` from a stage, with the real front and the
/// real program. No unit's suite runs it.
#[tokio::test]
#[ignore = "needs the units' programs: sh real.sh"]
async fn the_operator_reads_a_run_with_the_real_release() -> Result<()> {
    let bin = PathBuf::from(std::env::var_os("HGL_V3_PROGRAMS").context("use real.sh")?);
    let f = Beside::new().await?;
    let mut tables = String::new();
    for unit in ["cli", "release"] {
        tables += &f.program(unit, &fs::read(bin.join(unit))?, "")?;
    }
    f.stage(&tables, false)?;
    // The service's part, played: its login writes a run.
    let key = f.release_installed().await?;
    let service = NatsHub::connect_with(&f.url(), &key, Arc::new(hgl_ai_kit::UtcClock)).await?;
    let stopped =
        include_str!("../../../../contracts/release/doc.release.run.v1.examples/ok/stopped.json");
    let stopped = serde_json::from_str(stopped)?;
    service
        .doc_create("doc.release.run.hgraph", stopped)
        .await?;

    let front = |words: &[&str]| -> Result<std::process::Output> {
        Ok(Command::new(f.base.join("bin/hgl-ai"))
            .args(words)
            .env_clear()
            .env("HOME", &f.p.home)
            .env("HGL_AI_HOST_FILE", f.base.join("operator.toml"))
            .output()?)
    };
    let help = front(&["--json", "help"])?;
    assert!(help.status.success(), "{help:?}");
    let help: serde_json::Value = serde_json::from_slice(&help.stdout)?;
    let mut groups = help["groups"].as_array().context("groups")?.iter();
    let listed = groups.any(|g| g["group"] == "release" && g["unit"] == "release");
    assert!(listed, "{help}");
    let status = front(&["release", "status"])?;
    assert!(status.status.success(), "{status:?}");
    let status = String::from_utf8(status.stdout)?;
    assert!(status.contains("hgraph: publishing 0.9.42"), "{status}");
    assert!(status.contains("hgl-ai release again hgraph"), "{status}");

    // The service does not start here: there is no `[release]`, and no key of its own.
    let serve = front(&["release", "serve"])?;
    let why = String::from_utf8_lossy(&serve.stderr);
    assert!(
        !serve.status.success() && why.contains("[release]"),
        "{why}"
    );
    let credentials = f.base.join("nats/credentials");
    assert!(credentials.join("operator.cred").exists());
    assert!(!credentials.join("release.cred").exists());
    Ok(())
}

/// The programs of the other units on this installer's files. `real.sh` builds
/// them and runs this. No unit's suite does.
#[tokio::test]
#[ignore = "needs the units' programs: sh real.sh"]
async fn the_real_services_start_from_a_stage() -> Result<()> {
    // Against a hang alone: each wait in it is for an event.
    let whole = Duration::from_secs(900);
    tokio::time::timeout(whole, real_services())
        .await
        .context("the real services gave no sign for too long")?
}

async fn real_services() -> Result<()> {
    let bin = PathBuf::from(std::env::var_os("HGL_V3_PROGRAMS").context("use real.sh")?);
    let f = Beside::new().await?;
    // This login stands for root, and this folder is the last that is checked.
    fs::set_permissions(f.dir.path(), fs::Permissions::from_mode(0o700))?;
    copy(Path::new("../../contracts"), &f.base.join("contracts"))?;
    let policy = f.dir.path().join("landing.toml");
    write(&policy, LANDING)?;
    let signer = Credential::generate("signer")?;
    let private = |name: &str, text: &str| -> Result<String> {
        let path = f.p.home.join(name);
        write(&path, text)?;
        Ok(path.display().to_string())
    };
    let word = "0123456789abcdef0123456789abcdef";
    let hook = port().context("real_services: hold forge hook port")?;
    let forge = format!(
        "url='http://127.0.0.1:{}/hook'\nevents=['pull_request','push','issues']\n\
         secret_file='{}'\ntoken_file='{}'\napi_base='http://127.0.0.1:1/api/v1'\nowner='owner'\n\
         repositories=['demo']\nmain_branch='main'\nreview_bot='bot'\n{}",
        hook.0,
        private("hook.secret", word)?,
        private("forge.token", word)?,
        example("**The first task.**", "toml")?
    );
    let notices = example("**The owner's notices.**", "toml")?;
    let (_, notices) = notices
        .split_once("[program.notifier.settings]\n")
        .context("notices")?;
    let notices = notices.replace(
        "/path/to/slack.url",
        &private("slack.url", "http://127.0.0.1:1/x")?,
    );
    let page = port().context("real_services: hold console page port")?;
    let console = example("**The owner's page.**", "toml")?;
    // `install console` needs root. Without its sign-in the page also runs from a stage.
    let (_, console) = console.split_once("[settings]").context("page")?;
    let (console, _) = console
        .split_once("[settings.sign_in]")
        .context("sign-in")?;
    let console = console.replace("PORT", &page.0.to_string());
    let owner = example("**Words to a seat, and what is stuck.**", "toml")?;
    let (_, owner) = owner
        .split_once("[program.owner.settings]\n")
        .context("owner")?;
    let settings = |unit: &str| -> Result<String> {
        Ok(match unit {
            "owner" => owner.into(),
            "notifier" => notices.clone(),
            "console" => console.clone(),
            "forge" => forge.clone(),
            "coordinator" => "bind_seconds=60\n".into(),
            "builder" => "toolchain='fixture'\n".into(),
            "lander" => format!(
                "full_name='owner/{{repo}}'\nforge={{url='http://127.0.0.1:1/{{repo}}.git',credential='{}'}}\n\
                 mirror={{url='http://127.0.0.1:1/m/{{repo}}.git'}}\n",
                private("lander.auth", "Basic eDp5\n")?
            ),
            "deploy" => format!(
                "repo='hgl-ai'\nsigner='{}'\nkeys={{install=['{}']}}\n",
                private("signer.cred", &signer.render())?,
                signer.public_key()
            ),
            _ => String::new(),
        })
    };
    // Stage takes no input that others can change, and a checkout may be such.
    let manifest = f.dir.path().join("archived.toml");
    write(&manifest, include_str!("../../../rules/unit.toml"))?;
    let mut tables = format!(
        "[landing]\npath='{}'\nsha256='{}'\n[tree]\nclone_url='https://example.invalid/{{repo}}'\n\
         [manifests.\"{}\"]\n\"rules/unit.toml\"={{path='{}',sha256='{}'}}\n",
        policy.display(),
        digest(LANDING.as_bytes()),
        "a".repeat(40),
        manifest.display(),
        digest(&fs::read(&manifest)?)
    );
    for unit in COMMANDS.into_iter().chain(SERVICES) {
        let includes = match unit {
            "tester" => "includes=['hgl-ai#3193']\n",
            "lander" => "includes=['hgl-ai#2410/evt-made']\n",
            _ => "",
        };
        tables += &f.program(unit, &fs::read(bin.join(unit))?, includes)?;
        let own = settings(unit)?;
        if !own.is_empty() {
            tables += &format!("[program.'{}'.settings]\n{own}", Beside::role(unit)?.0);
        }
    }
    f.stage(&tables, true)?;

    // Doctor on this host with nothing started, as before the first start.
    // The user manager here is the tester's own and knows none of the services.
    let host = Host::open_at(f.p.home.clone(), false)?;
    let (rows, unreachable) = crate::doctor::run(&host).await?;
    assert!(!unreachable);
    let bad = |c: &&hgl_ai_kit::Check| c.level == Level::Fail;
    let bad: Vec<_> = rows.iter().filter(bad).map(|c| c.line()).collect();
    // With a worker for each host, doctor asks for every reader from the start.
    let mut waits = vec![];
    for unit in crate::requests::WORKERS {
        if Beside::role(unit)?.1.is_some() {
            waits.push(format!("FAIL req_{unit}: missing shared reader;"));
            waits.push(format!("FAIL req_{unit}~one: missing addressed reader;"));
            waits.push(format!("FAIL {unit}: health skipped"));
        }
    }
    assert_eq!(bad.len(), waits.len(), "{bad:#?}");
    for row in &waits {
        assert!(bad.iter().any(|b| b.starts_with(row)), "{row} {bad:#?}");
    }
    drop(host);

    let log = |unit: &str| f.dir.path().join(format!("{unit}.log"));
    let start = |unit: &'static str| -> Result<_> {
        let out = fs::File::create(log(unit))?;
        let child = Command::new(f.base.join("bin").join(unit))
            .env_clear()
            .env("HOME", &f.p.home)
            .stdout(out.try_clone()?)
            .stderr(out)
            .spawn()?;
        Ok((unit, child))
    };
    let mut running = Running(vec![]);
    for unit in SERVICES {
        running.0.push(start(unit)?);
    }
    let key = f.base.join("nats/credentials/operator.cred");
    let key = Credential::load("operator", &key)?;
    let operator = NatsHub::connect_with(&f.url(), &key, Arc::new(hgl_ai_kit::UtcClock)).await?;
    let guard = Duration::from_secs(120);
    // The adaptor asks its forge first, and none answers here. It has read all
    // its settings by then.
    let (_, mut adaptor) = running.0.pop().context("forge")?;
    assert!(!adaptor.wait()?.success());
    assert_eq!(
        fs::read_to_string(log("forge"))?,
        "Error: forge request was not sent\n"
    );
    for (unit, _) in &running.0 {
        let (_, host) = Beside::role(unit)?;
        let checks = crate::doctor::service_within(&operator, unit, host, guard).await;
        let checks = checks.with_context(|| fs::read_to_string(log(unit)).unwrap_or_default())?;
        for check in checks.iter().filter(|c| c.level == Level::Fail) {
            // Until the rules are in, which the operator sets.
            assert_eq!(check.name, "coordinator pool", "{}", check.line());
        }
    }

    // The operator's own commands, through the staged front.
    let command = |program: PathBuf, words: &[&str]| -> Result<String> {
        let out = Command::new(program)
            .args(words)
            .env_clear()
            .env("HOME", &f.p.home)
            .env("HGL_AI_HOST_FILE", f.base.join("operator.toml"))
            .output()?;
        let error = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "{words:?}: {error}");
        Ok(String::from_utf8(out.stdout)?)
    };
    let front = |words: &[&str]| command(f.base.join("bin/hgl-ai"), words);
    front(&["hold", "set", "--all", "--reason", "first start"])?;
    assert!(front(&["hold", "list"])?.contains("first start"));
    front(&["hold", "clear", "--all"])?;
    for words in [
        &["rules", "show"][..],
        &["status"],
        &["usage", "show"],
        &["schedule", "list"],
        &["watcher", "check"],
        &["thread", "list"],
        &["build", "list"],
        &["test", "list"],
    ] {
        front(words)?;
    }
    // The runbook's list is the one of a new hub, and `set` takes it.
    let given = example("**The owner's notices.**", "sh")?;
    let (_, rows) = given.split_once("rules set urgent '").context("urgent")?;
    let (rows, _) = rows.split_once('\'').context("urgent")?;
    let rows: serde_json::Value = serde_json::from_str(rows)?;
    let new = operator
        .doc_get("doc.rules.rules")
        .await?
        .context("rules")?;
    assert_eq!(new.value["urgent"], rows);
    front(&[
        "rules",
        "set",
        "urgent",
        &rows.to_string(),
        "--reason",
        "all rows",
    ])?;
    let checks = crate::doctor::service_within(&operator, "notifier", None, guard).await?;
    let row = |name: &str| checks.iter().find(|c| c.name == format!("notifier {name}"));
    for name in ["settings", "delivery"] {
        let check = row(name).context(name)?;
        assert_eq!(check.level, Level::Ok, "{}", check.line());
    }
    assert!(row("channels").is_none());
    let urgent = row("urgent").context("urgent")?.line();
    assert!(urgent.contains("evt.coordinator.decision"), "{urgent}");
    // The owner's page is there, with the documents of the services beside it.
    let checks = crate::doctor::service_within(&operator, "console", None, guard).await?;
    for name in ["settings", "documents"] {
        let check = checks.iter().find(|c| c.name == format!("console {name}"));
        let check = check.context(name)?;
        assert_eq!(check.level, Level::Ok, "{}", check.line());
    }
    let url = format!("http://127.0.0.1:{}/healthz", page.0);
    let out = Command::new("curl").args(["-fsS", &url]).output()?;
    assert!(out.status.success(), "{out:?}");
    // Not through the front, which passes its group word on.
    let lander =
        f.p.home
            .join(".local/bin/v3/units/lander/bin/hgl-ai-lander");
    assert_eq!(
        command(lander.clone(), &["pending"])?,
        "No open Land asks.\n"
    );
    // The runbook's rules, first and later, once the bridge has reported their
    // logins.
    let key = f.base.join("nats/credentials/bridge.one.cred");
    let key = Credential::load("bridge.one", &key)?;
    let bridge = NatsHub::connect_with(&f.url(), &key, Arc::new(hgl_ai_kit::UtcClock)).await?;
    let key = f.base.join("nats/credentials/forge.cred");
    let key = Credential::load("forge", &key)?;
    let adaptor = NatsHub::connect_with(&f.url(), &key, Arc::new(hgl_ai_kit::UtcClock)).await?;
    let mut binds = bridge.requests("bridge").await?;
    let js = admin(&f.p).await?;
    for (heading, issue, author, reviewer) in [
        ("## First rules", 12, "claude-a", "claude-b"),
        ("### Later: Codex and AGY", 13, "codex-a", "agy-a"),
    ] {
        let text = example(heading, "json")?.replace("\"host-a\"", "\"one\"");
        let rules: serde_json::Value = serde_json::from_str(&text)?;
        // In the order of the text, as the runbook says.
        let mut keys: Vec<_> = rules.as_object().context("rules")?.iter().collect();
        keys.sort_by_key(|(key, _)| text.find(&format!("\n  \"{key}\"")));
        // A map's rows, whole or one by one.
        let rows = |map: &str| -> Vec<(String, serde_json::Value)> {
            let mut rows = vec![];
            for (key, value) in &keys {
                if let Some(name) = key.strip_prefix(&format!("{map}.")) {
                    rows.push((name.to_owned(), (*value).clone()));
                }
            }
            let whole = rules.pointer(&format!("/{}", map.replace('.', "/")));
            let whole = whole.and_then(|v| v.as_object()).into_iter().flatten();
            rows.extend(whole.map(|(k, v)| (k.clone(), v.clone())));
            rows
        };
        let (accounts, guards) = (rows("accounts"), rows("usage_dispatch.guards"));
        assert_eq!(accounts.len(), 2);
        for (name, row) in accounts {
            let own = guards.iter().find(|(_, g)| g["profile"] == *name);
            let (_, own) = own.with_context(|| format!("no guard for {name}"))?;
            assert_eq!(own["runtime"], row["runtime"]);
            let runtime = row["runtime"].as_str().context("runtime")?;
            let account = own["account"].as_str().context("account")?;
            let now = hgl_ai_kit::clock::utc_stamp(bridge.clock().now());
            let windows = own["limits"].as_array().context("limits")?.iter();
            let buckets: Vec<_> = windows
                .map(|l| json!({"scope": l["scope"], "window": l["window"], "used_pct": 1}))
                .collect();
            let separate = match runtime {
                "claude" => json!({"available": true, "how": "env", "name": "CLAUDE_CONFIG_DIR"}),
                "codex" => json!({"available": true, "how": "env", "name": "CODEX_HOME"}),
                _ => json!({"available": false}),
            };
            let report = json!({
                "login": name, "user": row["user"], "host": row["host"], "runtime": runtime,
                "signed_in": true, "account": account, "observed_at": now,
                "collected_at": now, "source_age_s": 0, "buckets": buckets,
                "adaptor": {"runtime": runtime, "login_dir": separate, "proven": []},
            });
            bridge
                .publish(Draft::new("evt.bridge.account", report))
                .await?;
            for doc in [
                format!("doc.rules.login.one.{name}"),
                format!("doc.usage.account.{runtime}.{account}"),
            ] {
                let mut seen = operator.doc_watch(&doc).await?;
                seen.next().await.context(doc)??;
            }
            assert!(front(&["usage", "show"])?.contains(account));
        }
        for (key, value) in keys {
            let value = value.to_string();
            front(&["rules", "set", key, &value, "--reason", "first rules"])?;
        }
        let checks = crate::doctor::service_within(&operator, "coordinator", None, guard).await;
        let checks = checks.with_context(|| fs::read_to_string(log("coordinator")).unwrap())?;
        assert!(
            checks
                .iter()
                .any(|c| c.name == "coordinator pool" && c.level == Level::Ok)
        );
        let family = checks
            .iter()
            .find(|c| c.name == "coordinator writer-family");
        let on = family.context("writer-family")?.detail.starts_with("on: ");
        assert_eq!(on, issue == 12);
        // Each finds its author, and then its reviewer, on the login meant.
        let hubs = [&adaptor, &bridge, &operator];
        let (first, clean) = first_review(hubs, &mut binds, issue).await?;
        assert_eq!(first.logins, [author, reviewer]);
        // The first decision to land it is the one on the clean receipt.
        assert_eq!(land_trigger(&js, issue + 100).await?, clean);
        // While it is open: the lander drops the ask of a closed one.
        let pending = command(lander.clone(), &["pending", "demo"])?;
        let line = format!("demo#{} at {issue:040x} ", issue + 100);
        assert!(pending.contains(&line), "{pending}");
        first.close(&adaptor, &bridge).await?;
    }
    Ok(())
}
