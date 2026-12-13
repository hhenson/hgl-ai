//! Account isolation for controller and forced-restart credentials (#2054).
//! Read only the role and seat metadata. Only the selected writer parses a seed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use hgl_ai_config::{Config, expand};
use hgl_ai_proto::{Role, Seat};

use crate::{BusError, Credential, Result, cred::Header, read_credential};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
    Controller,
    HostRestart,
}

impl Privilege {
    fn role(self) -> &'static str {
        match self {
            Self::Controller => Role::Controller.as_str(),
            Self::HostRestart => "host-restart",
        }
    }
}

impl std::str::FromStr for Privilege {
    type Err = &'static str;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            value if value == Role::Controller.as_str() => Ok(Self::Controller),
            "host-restart" => Ok(Self::HostRestart),
            _ => Err("expected controller or host-restart"),
        }
    }
}

fn io_error(path: &Path, source: io::Error) -> BusError {
    BusError::Token {
        path: path.display().to_string(),
        source,
    }
}

// Inspect flat credential headers regardless of filename. Never mistake
// [[seat]] role lines in config files for hub credentials.
fn header(path: &Path, mut named: bool) -> io::Result<Option<Header>> {
    let mut header = Header::default();
    let mut binding = Ok(());
    let invalid = |e| io::Error::new(io::ErrorKind::InvalidData, e);
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let line = line?;
        let Some(first) = line.iter().position(|b| !b.is_ascii_whitespace()) else {
            continue;
        };
        let line = &line[first..];
        if line.starts_with(b"#") {
            continue;
        }
        // A flat file can contain additional header fields. Stop before
        // config tables, whose role fields describe local seats.
        if !named && line.starts_with(b"[") {
            break;
        }
        let Some(i) = line.iter().position(|b| *b == b'=') else {
            if !named {
                break;
            }
            continue;
        };
        let key = std::str::from_utf8(&line[..i]).unwrap_or("").trim();
        match key {
            "user" | "seed" => named = true,
            "role" | "seat" => {
                // A top-level seat array (including seat = []) is also
                // valid config. A binding alone cannot identify a credential.
                named |= key == "role";
                let value = std::str::from_utf8(&line[i + 1..])
                    .map_err(|_| invalid("invalid credential header"))?;
                binding = binding.and_then(|()| header.field(key, value));
            }
            _ => (),
        }
    }
    if !named {
        return Ok(None);
    }
    binding.and_then(|()| header.validate()).map_err(invalid)?;
    Ok(Some(header))
}

fn paths(dir: &Path) -> Result<BTreeSet<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(io_error(dir, e)),
    };
    entries
        .map(|e| e.map(|e| e.path()).map_err(|e| io_error(dir, e)))
        .collect()
}

pub struct Inventory {
    default: Option<Box<Config>>,
    privileged: BTreeMap<PathBuf, (Privilege, Option<Seat>)>,
    seats: BTreeSet<PathBuf>,
    pub unknown: Vec<PathBuf>,
}

impl Inventory {
    pub fn scan(
        cfg: &Config,
        dir: &Path,
        explicit: Option<&Path>,
        resolve: impl Fn(&str) -> hgl_ai_config::Result<PathBuf>,
    ) -> Result<Self> {
        let default_path = dir.join("config.toml");
        let default = if default_path
            .try_exists()
            .map_err(|e| io_error(&default_path, e))?
        {
            Some(Box::new(Config::load(&default_path)?))
        } else {
            None
        };
        let mut named = BTreeSet::from([resolve(&cfg.hub.token_file)?]);
        if let Some(c) = &default {
            named.insert(resolve(&c.hub.token_file)?);
        }
        if let Some(p) = explicit {
            named.insert(p.to_owned());
        }
        let mut files = Self {
            default,
            privileged: BTreeMap::new(),
            seats: BTreeSet::new(),
            unknown: vec![],
        };
        for path in paths(dir)?.union(&named) {
            files.inspect(path, named.contains(path))?;
        }
        Ok(files)
    }

    fn inspect(&mut self, path: &Path, named: bool) -> Result<()> {
        match fs::metadata(path) {
            Ok(meta) if !meta.is_file() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(path, e)),
            _ => (),
        }
        let named = named
            || path.extension().is_some_and(|ext| ext == "cred")
            || path.file_name().is_some_and(|name| name == "hub.token");
        if let Some(header) = header(path, named).map_err(|e| io_error(path, e))? {
            match header.role.as_deref() {
                None | Some("") => self.unknown.push(path.to_owned()),
                Some("seat") => {
                    self.seats.insert(path.to_owned());
                }
                Some(s) => {
                    if let Ok(role) = s.parse() {
                        self.privileged.insert(path.to_owned(), (role, header.seat));
                    }
                }
            }
        }
        Ok(())
    }

    // Apply each credential to both files, including a proposed edit in memory.
    fn check_one(
        &self,
        cfg: &Config,
        role: Privilege,
        allowed: Option<&Seat>,
        path: &Path,
    ) -> Result<()> {
        if role == Privilege::HostRestart && allowed.is_some() {
            return Err(BusError::Nats("host-restart cannot name a seat".into()));
        }
        for c in std::iter::once(cfg).chain(self.default.as_deref()) {
            for (i, row) in c.seats.iter().enumerate() {
                if i == 0
                    && allowed == Some(&row.name)
                    && row.role == Role::Controller
                    && row.name == c.controller()?
                {
                    continue;
                }
                let rule = allowed.map_or_else(
                    || "no seats".to_owned(),
                    |s| format!("only controller seat {s} with matching [github] controller"),
                );
                return Err(BusError::Nats(format!(
                    "{} credential {} permits {rule} in this OS account, found seat {} ({}) with [github] controller {}",
                    role.role(),
                    path.display(),
                    row.name,
                    row.role,
                    c.github.controller
                )));
            }
        }
        Ok(())
    }

    fn check(&self, cfg: &Config) -> Result<()> {
        for (path, (role, seat)) in &self.privileged {
            self.check_one(cfg, *role, seat.as_ref(), path)?;
        }
        Ok(())
    }

    pub fn check_bridge(&self, cfg: &Config, selected: &Path) -> Result<()> {
        self.check(cfg)?;
        if !self.privileged.is_empty() && !cfg.seats.is_empty() && !self.seats.contains(selected) {
            return Err(BusError::Nats(format!(
                "{} must have role seat for the controller bridge and ordinary turns",
                selected.display()
            )));
        }
        Ok(())
    }
}

fn account(cfg: &Config) -> Result<Inventory> {
    Inventory::scan(
        cfg,
        &Config::account_config_dir()?,
        Config::credential_override()?.as_deref(),
        expand,
    )
}

pub fn check_seats(cfg: &Config) -> Result<()> {
    account(cfg)?.check(cfg)
}

/// Check all rows before filtering to the seats this process would serve.
pub fn check_bridge(cfg: &Config) -> Result<()> {
    account(cfg)?.check_bridge(cfg, &cfg.token_file()?)
}

/// The screen and precheck workers serve reserved seats without a seat row.
pub fn check_service_seat(cfg: &Config, seat: &Seat) -> Result<()> {
    let files = account(cfg)?;
    files.check(cfg)?;
    if let Some(path) = files.privileged.keys().next() {
        return Err(BusError::Nats(format!(
            "{} does not permit service seat {seat} in this OS account",
            path.display()
        )));
    }
    Ok(())
}

/// Check both configurations before the operator installs a credential.
pub fn check_proposed(cfg: &Config, role: Privilege, seat: Option<&Seat>) -> Result<()> {
    let files = account(cfg)?;
    files.check(cfg)?;
    files.check_one(cfg, role, seat, &Config::account_config_dir()?)
}

/// Existing commands that explicitly select a privileged credential also
/// enforce the account rule, even for a file outside the account directory.
pub(crate) fn check_selected(cfg: &Config, credential: Option<&Credential>) -> Result<()> {
    if let Some(cred) = credential
        && let Some(role) = cred.role().and_then(|s| s.parse().ok())
    {
        let files = account(cfg)?;
        files.check(cfg)?;
        files.check_one(cfg, role, cred.seat(), &cfg.token_file()?)?;
    }
    Ok(())
}

/// Fleet writers call this before connecting. Ordinary commands keep Config::token_file.
pub fn writer_credential(cfg: &Config, config_path: &Path, need: Privilege) -> Result<Credential> {
    select_writer(
        cfg,
        config_path,
        need,
        &Config::account_config_dir()?,
        Config::credential_override()?,
    )
}

fn select_writer(
    cfg: &Config,
    config_path: &Path,
    need: Privilege,
    dir: &Path,
    explicit: Option<PathBuf>,
) -> Result<Credential> {
    let mut files = Inventory::scan(cfg, dir, explicit.as_deref(), expand)?;
    let path = if let Some(path) = explicit {
        files.check(cfg)?;
        path
    } else {
        let full = std::path::absolute(config_path).map_err(|e| io_error(config_path, e))?;
        let parent = full.parent().unwrap_or(dir);
        if parent != dir {
            for path in paths(parent)? {
                files.inspect(&path, false)?;
            }
        }
        files.check(cfg)?;
        let matches: Vec<_> = files
            .privileged
            .iter()
            .filter(|(p, (role, _))| *role == need && p.parent() == Some(parent))
            .map(|(p, _)| p)
            .collect();
        let [path] = matches.as_slice() else {
            return Err(BusError::Nats(format!(
                "expected one {} credential in {}, found {}: {matches:?}",
                need.role(),
                parent.display(),
                matches.len()
            )));
        };
        (*path).clone()
    };
    match read_credential(&path)? {
        Some(cred) if cred.role() == Some(need.role()) => {
            files.check_one(cfg, need, cred.seat(), &path)?;
            Ok(cred)
        }
        _ => Err(BusError::Nats(format!(
            "{} requires role {}",
            path.display(),
            need.role()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_config::{Binding, SeatConfig};
    use hgl_ai_proto::{Runtime, Seat};

    #[test]
    fn writer_selection_is_role_specific_and_ordinary_credentials_stay_separate() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let path = dir.join("config.toml");
        let mut cfg = Config::new("example");
        let write = |name: &str, role| {
            let path = dir.join(name);
            let seed = nkeys::KeyPair::new_user().seed().unwrap();
            fs::write(&path, Credential::render_nkey("test", role, &seed)).unwrap();
            path
        };
        let seat = write("hub.token", "seat");
        cfg.hub.token_file = seat.display().to_string();
        cfg.save(&path).unwrap();
        let select = |role, override_file| select_writer(&cfg, &path, role, dir, override_file);
        use Privilege::{Controller, HostRestart};
        assert!(
            select(Controller, None)
                .unwrap_err()
                .to_string()
                .contains("found 0")
        );
        let controller = write("custom.name", Role::Controller.as_str());
        let text = fs::read_to_string(&controller).unwrap();
        fs::write(&controller, format!("version = 1\n{text}")).unwrap();
        write("other.cred", "host-restart");
        for role in [Controller, HostRestart] {
            assert_eq!(select(role, None).unwrap().role(), Some(role.role()));
        }
        assert_eq!(
            read_credential(&seat).unwrap().unwrap().role(),
            Some("seat")
        );
        assert!(
            select(Controller, Some(seat))
                .unwrap_err()
                .to_string()
                .contains("requires role controller")
        );
        write("another.cred", Role::Controller.as_str());
        let error = select(Controller, None).unwrap_err().to_string();
        assert!(
            error.contains("found 2")
                && error.contains("custom.name")
                && error.contains("another.cred")
        );
        assert_eq!(
            select(Controller, Some(controller)).unwrap().role(),
            Some(Role::Controller.as_str())
        );
    }

    #[test]
    fn named_files_outside_the_account_are_checked_even_when_overridden() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("account");
        let outside = d.path().join("external");
        fs::write(&outside, b"role = controller\nseed = \xff").unwrap();
        let mut cfg = Config::new("example");
        cfg.seats.push(SeatConfig {
            name: Seat::new("worker").unwrap(),
            role: Role::Implementor,
            headless: false,
            binding: Binding {
                runtime: Runtime::Codex,
                model: Some("test".into()),
                family: None,
                tier: None,
                effort: None,
                profile: None,
            },
            fallback: vec![],
            cost: None,
            memcap_gb: None,
            qualities: vec![],
        });
        for (token, selected) in [
            (dir.join("token"), outside.clone()),
            (outside.clone(), dir.join("override")),
        ] {
            cfg.hub.token_file = token.display().to_string();
            let error = select_writer(
                &cfg,
                &dir.join("config.toml"),
                Privilege::Controller,
                &dir,
                Some(selected),
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("external") && error.contains("worker"),
                "{error}"
            );
        }
    }
}
