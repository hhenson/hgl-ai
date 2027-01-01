//! A unit without a service in its protected directory (hgl-ai#7287). Each file of the login
//! that held its program becomes a launcher of the one that root and deploy's helper alone can
//! write, so a roll needs nothing of the login: the next call has the new version.
//!
//! On a Mac (hgl-ai#7292) root's step fills the place and gives it to deploy's agent at once. So
//! there only the launchers are left to do, and what the place has is deploy's alone.
use super::*;
use crate::{
    client::Settings,
    sys::{Cmd, System, shell_quote},
};
use hgl_ai_kit::{hub::new_id, way::Level};
use std::io::{Read, Seek};

/// By which a launcher is told from a program.
const HEAD: &str = "#!/bin/sh\n# Written by hgl-ai install pair\n";

/// Deploy's agent takes an answer of a health command only below this many bytes.
const ANSWER: usize = 128 * 1024;

/// What the login has in the place of the staged program of `name`.
fn text(host: &Host, name: &str, program: &Path) -> Result<String> {
    let word = |path: &Path| Ok::<_, anyhow::Error>(shell_quote(path.to_str().context("path")?));
    // It looks for the other commands beside its own program, unless it is told where.
    let root = match name {
        "cli" => format!(
            "[ -n \"${{HGL_AI_ROOT-}}\" ] || HGL_AI_ROOT={}\nexport HGL_AI_ROOT\n",
            word(&host.commands())?
        ),
        _ => String::new(),
    };
    let program = word(program)?;
    Ok(format!("{HEAD}set -eu\n{root}exec {program} \"$@\"\n"))
}

fn launches(file: &Path) -> Result<bool> {
    let bytes = installed_program(file).with_context(|| file.display().to_string())?;
    Ok(bytes.starts_with(HEAD.as_bytes()))
}

/// A launcher of `name`, if this login starts it from its place. Also while a move is cut off.
pub fn launcher(host: &Host, settings: &Settings, name: &str) -> Result<Option<PathBuf>> {
    if !COMMANDS.contains(&name) {
        return Ok(None);
    }
    for file in settings.copies(host, name) {
        if launches(&file)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// The program that the launchers of `name` start, wherever root made its place. None while they
/// do not all start the same one.
pub fn launched(host: &Host, settings: &Settings, name: &str) -> Result<Option<PathBuf>> {
    let Some(file) = launcher(host, settings, name)? else {
        return Ok(None);
    };
    let text = String::from_utf8(installed_program(&file)?)?;
    let word = text.lines().last().and_then(|line| {
        let line = line.strip_prefix("exec ")?;
        line.strip_suffix(" \"$@\"")
    });
    let Some(word) = word else {
        return Ok(None);
    };
    // As `shell_quote` wrote it. `in_place` compares the whole text with what it gives.
    let quoted = word.strip_prefix('\'').and_then(|w| w.strip_suffix('\''));
    let program = quoted.map_or_else(|| word.into(), |w| w.replace(r"'\''", "'"));
    let program = PathBuf::from(program);
    Ok(in_place(host, settings, name, &program)?.then_some(program))
}

/// Whether each file of this login that held `name` starts `program`, so that a roll of just
/// that one is what the next call has.
pub fn in_place(host: &Host, settings: &Settings, name: &str, program: &Path) -> Result<bool> {
    let text = text(host, name, program)?;
    let copies = settings.copies(host, name);
    for file in &copies {
        if installed_program(file)? != text.as_bytes() {
            return Ok(false);
        }
    }
    Ok(!copies.is_empty())
}

/// The host file that deploy's agent gives a program which it asks for its health.
fn host_file(host: &Host) -> PathBuf {
    let app = if host.role == Role::Hub { AGENT } else { ALONE };
    let agent = host.base.join(format!("services/{app}.toml"));
    if there(agent.clone()) {
        agent
    } else {
        host.file.clone()
    }
}

pub(super) fn ask_health(host: &Host, program: &Path) -> Result<Output> {
    let cmd = Cmd::new(program.to_str().context("program path")?)
        .args(["--json", "health"])
        .env("PATH", host.service_path())
        .env("HOME", host.home.display().to_string())
        .env("HGL_AI_HOST_FILE", host_file(host).display().to_string())
        .bounded_output(ANSWER as u64);
    Ok(host.system().run(&cmd)?)
}

/// The cap that is staged here. It can be the unit whose move was cut off.
pub(super) fn staged_cap(host: &Host) -> Result<Option<Cmd>> {
    let settings = host.settled()?;
    let is_staged = settings.program.contains_key("cap");
    is_staged
        .then(|| host.command(&settings, "cap"))
        .transpose()
}

/// The profiles of a turn and of a worker's step, each with the host file of its cap. `files` are
/// the host file and those of the staged workers, or copies with their names. The workers of a Mac
/// have another login, whose cap and commands are its own.
pub(super) fn confined_runs(role: Role, files: &[PathBuf]) -> Result<Vec<(&'static str, &Path)>> {
    let (host, workers) = files.split_first().context("no host file")?;
    let mut runs = vec![("seat", &**host)];
    for file in workers {
        let tests = file.ends_with("tester.toml");
        runs.push((if tests { "test" } else { "build" }, file));
    }
    if workers.is_empty() && role == Role::Hub {
        runs.push(("build", host));
    }
    Ok(runs)
}

/// By the staged cap, for a turn of a seat and for a step of each worker. A shell says 126 of a
/// program that it may not start.
pub(super) fn start_confined(host: &Host, program: &Path, files: &[PathBuf]) -> Result<bool> {
    let Some(cap) = staged_cap(host)? else {
        return Ok(true);
    };
    let dir = host.base.join(format!(".check-{}", new_id()));
    host.managed.mkdir(&dir)?;
    let run = || -> Result<bool> {
        for (profile, file) in confined_runs(host.role, files)? {
            let file = file.to_str().context("host file path")?;
            let cmd = cap.clone().env("HGL_AI_HOST_FILE", file).args([
                "cap",
                "2G",
                "--time",
                &host.limits().cap_time(),
                "--profile",
                profile,
                "--writable",
                dir.to_str().context("scratch path")?,
                "--",
                "/bin/sh",
                "-c",
                "\"$1\" --json health >/dev/null 2>&1; [ $? -ne 126 ] || { echo no; exit 0; }; echo yes",
                "check",
                program.to_str().context("program path")?,
            ]);
            let out = host.system().run(&cmd)?;
            match out.stdout.as_str() {
                "yes\n" if out.ok() => (),
                "no\n" if out.ok() => return Ok(false),
                _ => anyhow::bail!(
                    "the staged cap cannot run a check with the profile {profile} and {file}"
                ),
            }
        }
        Ok(true)
    };
    let result = run();
    fs::remove_dir_all(&dir)?;
    result
}

/// Whether deploy's agent would keep a version that answers so. If not, why.
fn healthy(name: &str, out: &Output) -> Result<()> {
    ensure!(
        out.stdout.len() < ANSWER,
        "its health report is too long: {} bytes, and the agent takes fewer than {ANSWER}",
        out.stdout.len()
    );
    let checks = crate::doctor::command_summary(name, out).context("it gives no health report")?;
    let failed = checks.iter().filter(|check| check.level == Level::Fail);
    let failed: Vec<_> = failed
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect();
    ensure!(failed.is_empty(), "{}", failed.join(", "));
    Ok(())
}

/// The files that a staged cap reads: the host file for a turn, and for a step of a worker the
/// settings of that service.
fn cap_files(host: &Host) -> Result<Vec<(PathBuf, toml::Table)>> {
    let mut all = vec![(host.file.clone(), host.tables.clone())];
    for file in host.worker_files(&host.settings()?) {
        let text = host.managed.read(&file)?;
        let text = text.with_context(|| format!("{} is gone", file.display()))?;
        let table = toml::from_str(&text);
        let table = table.map_err(|_| anyhow::anyhow!("invalid {}", file.display()))?;
        all.push((file, table));
    }
    Ok(all)
}

fn root_of(unit: &Unit) -> Result<&str> {
    let root = unit.dir.parent().and_then(Path::to_str);
    root.context("unit directory")
}

/// `table` with `cap.unit_places`, by which cap lets a confined run start what is in the places.
fn with_places(mut table: toml::Table, root: &str) -> Result<toml::Table> {
    let cap = table.entry("cap");
    let cap = cap.or_insert_with(|| toml::Table::new().into());
    let cap = cap.as_table_mut().context("invalid cap settings")?;
    cap.insert("unit_places".into(), root.into());
    Ok(table)
}

/// Whether a file that a staged cap reads still lacks `cap.unit_places`. One that names another
/// directory than that of `unit` is refused.
fn lacks_places(unit: &Unit, host: &Host) -> Result<bool> {
    let root = root_of(unit)?;
    let mut lacks = false;
    for (file, table) in cap_files(host)? {
        let file = file.display();
        let Some(cap) = table.get("cap") else {
            lacks = true;
            continue;
        };
        let cap = cap.as_table();
        let cap = cap.with_context(|| format!("[cap] in {file} is no table"))?;
        let Some(set) = cap.get("unit_places") else {
            lacks = true;
            continue;
        };
        ensure!(
            set.as_str()
                .is_some_and(|set| Path::new(set) == Path::new(root)),
            "cap.unit_places in {file} is {set}, and the places are in {root}. {} stays as it is",
            unit.name
        );
    }
    Ok(lacks)
}

/// End a change of the workers' settings by [`put_places`] that was cut off. Cap had agreed to it.
fn settle_places(unit: &Unit, host: &mut Host) -> Result<()> {
    let mut known = vec![];
    for (file, table) in cap_files(host)?.into_iter().skip(1) {
        let mut without = table.clone();
        if let Some(cap) = without.get_mut("cap").and_then(|cap| cap.as_table_mut()) {
            cap.remove("unit_places");
            if cap.is_empty() {
                without.remove("cap");
            }
        }
        let with = with_places(table, root_of(unit)?)?;
        let sha = |table| Ok::<_, anyhow::Error>(digest(toml::to_string(table)?.as_bytes()));
        known.push((file, [sha(&without)?, sha(&with)?]));
    }
    host.settle_settings(&known)
}

/// The files that a staged cap reads, with `cap.unit_places` in each.
type Places = Vec<(PathBuf, toml::Table)>;

/// Ask the staged cap whether a confined run can start `unit` in its place. Where a file that cap
/// reads lacks `cap.unit_places`, cap gets copies that have it, and [`put_places`] is to write
/// them afterwards. So no file ever has a setting that cap was not asked with.
fn confined_places(unit: &Unit, host: &Host, io: &impl Io) -> Result<Option<Places>> {
    let now = cap_files(host)?;
    let ask = |files: &[PathBuf]| -> Result<()> {
        ensure!(
            io.confined(host, &unit.program, files)?,
            "the staged cap does not let a confined turn or step start {}, so {} stays where it \
             is. Stage a cap that does first",
            unit.program.display(),
            unit.name
        );
        Ok(())
    };
    if !lacks_places(unit, host)? {
        let files: Vec<_> = now.into_iter().map(|(file, _)| file).collect();
        ask(&files)?;
        return Ok(None);
    }
    let root = root_of(unit)?;
    let new = now.into_iter();
    let new = new.map(|(file, table)| Ok((file, with_places(table, root)?)));
    let new = new.collect::<Result<Places>>()?;
    let dir = host.base.join(format!(".check-{}", new_id()));
    host.managed.mkdir(&dir)?;
    let asked = (|| {
        let mut copies = vec![];
        for (file, table) in &new {
            let copy = dir.join(file.file_name().context("settings file")?);
            host.managed.write(&copy, &toml::to_string(table)?, None)?;
            copies.push(copy);
        }
        ask(&copies)
    })();
    fs::remove_dir_all(&dir)?;
    asked?;
    Ok(Some(new))
}

/// Write what [`confined_places`] has asked cap with.
fn put_places(unit: &Unit, host: &mut Host, places: Option<Places>) -> Result<()> {
    let Some(mut workers) = places else {
        return Ok(());
    };
    let (_, tables) = workers.remove(0);
    let texts = workers.iter();
    let texts = texts.map(|(file, table)| Ok((file.clone(), toml::to_string(table)?)));
    host.put_settings(tables, texts.collect::<Result<_>>()?)?;
    let root = root_of(unit)?;
    for file in [&host.file]
        .into_iter()
        .chain(workers.iter().map(|(f, _)| f))
    {
        report!("cap.unit_places is {root} in {}", file.display());
    }
    Ok(())
}

/// The program in its place does what a roll and a turn will ask of it. The staged cap is
/// asked with the places in the files that it reads, which are returned where they lack them.
fn works(unit: &Unit, host: &Host, io: &impl Io) -> Result<Option<Places>> {
    let name = &unit.name;
    settled(unit, io)?;
    let said = io.health(host, &unit.program);
    said.and_then(|said| healthy(name, &said)).with_context(|| {
        format!(
            "deploy's agent would put each version of {name} back, as it asks {} for its health \
             with {}. {name} stays where it is",
            unit.program.display(),
            host_file(host).display()
        )
    })?;
    confined_places(unit, host, io)
}

/// The program in the place of a unit that deploy's agent may roll meanwhile. While this is open
/// the agent cannot install another one, as it takes the same lock alone for that. Its roll-back
/// takes none, so what rests on the program asks [`Held::stays`] as well.
struct Held {
    file: fs::File,
    path: PathBuf,
    release: String,
}

impl Held {
    fn take(unit: &Unit, io: &impl Io) -> Result<Self> {
        let path = unit.program.clone();
        let file = fs::File::open(&path).with_context(|| path.display().to_string())?;
        file.try_lock_shared().map_err(|e| match e {
            fs::TryLockError::WouldBlock => {
                anyhow::anyhow!("a roll of {} is under way. Run this again", unit.name)
            }
            fs::TryLockError::Error(e) => e.into(),
        })?;
        let held = Self {
            file,
            path,
            release: unit.installed(io)?,
        };
        held.stays(unit)?;
        Ok(held)
    }

    fn is_there(&self) -> Result<bool> {
        let (held, now) = (self.file.metadata()?, self.path.symlink_metadata()?);
        Ok((held.dev(), held.ino()) == (now.dev(), now.ino()))
    }

    fn stays(&self, unit: &Unit) -> Result<()> {
        ensure!(
            self.is_there()?,
            "deploy changed the program of {} meanwhile. Run this again",
            unit.name
        );
        Ok(())
    }

    /// What rests on the program is written. Its version is still the one in force, and deploy has
    /// not begun to take it back.
    fn confirm(&self, unit: &Unit, io: &impl Io) -> Result<()> {
        let now = unit.installed(io)?;
        self.stays(unit)?;
        ensure!(
            now == self.release,
            "{} has {now} now, not {}. Run this again",
            unit.name,
            self.release
        );
        Ok(())
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        let (mut file, mut bytes) = (&self.file, vec![]);
        file.rewind()?;
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// No roll is under way, and the helper vouches for what is in the place.
fn settled(unit: &Unit, io: &impl Io) -> Result<()> {
    if unit.served {
        // Root's step has asked for the rest, and the login has no right to.
        return unit.installed(io).map(drop);
    }
    ready(unit, io, |_| String::new())
}

/// Deploy alone changes the place from root's step on, so what is there is the newer one. Where the
/// login has another program, a person names the release that it then starts.
fn accepted(unit: &Unit, held: &Held, release: Option<&str>) -> Result<()> {
    let (name, now) = (&unit.name, &held.release);
    let same = unit.staged()? == held.bytes()?;
    ensure!(
        release.map_or(same, |release| release == now),
        "the place of {name} has {now}, and the staged program is another one. To start {now}: \
         install pair {name} --release {now}"
    );
    Ok(())
}

/// A pending sign-in has asked the adaptor that is there now what it can do.
fn no_sign_in(host: &Host, name: &str) -> Result<Option<crate::files::DirectoryLock>> {
    match name.strip_prefix("seat-") {
        Some(runtime) => crate::logins::no_sign_in_by(host, runtime),
        None => Ok(None),
    }
}

/// Start `unit` from its place, or end a move that was cut off.
pub(super) fn switch(
    unit: &Unit,
    host: &mut Host,
    release: Option<&str>,
    io: &impl Io,
) -> Result<()> {
    // To the end of this, so that what is asked and what then starts are one program.
    let held = unit.served.then(|| Held::take(unit, io)).transpose()?;
    let stays = || held.as_ref().map_or(Ok(()), |held| held.stays(unit));
    // The launchers can stay, as they start whatever deploy leaves in the place.
    let confirm = || {
        let now = held.as_ref().map_or(Ok(()), |held| held.confirm(unit, io));
        now.with_context(|| {
            format!(
                "{} starts from its place, but what is there may have changed meanwhile",
                unit.name
            )
        })
    };
    settle_places(unit, host)?;
    let name = &unit.name;
    let text = text(host, name, &unit.program)?;
    let settings = host.settings()?;
    let lacks = lacks_places(unit, host)?;
    let mut launched = 0;
    let mut same = true;
    for file in &unit.copies {
        launched += usize::from(launches(file)?);
        same &= installed_program(file)? == text.as_bytes();
    }
    let whole = host.whole(&settings).is_ok();
    if same && whole {
        // A run that was cut off at its very end is repeated as it was.
        let now = unit.installed(io)?;
        ensure!(
            release.is_none_or(|release| release == now),
            "{name} runs from its place already, with {now}. Deploy rolls its program: hgl-ai deploy override \
             roll {name}@COMMIT --reason TEXT"
        );
        settled(unit, io)?;
        // Such as one that moved while no cap was staged.
        if lacks {
            let places = confined_places(unit, host, io)?;
            stays()?;
            put_places(unit, host, places)?;
        }
        confirm()?;
        report!("{name} runs from its place already");
        return Ok(());
    }
    ensure!(
        whole || launched > 0 || host.is_moving(&settings, &unit.copies, &text),
        "a replacement was interrupted. Repeat its stage first"
    );
    host.whole_beside(&settings, &unit.copies)?;
    if launched < unit.copies.len() && !unit.served {
        unit.unserved(host, io, "until it runs from its place")?;
    }
    if let Some(held) = held.as_ref().filter(|_| launched == 0) {
        accepted(unit, held, release)?;
    } else if launched == 0 {
        unit.mend(io)?;
        if let Some(newer) = unit.wanted(io, release)? {
            unit.fill(io, &newer)?;
        }
    } else {
        unit.same_release(io, release)?;
    }
    let places = works(unit, host, io)?;
    let _held = no_sign_in(host, name)?;
    stays()?;
    put_places(unit, host, places)?;
    host.put_launchers(&unit.copies, &text)?;
    confirm()?;
    report!("{name} runs from {}", unit.program.display());
    if !unit.served {
        report!(
            "next: give {name} to deploy's agent, in [deploy.agent.units.{name}], and restart it"
        );
    }
    Ok(())
}

/// Give the login the program that `unit` has now, in the place of its launchers.
pub(super) fn back(unit: &Unit, host: &mut Host, io: &impl Io) -> Result<()> {
    settle_places(unit, host)?;
    let name = &unit.name;
    let settings = host.settings()?;
    // Without a launcher only a move that was cut off is one of ours. A stage that was is not.
    let text = text(host, name, &unit.program)?;
    ensure!(
        launcher(host, &settings, name)?.is_some()
            || host.is_moving(&settings, &unit.copies, &text),
        "{name} does not run from its place here"
    );
    if !unit.served {
        unit.unserved(host, io, "first")?;
    }
    let held = unit.served.then(|| Held::take(unit, io)).transpose()?;
    let (release, program) = match &held {
        Some(held) => (held.release.clone(), held.bytes()?),
        None => (unit.installed(io)?, fs::read(&unit.program)?),
    };
    let _held = no_sign_in(host, name)?;
    let put = host.adopt_program(&unit.copies, program);
    // Also where only some of the files have it.
    if let Some(held) = held
        && let Err(why) = held.confirm(unit, io)
    {
        // Deploy takes that version back, so the login must not stay with it.
        host.put_launchers(&unit.copies, &text).with_context(|| {
            format!("{why:#}. The launchers of {name} are not back. First: install pair {name}")
        })?;
        return Err(why);
    }
    put?;
    report!("{name} runs from this login again, with {release}");
    Ok(())
}

crate::integration_items!("src_pair_command.rs");
