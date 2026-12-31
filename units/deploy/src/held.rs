//! `held` in `[deploy]` of the host file: the service reads and answers, and gives no order
//! by itself. It is read again at each event, so a change needs no restart.
use super::*;
use serde::de::IgnoredAny;
use std::path::Path;

/// The set keeps it, so a restart beside a bad file still has the last good value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hold {
    pub held: bool,
    /// Why the file's present value is not the one in force.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// The order that a unit would get if nothing was held.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Would {
    pub version: String,
    pub host: String,
    pub build: String,
    /// The first one once the hold ends. The others come after it, each in a later round.
    pub next: bool,
}

fn read(host_file: &Path) -> Result<bool> {
    #[derive(Deserialize)]
    struct Table {
        #[serde(rename = "host")]
        _host: IgnoredAny,
        #[serde(default)]
        held: bool,
    }
    let table: Table = limits::load_table(host_file)?;
    Ok(table.held)
}

impl Hold {
    /// Take the file's value, or keep the last good one. `loaded` is that of the start, for
    /// a service without a file. True means that the set no longer shows what is in force.
    #[must_use]
    pub(crate) fn refresh(&mut self, file: Option<&Path>, loaded: bool) -> bool {
        let now = match file.map_or(Ok(loaded), read) {
            Ok(held) => Self {
                held,
                refused: None,
            },
            Err(e) => Self {
                held: self.held,
                refused: Some(e.to_string()),
            },
        };
        let changed = *self != now;
        if changed {
            tracing::info!(held = now.held, refused = ?now.refused, "the hold of deploy");
        }
        *self = now;
        changed
    }
}

impl Plan {
    /// The installed version landed after the one that is wanted, and nobody asked for that
    /// one. A version whose landing is not known, also not by its build record, counts as the
    /// older one: the hub no longer has that event. See `Proof::find_installed`.
    pub(crate) fn installed_newer(&self, unit: &str, installed: &str, wanted: &str) -> bool {
        let asked = self.roll_of(unit).is_some_and(|(v, _)| v == wanted);
        let landings = (self.landing(unit, installed), self.landing(unit, wanted));
        !asked && matches!(landings, (Some(installed), Some(wanted)) if installed > wanted)
    }

    /// What this host lacks of the wanted versions. It lacks none that is older than its own.
    pub(crate) fn wanted_on(&self, host: &Host) -> Map<String, String> {
        let newer = |unit: &str, wanted: &str| {
            let installed = host.units.get(unit).and_then(|r| r.installed.as_deref());
            installed.is_some_and(|installed| self.installed_newer(unit, installed, wanted))
        };
        let wanted = self.wanted.iter();
        let wanted = wanted.filter(|(unit, version)| !newer(unit, version));
        wanted.map(|(u, v)| (u.clone(), v.clone())).collect()
    }
}

#[cfg(test)]
mod tests;
