//! One builder and one tester for the fleet become one on each host (hgl-ai#2776). Their
//! staged settings name the hub key that they use, and `install apply` refuses new grants
//! that those settings do not fit. This moves the two settings first: the path of the key,
//! the recorded digest of the file, and nothing else.
use super::{Host, Role, Settings, digest, launch};
use crate::{
    components::{self, Units},
    hub, plan, requests,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::testing::layout::Layout;
use std::path::{Path, PathBuf};

struct Move {
    unit: &'static str,
    file: PathBuf,
    /// The key of the fleet's one worker, and that of this host's.
    keys: [PathBuf; 2],
    old: String,
    new: String,
    done: bool,
}

impl Move {
    fn digests(&self) -> [String; 2] {
        [&self.old, &self.new].map(|text| digest(text.as_bytes()))
    }
}

/// `text` with the key at `to` in place of the one at `from`, all else as it was.
fn swap(text: &str, from: &Path, to: &Path) -> Result<String> {
    let value = |path: &Path| toml::Value::from(path.display().to_string());
    let new = text.replacen(&value(from).to_string(), &value(to).to_string(), 1);
    let mut wanted: toml::Table = toml::from_str(text)?;
    wanted["hub"]["credential"] = value(to);
    ensure!(
        toml::from_str::<toml::Table>(&new)? == wanted,
        "unknown form of worker settings"
    );
    Ok(new)
}

fn moves(host: &Host, settings: &Settings) -> Result<Vec<Move>> {
    let mut all = vec![];
    for unit in requests::WORKERS {
        if !settings.program.contains_key(unit) {
            continue;
        }
        let file = host.base.join("services").join(format!("{unit}.toml"));
        let text = host.managed.read(&file)?;
        let text = text.context("worker settings disappeared")?;
        let table: toml::Table =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid worker settings"))?;
        let named = table.get("hub").and_then(|hub| hub.get("credential"));
        let named = named.and_then(|v| v.as_str()).map(Path::new);
        let keys = [unit.to_owned(), format!("{unit}.{}", settings.host)]
            .map(|id| host.credentials().join(format!("{id}.cred")));
        let [from, to] = &keys;
        let done = named == Some(to);
        ensure!(
            done || named == Some(from),
            "the settings of the {unit} name another key"
        );
        let (old, new) = if done {
            (swap(&text, to, from)?, text)
        } else {
            let new = swap(&text, from, to)?;
            (text, new)
        };
        all.push(Move {
            unit,
            file,
            keys,
            old,
            new,
            done,
        });
    }
    Ok(all)
}

impl Host {
    /// Without `write` it states the change and makes none.
    pub async fn migrate_workers(&mut self, write: bool) -> Result<()> {
        let read = |host: &Host| components::read(host, &requests::WORKERS);
        self.migrate_workers_on(&hub::contracts()?, write, read)
            .await
    }

    /// `units` reads the state of the two services.
    pub(crate) async fn migrate_workers_on(
        &mut self,
        layout: &Layout,
        write: bool,
        units: impl Fn(&Host) -> Units,
    ) -> Result<()> {
        ensure!(
            self.role == Role::Hub,
            "only the hub's host had the fleet's one builder and tester"
        );
        ensure!(
            plan::per_host_workers(layout),
            "the contracts of this installer give the builder and the tester one identity for the whole fleet, so nothing moves"
        );
        let mut settings = self.settings()?;
        let moves = moves(self, &settings)?;
        let known: Vec<_> = moves.iter().map(|m| (&*m.file, m.digests())).collect();
        let open = launch::interrupted(self, &settings, &known)?;
        if moves.iter().all(|m| m.done) && !open {
            if write {
                self.save(&settings)?;
            }
            report!("the settings of each staged worker name the key of this host already");
            return Ok(());
        }

        let (generation, profile) = plan::profile(&self.home)?;
        let root = self.base.join("nats");
        let read = |name: &str| self.managed.read(&root.join(name))?.context("missing hub");
        let conf = read("nats.conf")?;
        ensure!(
            read("generation")? == generation
                && hub::endpoint(&conf)? == settings.endpoint
                && profile.host == settings.host,
            "pending or foreign hub generation, finish its apply first"
        );
        for m in &moves {
            let key = self.credential(m.unit, m.unit)?.public_key();
            let granted = |id: &str| {
                let own = |l: &&str| l.ends_with(&format!("  # {id}"));
                conf.lines().find(own)
            };
            ensure!(
                granted(m.unit).is_some_and(|l| l.contains(&format!(r#"nkey: "{key}","#)))
                    && granted(&format!("{}.{}", m.unit, settings.host)).is_none(),
                "the hub does not grant the fleet's one {}",
                m.unit
            );
        }
        for m in moves.iter().filter(|m| !m.done) {
            let [from, to] = m.keys.each_ref().map(|path| path.display());
            let [old, new] = m.digests();
            report!(
                "{}: hub.credential {from} becomes {to}, SHA-256 {old} becomes {new}",
                m.file.display()
            );
        }
        if !write {
            report!(
                "nothing is changed. Once nobody asks the workers, all effects and replies are settled and both services are stopped and disabled: install migrate-workers --quiesced --effects-settled"
            );
            return Ok(());
        }

        let off = |host: &Host| {
            let units = units(host);
            for unit in requests::WORKERS {
                ensure!(
                    components::off(&units, unit),
                    "{unit} is not seen stopped and disabled. First: systemctl --user disable --now hgl-v3-{unit}.service"
                );
            }
            Ok(())
        };
        off(self)?;
        let (running, js) = plan::running(&profile).await?;
        ensure!(running == generation, "hub generation drift");
        requests::settled(&js).await?;

        launch::settle(self, &mut settings)?;
        let prior = (self.tables.clone(), settings.clone());
        let ready = launch::Bundle::settings(moves.into_iter().map(|m| (m.file, m.new)))?
            .check(self, &mut settings)?;
        self.preflight(&settings)?;
        off(self)?;
        self.announce(prior, &ready)?;
        ready.publish(self)?;
        self.save(&settings)?;
        report!(
            "the workers' settings name the keys of this host. Next: install apply makes the keys and changes the grants, then install switch. Start no worker before that"
        );
        Ok(())
    }
}
