//! The check `list` of `health` (hgl-ai#4438). `install release` gives the unit's user its
//! rights on the forge by the reviewed list file, and names its copy in `[release] list`. The
//! unit goes by the list that it has built in. With a program and a file from different
//! commits the two differ, so they are compared.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, ensure};
use hgl_ai_kit::{
    settings::{self, expand},
    way::Check,
};

use crate::list::{self, List};

const MEND: &str = "run `install release` with the program and the list of one commit";

/// The path that `[release] KEY` of the host file names, read anew. `None`: it names none, or
/// there is no host file. No error shows what a file holds.
pub(crate) fn named(host_file: Option<&Path>, key: &str) -> Result<Option<PathBuf>> {
    let Some(file) = host_file else {
        return Ok(None);
    };
    let release: toml::Table = settings::load_from(file, "release")
        .map_err(|_| anyhow!("the host file cannot be read as TOML"))?;
    let Some(path) = release.get(key) else {
        return Ok(None);
    };
    let path = path.as_str().and_then(|path| expand(path).ok());
    let path = path.with_context(|| format!("[release] {key} is not a path"))?;
    Ok(Some(path))
}

/// Where the installed list is named: the service's host file. Both are read again at each
/// check, so what was mended needs no restart to show.
pub struct Installed(Option<PathBuf>);

impl Installed {
    /// `None`: there is no host file, so nothing to compare.
    pub fn new(host_file: Option<PathBuf>) -> Self {
        Self(host_file)
    }

    /// Whether a list is installed. It is an error unless it is the unit's own.
    fn compared(&self) -> Result<bool> {
        let Some(path) = named(self.0.as_deref(), "list")? else {
            return Ok(false);
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("the installed list cannot be read: {}", e.kind()))?;
        ensure!(
            list::is_own(&text).context("the installed list cannot be read")?,
            "the installed list is not the one that this program has built in: the rights on \
             the forge were given by another list"
        );
        Ok(true)
    }

    pub fn check(&self, list: &List) -> Check {
        let has = list::count(list);
        match self.compared() {
            Ok(true) => Check::ok("list", format!("{has}, as installed")),
            Ok(false) => Check::warn(
                "list",
                format!("{has}; [release] list names no installed list to compare it with"),
                MEND,
            ),
            Err(why) => Check::fail("list", format!("{why:#}"), MEND),
        }
    }
}
