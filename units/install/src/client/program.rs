//! The program of a single service, taken back from the pair that deploy rolled, and the
//! launchers of a unit without a service.
use super::*;

impl Settings {
    /// The files of this home that hold the staged program of `name`, a unit without a
    /// service. The scripts of stage that start one of them are not among these.
    pub fn copies(&self, host: &Host, name: &str) -> Vec<PathBuf> {
        let root = host.commands();
        let unit = root.join("units").join(name).join("bin");
        let staged = |path: &PathBuf| {
            let key = path.strip_prefix(&host.home).ok().and_then(|p| p.to_str());
            key.is_some_and(|key| self.files.contains_key(key))
        };
        // With shared places the command of tree is a script that starts this one.
        let own = Some(unit.join(name)).filter(staged);
        let own = own.unwrap_or_else(|| unit.join(format!("hgl-ai-{name}")));
        let all = match name {
            "cli" => vec![root.join("bin/hgl-ai")],
            "roles" => vec![host.base.join("services/bin/roles"), own],
            "tree" | "cap" => vec![host.base.join("bin").join(name), own],
            _ => vec![
                host.base.join("bin").join(name),
                root.join("bin").join(name),
                own,
            ],
        };
        all.into_iter().filter(staged).collect()
    }

    /// A command's record is the digest of its file in `bin`, and a service's of its launcher.
    fn record_command(&mut self, host: &Host, file: &Path, sha256: &str) {
        if file.parent() == Some(&host.base.join("bin"))
            && let Some(name) = file.file_name().and_then(|name| name.to_str())
            && let Some(record) = self.program.get_mut(name)
        {
            *record = sha256.to_owned();
        }
    }
}

impl Host {
    /// The settings with the side that is on disk of each replacement that was cut off, by
    /// which [`Host::command`] starts a command also then.
    pub fn settled(&self) -> Result<Settings> {
        let mut settings = self.settings()?;
        let bin = self.base.join("bin");
        for file in launch::settle(self, &mut settings)? {
            if file.parent() == Some(&bin) {
                let sha256 = digest(&installed_program(&file)?);
                settings.record_command(self, &file, &sha256);
            }
        }
        Ok(settings)
    }

    /// Refuse while a replacement of a file other than `files` is cut off.
    pub fn whole_beside(&self, settings: &Settings, files: &[PathBuf]) -> Result<()> {
        let open = launch::settle(self, &mut settings.clone())?;
        ensure!(
            open.iter().all(|path| files.contains(path)),
            "a replacement was interrupted. Repeat its stage first"
        );
        Ok(())
    }

    /// Whether a move of `files` from or to `launcher` was cut off.
    pub fn is_moving(&self, settings: &Settings, files: &[PathBuf], launcher: &str) -> bool {
        let sha256 = digest(launcher.as_bytes());
        let of = |file: &PathBuf| launch::replaces(self, settings, file, &sha256);
        files.iter().any(of)
    }

    /// Put the reviewed `program` into each of `places`, which hold a staged one or its
    /// launcher. Other launchers and the settings stay.
    pub fn adopt_program(&mut self, places: &[PathBuf], program: Vec<u8>) -> Result<()> {
        let sha256 = digest(&program);
        let program: std::rc::Rc<[u8]> = program.into();
        self.put_programs(places, &sha256, |bundle, place| {
            bundle.adopted(place, program.clone())
        })
    }

    /// Put `launcher` into each of `places` instead of the staged program.
    pub fn put_launchers(&mut self, places: &[PathBuf], launcher: &str) -> Result<()> {
        self.put_programs(places, &digest(launcher.as_bytes()), |bundle, place| {
            bundle.launcher(place, launcher)
        })
    }

    /// The settings files of the builder and the tester that are staged here. The cap that runs
    /// their steps has them as its host file.
    pub fn worker_files(&self, settings: &Settings) -> Vec<PathBuf> {
        let staged = crate::requests::WORKERS
            .into_iter()
            .filter(|app| settings.program.contains_key(*app));
        let dir = self.base.join("services");
        staged.map(|app| dir.join(format!("{app}.toml"))).collect()
    }

    /// Put `tables` into the host file and each text into its staged settings file. If it is cut
    /// off, [`Host::settle_settings`] has to come before the next change. The record of a file has
    /// room for one replacement, so one that another command began is refused.
    pub fn put_settings(
        &mut self,
        tables: toml::Table,
        files: Vec<(PathBuf, String)>,
    ) -> Result<()> {
        let mut settings = self.settings()?;
        let open = launch::settle(self, &mut settings.clone())?;
        ensure!(
            !files.iter().any(|(file, _)| open.contains(file)),
            "a replacement was interrupted. Repeat its stage first"
        );
        let mut prior = settings.clone();
        let ready = launch::Bundle::settings(files.into_iter())?.check(self, &mut settings)?;
        // The host file goes last, with the new pins.
        if ready.expect(&mut prior) {
            self.save(&prior)?;
        }
        ready.publish(self)?;
        self.tables = tables;
        self.save(&settings)
    }

    /// End each of the `known` changes of settings files, by digest, that was cut off.
    pub fn settle_settings(&mut self, known: &[(PathBuf, [String; 2])]) -> Result<()> {
        let mut settings = self.settings()?;
        if launch::settle_known(self, &mut settings, known)? {
            self.save(&settings)?;
        }
        Ok(())
    }

    fn put_programs(
        &mut self,
        places: &[PathBuf],
        sha256: &str,
        add: impl Fn(&mut launch::Bundle, PathBuf) -> Result<()>,
    ) -> Result<()> {
        let mut settings = self.settings()?;
        let open = launch::settle(self, &mut settings)?;
        ensure!(
            open.iter().all(|path| places.contains(path)),
            "a replacement was interrupted. Repeat its stage first"
        );
        let prior = (self.tables.clone(), settings.clone());
        let mut bundle = launch::Bundle::default();
        bundle.replacing(true);
        for place in places {
            add(&mut bundle, place.clone())?;
            settings.record_command(self, place, sha256);
        }
        let ready = bundle.check(self, &mut settings)?;
        self.preflight(&settings)?;
        let put = self
            .announce(prior, &ready)
            .and_then(|()| ready.publish(self))
            .and_then(|()| self.save(&settings));
        if put.is_err() {
            // The saved record names what is open, so that the caller can put other files there.
            self.tables = toml::from_str(self.previous.as_deref().unwrap_or_default())?;
        }
        put
    }
}

/// Refuse to stage another program of `name` while its launchers start the one in its place.
pub(super) fn keeps_place(
    host: &Host,
    settings: &Settings,
    name: &str,
    sha256: &str,
) -> Result<()> {
    let Some(file) = crate::pair::launcher(host, settings, name)? else {
        return Ok(());
    };
    ensure!(
        sha256 == digest(&installed_program(&file)?),
        "{name} runs from its place, and deploy rolls its program. Leave it out of this stage. {}. \
         For another manifest or other settings alone name the launcher that is staged: {}",
        launch::way_to_roll(name),
        file.display()
    );
    Ok(())
}

#[cfg(test)]
impl Host {
    /// What a stage leaves of the command `name` with the program at `path`.
    pub fn stage_command(&mut self, name: &str, path: &Path) -> Result<()> {
        let mut settings = self.settings()?;
        let sha256 = digest(&fs::read(path)?);
        keeps_place(self, &settings, name, &sha256)?;
        let input = Program {
            settings: Default::default(),
            includes: vec![],
            replace: true,
            manifest: path.into(),
            path: path.into(),
            sha256: sha256.clone(),
        };
        let prior = (self.tables.clone(), settings.clone());
        let mut bundle = launch::Bundle::default();
        bundle.replacing(true);
        if name.starts_with("seat-") {
            bundle.program(self.commands().join("bin").join(name), &input)?;
        } else if name != "cli" {
            bundle.command(self, name, format!("name='{name}'\n"), &input)?;
        }
        let (key, sha) = match name {
            "roles" => (name, bundle.role(self, name, name, &input)?),
            "cli" => ("hgl-ai", bundle.cli(self, &input)?),
            _ => {
                bundle.program(self.base.join("bin").join(name), &input)?;
                (name, sha256)
            }
        };
        settings.program.insert(key.into(), sha);
        let ready = bundle.check(self, &mut settings)?;
        self.announce(prior, &ready)?;
        ready.publish(self)?;
        self.save(&settings)
    }
}
