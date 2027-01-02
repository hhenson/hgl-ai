//! The fleet's one builder and tester become those of this host (hgl-ai#2776).
use super::{first::Beside, *};
use crate::{
    client::{Host, Stage, digest},
    components::{Units, units},
    managed::CUT,
    requests::{WORKERS, readers},
};
use anyhow::anyhow;
use async_nats::jetstream::{Context as Jetstream, consumer::PullConsumer};
use hgl_ai_kit::{Deliveries, hub::nats::request_consumer};
use std::sync::Arc;

const FILES: [&str; 2] = ["builder.toml", "tester.toml"];

/// Both services as systemd shows them.
fn state(active: &str, file: &str) -> Units {
    let of = |unit| format!("Id=hgl-v3-{unit}.service\nActiveState={active}\nUnitFileState={file}");
    units(&WORKERS.map(of).join("\n\n"))
}

struct Pair {
    f: Beside,
}

impl Pair {
    async fn new() -> Result<Self> {
        let f = Beside::with(hub::workers(false)?, &["two"]).await?;
        let pair = Self { f };
        pair.stage(false, false)?;
        Ok(pair)
    }

    /// Stage both workers and their tools as an installer of either contracts does.
    fn stage(&self, per_host: bool, replace: bool) -> Result<()> {
        self.stage_with(per_host, replace, "fixture")
    }

    fn stage_with(&self, per_host: bool, replace: bool, toolchain: &str) -> Result<()> {
        let mut text = self.f.head() + "[tree]\nclone_url='https://example.invalid/{repo}'\n";
        for unit in ["cap", "tree", "checks", "builder", "tester"] {
            let [path, manifest] =
                ["", ".toml"].map(|end| self.f.dir.path().join(unit.to_owned() + end));
            let code = format!("#!/bin/sh\necho {unit}\n");
            write(&path, &code)?;
            let group = if unit == "tester" { "test" } else { unit };
            write(
                &manifest,
                &format!(
                    "name='{unit}'\njob='x'\nplatforms=['linux-x86_64','linux-arm64']\ncommands=['{group}']\nprovides=[]\nconsumes=[]\n"
                ),
            )?;
            let worker = WORKERS.contains(&unit);
            let role = if worker && per_host {
                format!("{unit}.one")
            } else {
                unit.into()
            };
            text += &format!(
                "[program.'{role}']\npath='{}'\nsha256='{}'\nmanifest='{}'\nreplace={}\n",
                path.display(),
                digest(code.as_bytes()),
                manifest.display(),
                worker && replace
            );
            text += match unit {
                "builder" => "[program.'ROLE'.settings]\ntoolchain='TOOLS'\n",
                "tester" => "includes=['hgl-ai#3193']\n",
                _ => "",
            }
            .replace("ROLE", &role)
            .replace("TOOLS", toolchain)
            .as_str();
        }
        let stage: Stage = toml::from_str(&text)?;
        self.host()?
            .stage_on(&hub::workers(per_host)?, stage, |_, _| true)
    }

    fn host(&self) -> Result<Host> {
        Host::open_at(self.f.p.home.clone(), false)
    }

    fn files(&self) -> Result<[String; 2]> {
        let [builder, tester] = FILES.map(|file| self.f.staged(file));
        Ok([builder?, tester?])
    }

    /// Everything that the installer keeps, but for the store of the hub.
    fn whole(&self) -> Result<[String; 6]> {
        let [builder, tester] = self.files()?;
        let read = |file: &str| fs::read_to_string(self.f.base.join(file));
        Ok([
            builder,
            tester,
            read("bridge/host.toml")?,
            read(".host-generation")?,
            read("nats/nats.conf")?,
            read("nats/generation")?,
        ])
    }

    async fn migrate(&self, write: bool, units: Units) -> Result<()> {
        let mut host = self.host()?;
        host.migrate_workers_on(&hub::workers(true)?, write, |_| units.clone())
            .await
    }

    async fn moved(&self) -> Result<()> {
        self.migrate(true, state("inactive", "disabled")).await
    }

    async fn install(&self, per_host: bool, mode: Mode) -> Result<()> {
        run_with(&self.f.p, &self.f.manager, mode, hub::workers(per_host)?).await
    }

    fn key(&self, id: &str) -> Result<Credential> {
        let file = self.f.base.join(format!("nats/credentials/{id}.cred"));
        Ok(Credential::load(id, &file)?)
    }

    async fn connect(&self, id: &str) -> Result<NatsHub> {
        let clock = Arc::new(hgl_ai_kit::UtcClock);
        Ok(NatsHub::connect_with(&self.f.url(), &self.key(id)?, clock).await?)
    }

    async fn admin(&self) -> Result<Jetstream> {
        admin(&self.f.p).await
    }
}

async fn ask(js: &Jetstream, subject: &str) -> Result<()> {
    js.publish(subject.to_owned(), subject.to_owned().into())
        .await?
        .await?;
    Ok(())
}

/// Take the next request, which is no message of the kit's, and settle it.
async fn take(reader: &mut Deliveries) -> Result<()> {
    let taken = reader.next().await.context("no request")??;
    taken.ack().await?;
    Ok(())
}

/// End a reader. The hub keeps its last pulls until they end, and the kit gives back what
/// they bring (hgl-ai#4165). So each brings one more request, which is taken here after it.
async fn gone(js: &Jetstream, client: &NatsHub, reader: Deliveries) -> Result<()> {
    drop(reader);
    let unit = client.identity().split('.').next().context("unit")?;
    // The hub has every pull of this connection once it answers it.
    client.doc_get(&format!("doc.{unit}.none")).await?;
    let req = js.get_stream("REQ").await?;
    let shared = request_consumer(unit);
    for (name, subject) in [
        (format!("{shared}~"), format!("_req.{unit}.one.ask.run")),
        (shared, format!("req.{unit}.run")),
    ] {
        let consumer: PullConsumer = req.get_consumer(&name).await.map_err(|e| anyhow!("{e}"))?;
        ask(js, &subject).await?;
        let mut pulled = consumer.batch().max_messages(1).messages().await?;
        let back = pulled.next().await.context("no request")?;
        let back = back.map_err(|e| anyhow!("{e}"))?;
        back.double_ack().await.map_err(|e| anyhow!("{e}"))?;
    }
    Ok(())
}

async fn waiting(js: &Jetstream) -> Result<u64> {
    let mut req = js.get_stream("REQ").await?;
    Ok(req.info().await?.state.messages)
}

/// The pair has run: its readers exist, and the shared intake has history.
async fn worked(pair: &Pair, js: &Jetstream) -> Result<()> {
    for unit in WORKERS {
        let client = pair.connect(unit).await?;
        let mut reader = client.requests(unit).await?;
        for subject in [
            format!("req.{unit}.run"),
            format!("_req.{unit}.one.ask.run"),
        ] {
            ask(js, &subject).await?;
            take(&mut reader).await?;
        }
        gone(js, &client, reader).await?;
        let name = format!("doc.{unit}.kept");
        client
            .doc_create(&name, serde_json::json!({"kept": unit}))
            .await?;
    }
    Ok(())
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the fleet's one pair ran on Linux")]
async fn a_pair_that_ran_becomes_this_hosts_and_no_request_is_lost_or_run_twice() -> Result<()> {
    let pair = Pair::new().await?;
    let js = pair.admin().await?;
    worked(&pair, &js).await?;
    let before = pair.whole()?;
    let refused = |e: anyhow::Error, why: &str| assert!(e.to_string().contains(why), "{e:#}");

    // The grants do not change before the settings, and the review changes nothing.
    let e = pair.install(true, Mode::Apply).await.unwrap_err();
    refused(e, "install migrate-workers");
    pair.migrate(false, state("active", "enabled")).await?;
    // A worker that runs, that systemd would start again, or that it says nothing of.
    for units in [
        state("active", "enabled"),
        state("active", "disabled"),
        state("inactive", "enabled"),
        state("activating", "disabled"),
        state("inactive", "masked"),
        Units::new(),
    ] {
        let e = pair.migrate(true, units).await.unwrap_err();
        refused(e, "builder is not seen stopped and disabled");
    }
    // One that systemd does not know.
    let running = pair.connect("tester").await?;
    let mut reader = running.requests("tester").await?;
    ask(&js, "req.tester.run").await?;
    let taken = reader.next().await.context("no request")??;
    refused(pair.moved().await.unwrap_err(), "not drained");
    taken.ack().await?;
    gone(&js, &running, reader).await?;
    // Work that nobody has taken.
    ask(&js, "_req.builder.one.ask.run").await?;
    refused(pair.moved().await.unwrap_err(), "not drained");
    let own = pair.connect("builder").await?;
    let mut reader = own.requests("builder").await?;
    take(&mut reader).await?;
    gone(&js, &own, reader).await?;
    // Another installer's contracts, and a reader that is not the kit's.
    let mut host = pair.host()?;
    let single = host
        .migrate_workers_on(&hub::workers(false)?, true, |_| {
            state("inactive", "disabled")
        })
        .await;
    refused(single.unwrap_err(), "so nothing moves");
    drop(host);
    assert_eq!(pair.whole()?, before);

    pair.moved().await?;
    let after = pair.files()?;
    for (unit, (old, new)) in WORKERS.iter().zip(before.iter().zip(&after)) {
        let line = |id: &str| format!("credentials/{id}.cred\"");
        assert_eq!(
            *new,
            old.replace(&line(unit), &line(&format!("{unit}.one")))
        );
        assert_ne!(old, new);
    }
    // The same again changes nothing, whatever runs.
    let whole = pair.whole()?;
    assert_eq!(whole[4..], before[4..]);
    pair.migrate(true, state("active", "enabled")).await?;
    assert_eq!(pair.whole()?, whole);
    // The installer of before may not touch the hub now.
    assert!(pair.install(false, Mode::Apply).await.is_err());

    let old = pair.key("builder")?;
    let e = hub::refused(&pair.f.url(), &old).await.unwrap_err();
    refused(e, "still accepts the key of builder");
    pair.install(true, Mode::Prepare).await?;
    pair.install(true, Mode::Apply).await?;
    hub::refused(&pair.f.url(), &old).await?;
    let js = pair.admin().await?;
    // The old reader still holds the requests to each host: no new worker comes beside it.
    let early = pair.connect("builder.one").await?;
    let e = early.requests("builder").await.err().context("overlap")?;
    assert!(e.to_string().contains("10100"), "{e}");
    pair.install(true, Mode::Switch).await?;
    pair.install(true, Mode::Switch).await?;
    let req = js.get_stream("REQ").await?;
    let mut names: Vec<_> = readers(&req).await?.into_iter().map(|c| c.name).collect();
    names.sort();
    assert_eq!(names, ["req_builder", "req_tester"]);

    // A stage of the new installer finds its own settings.
    pair.stage(true, false)?;
    assert_eq!(pair.files()?, after);
    for unit in WORKERS {
        let mut hosts = vec![];
        for host in ["one", "two"] {
            let client = pair.connect(&format!("{unit}.{host}")).await?;
            let reader = client.requests(unit).await?;
            hosts.push((host, client, reader));
        }
        for (host, _, reader) in &mut hosts {
            ask(&js, &format!("_req.{unit}.{host}.ask.run")).await?;
            take(reader).await?;
            assert_eq!(waiting(&js).await?, 0);
        }
        let kept = hosts[1].1.doc_get(&format!("doc.{unit}.kept")).await?;
        assert_eq!(kept.context("kept")?.value["kept"], unit);
        // The shared intake goes on after its history.
        let before = req.consumer_info(format!("req_{unit}")).await?;
        ask(&js, &format!("req.{unit}.run")).await?;
        let [one, two] = &mut hosts[..] else {
            unreachable!()
        };
        tokio::select! {
            taken = take(&mut one.2) => taken?,
            taken = take(&mut two.2) => taken?,
        }
        let after = req.consumer_info(format!("req_{unit}")).await?;
        let count = |i: &async_nats::jetstream::consumer::Info| i.delivered.consumer_sequence;
        assert_eq!(count(&after), count(&before) + 1);
        assert_eq!(waiting(&js).await?, 0);
    }
    Ok(())
}

/// Cut off before each file that it writes, it goes on from there, and an operator who
/// gives up can stage the pair of before again.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the fleet's one pair ran on Linux")]
async fn a_migration_cut_off_at_any_write_ends_or_is_taken_back() -> Result<()> {
    let pair = Pair::new().await?;
    let single = pair.files()?;
    pair.moved().await?;
    let moved = pair.files()?;
    pair.stage(false, true)?;
    assert_eq!(pair.files()?, single);
    let hub = pair.whole()?[4..].to_vec();
    let mut cuts = 0;
    loop {
        CUT.set(Some(cuts));
        let cut = pair.moved().await;
        CUT.set(None);
        if cut.is_ok() {
            break;
        }
        assert_eq!(cut.unwrap_err().to_string(), "cut off");
        for (now, both) in pair.files()?.iter().zip(single.iter().zip(&moved)) {
            assert!(now == both.0 || now == both.1);
        }
        // An apply takes the pair that fits its grants, or changes nothing.
        let fits = pair.files()?;
        assert_eq!(
            pair.install(true, Mode::Prepare).await.is_ok(),
            fits == moved
        );
        assert_eq!(
            pair.install(false, Mode::Apply).await.is_ok(),
            fits == single
        );
        assert_eq!(pair.whole()?[4..], hub);
        if cuts % 2 == 0 {
            pair.stage(false, true)?;
            assert_eq!(pair.files()?, single);
        }
        pair.moved().await?;
        assert_eq!(pair.files()?, moved);
        pair.install(true, Mode::Prepare).await?;
        pair.stage(false, true)?;
        assert_eq!(pair.files()?, single);
        cuts += 1;
    }
    // The record of what comes and its saved copy, both files, then the record of what came
    // and its saved copy.
    assert_eq!(cuts, 10);
    Ok(())
}

/// A pair that was staged and never started has no readers to retire.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "the fleet's one pair ran on Linux")]
async fn a_pair_that_never_ran_becomes_this_hosts() -> Result<()> {
    let pair = Pair::new().await?;
    // Only its own stage may end a replacement of other settings.
    let kept = pair.files()?;
    CUT.set(Some(3));
    let cut = pair.stage_with(false, true, "newer");
    CUT.set(None);
    assert_eq!(cut.unwrap_err().to_string(), "cut off");
    let e = pair.moved().await.unwrap_err();
    assert!(e.to_string().contains("Repeat its stage first"), "{e:#}");
    assert_eq!(pair.files()?, kept);
    pair.stage_with(false, true, "newer")?;

    pair.moved().await?;
    pair.install(true, Mode::Apply).await?;
    pair.install(true, Mode::Switch).await?;
    let js = pair.admin().await?;
    let client = pair.connect("tester.one").await?;
    let mut reader = client.requests("tester").await?;
    ask(&js, "_req.tester.one.ask.run").await?;
    take(&mut reader).await?;
    // A reader that is lost is not one that never was.
    client
        .doc_create("doc.tester.ran", serde_json::json!({}))
        .await?;
    drop(reader);
    let req = js.get_stream("REQ").await?;
    for name in ["req_tester", "req_tester~one"] {
        req.delete_consumer(name).await?;
    }
    let e = pair.install(true, Mode::Switch).await.unwrap_err();
    assert!(e.to_string().contains("missing shared reader"), "{e:#}");
    Ok(())
}
