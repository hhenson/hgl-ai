//! Account isolation for controller and forced-restart credentials (#2054).
//! Inspect role headers only. Only the selected writer opens a signing key.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use hgl_ai_config::{Config, expand};
use hgl_ai_proto::Role;

use crate::{BusError, Credential, Result, read_credential};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
    Controller,
    HostRestart,
}

impl Privilege {
    fn role(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::HostRestart => "host-restart",
        }
    }

    /// Also used before provisioning, when there is no credential to inspect yet.
    pub fn check(self, cfg: &Config, file: &Path) -> Result<()> {
        for (i, seat) in cfg.seats.iter().enumerate() {
            let allowed = match self {
                Self::HostRestart => "no seats".to_string(),
                Self::Controller => {
                    if i == 0 && seat.role == Role::Controller && seat.name == cfg.controller()? {
                        continue;
                    }
                    format!("only the controller seat {}", cfg.github.controller)
                }
            };
            return Err(BusError::Nats(format!(
                "{} credential {} permits {allowed} in this OS account, found seat {} ({})",
                self.role(),
                file.display(),
                seat.name,
                seat.role
            )));
        }
        Ok(())
    }
}

impl std::str::FromStr for Privilege {
    type Err = &'static str;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "controller" => Ok(Self::Controller),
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

// A credential has a flat header. Stop at the role, before the seed in
// Credential::render_nkey. Never interpret a config's [[seat]] role as a hub role.
fn header(path: &Path, named: bool) -> io::Result<Option<String>> {
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=').map(|(k, v)| (k.trim(), v)) {
            Some(("role", value)) => return Ok(Some(crate::cred::unquote(value).to_string())),
            Some(("user" | "seed", _)) => (),
            _ if !named => break,
            _ => (),
        }
    }
    Ok(None)
}

#[derive(Default)]
pub struct Inventory {
    privileged: Vec<(PathBuf, Privilege)>,
    pub unknown: Vec<PathBuf>,
}

impl Inventory {
    fn inspect(&mut self, path: &Path, named: bool) -> Result<()> {
        let named = named
            || path.extension().is_some_and(|ext| ext == "cred")
            || path.file_name().is_some_and(|name| name == "hub.token");
        match fs::metadata(path) {
            Ok(meta) if !meta.is_file() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(path, e)),
            _ => (),
        }
        match header(path, named) {
            Ok(Some(role)) if !role.is_empty() => {
                if let Ok(role) = role.parse() {
                    self.privileged.push((path.to_owned(), role));
                }
            }
            Ok(_) if named => self.unknown.push(path.to_owned()),
            Ok(_) => (),
            Err(e) if !named && e.kind() == io::ErrorKind::InvalidData => (),
            Err(e) => return Err(io_error(path, e)),
        }
        Ok(())
    }

    fn directory(dir: &Path) -> Result<Self> {
        let mut files = Self::default();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
            Err(e) => return Err(io_error(dir, e)),
        };
        for entry in entries {
            files.inspect(&entry.map_err(|e| io_error(dir, e))?.path(), false)?;
        }
        files.privileged.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(files)
    }

    pub fn scan(dir: &Path, token: &Path, override_file: Option<&Path>) -> Result<Self> {
        let mut files = Self::directory(dir)?;
        for path in [Some(token), override_file].into_iter().flatten() {
            if !files.unknown.iter().any(|p| p == path)
                && !files.privileged.iter().any(|(p, _)| p == path)
            {
                files.inspect(path, true)?;
            }
        }
        Ok(files)
    }

    pub fn check(&self, cfg: &Config) -> Result<()> {
        for (path, role) in &self.privileged {
            role.check(cfg, path)?;
        }
        Ok(())
    }
}

/// Commands with existing explicit role selection (for example, review imports)
/// must also enforce isolation for a credential supplied outside the directory.
pub(crate) fn check_selected(cfg: &Config, credential: Option<&Credential>) -> Result<()> {
    if let Some(role) = credential
        .and_then(Credential::role)
        .and_then(|s| s.parse::<Privilege>().ok())
    {
        let selected = cfg.token_file()?;
        role.check(cfg, &selected)?;
        Inventory::scan(
            &Config::account_config_dir()?,
            &expand(&cfg.hub.token_file)?,
            Some(&selected),
        )?
        .check(cfg)?;
    }
    Ok(())
}

/// Check all rows before filtering to the seats this process would serve.
pub fn check_seats(cfg: &Config) -> Result<()> {
    let selected = cfg.token_file()?;
    let files = Inventory::scan(
        &Config::account_config_dir()?,
        &expand(&cfg.hub.token_file)?,
        Some(&selected),
    )?;
    files.check(cfg)?;
    if files.privileged.iter().any(|(path, _)| path == &selected) {
        return Err(BusError::Nats(format!(
            "{} is privileged, the bridge and ordinary turns need a seat credential",
            selected.display()
        )));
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
    let files = Inventory::scan(dir, &expand(&cfg.hub.token_file)?, explicit.as_deref())?;
    files.check(cfg)?;
    let path = if let Some(path) = explicit {
        path
    } else {
        let parent = std::path::absolute(config_path).map_err(|e| io_error(config_path, e))?;
        let parent = parent.parent().unwrap_or(dir);
        let nearby = Inventory::directory(parent)?;
        nearby.check(cfg)?;
        let matches: Vec<_> = nearby
            .privileged
            .into_iter()
            .filter_map(|(p, role)| (role == need).then_some(p))
            .collect();
        let [path] = matches.as_slice() else {
            return Err(BusError::Nats(format!(
                "expected one {} credential in {}, found {}: {matches:?}",
                need.role(),
                parent.display(),
                matches.len()
            )));
        };
        path.clone()
    };
    need.check(cfg, &path)?;
    match read_credential(&path)? {
        Some(cred) if cred.role() == Some(need.role()) => Ok(cred),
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
        let select = |role, override_file| select_writer(&cfg, &path, role, dir, override_file);
        use Privilege::{Controller, HostRestart};
        assert!(
            select(Controller, None)
                .unwrap_err()
                .to_string()
                .contains("found 0")
        );
        let controller = write("custom.name", "controller");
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
        write("another.cred", "controller");
        let error = select(Controller, None).unwrap_err().to_string();
        assert!(
            error.contains("found 2")
                && error.contains("custom.name")
                && error.contains("another.cred")
        );
        assert_eq!(
            select(Controller, Some(controller)).unwrap().role(),
            Some("controller")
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
