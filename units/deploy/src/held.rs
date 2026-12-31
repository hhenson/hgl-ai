//! `held` in `[deploy]` of the host file: the service reads and answers, and gives no order
//! by itself. It is read again at each event, so a change needs no restart.
use super::*;
use serde::de::IgnoredAny;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// As deploy status shows it.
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
    /// Take the file's value, or keep `last`, the last good one of this process. It begins
    /// with that of the start, which never ran with a bad file. True means that the set no
    /// longer shows what is in force.
    #[must_use]
    pub(crate) fn refresh(&mut self, file: Option<&Path>, last: &AtomicBool) -> bool {
        let now = match file.map_or_else(|| Ok(last.load(Ordering::Relaxed)), read) {
            Ok(held) => Self {
                held,
                refused: None,
            },
            Err(e) => Self {
                held: last.load(Ordering::Relaxed),
                refused: Some(e.to_string()),
            },
        };
        last.store(now.held, Ordering::Relaxed);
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
    /// one. See `Proof::find_installed` for a landing that the set does not know.
    pub(crate) fn installed_newer(&self, unit: &str, installed: &str, wanted: &str) -> bool {
        let asked = self.roll_of(unit).is_some_and(|(v, _)| v == wanted);
        let landings = (self.landing(unit, installed), self.landing(unit, wanted));
        !asked && matches!(landings, (Some(installed), Some(wanted)) if installed > wanted)
    }

    /// Why an ordinary round leaves the unit of this host as it is: its version is newer than
    /// the wanted one, or nobody can tell. A request for that version goes all the same.
    pub(crate) fn stays(
        &self,
        host: &str,
        unit: &str,
        installed: Option<&String>,
        wanted: &str,
    ) -> Option<String> {
        let installed = installed.filter(|v| *v != wanted)?;
        if self.installed_newer(unit, installed, wanted) {
            return Some(format!(
                "installed is newer: {installed} on {host} landed after {wanted}"
            ));
        }
        let asked = self.roll_of(unit).is_some_and(|(v, _)| v == wanted);
        let known = |v| self.landing(unit, v).is_some();
        if asked || known(installed) && known(wanted) {
            return None;
        }
        let why = self.doubts.get(&(unit.to_owned(), installed.clone()));
        let why = why.map_or("not looked up yet", String::as_str);
        Some(format!(
            "cannot tell if {installed} on {host} landed after {wanted}, \
             roll that one by request: {why}"
        ))
    }

    /// `stays` of each host with the unit, those with a newer version first.
    pub(crate) fn all_stay(
        &self,
        hosts: &Map<String, Host>,
        unit: &str,
        wanted: &str,
    ) -> Option<String> {
        let units = hosts
            .iter()
            .filter_map(|(name, h)| Some((name, h.units.get(unit)?)));
        let (mut newer, mut unknown) = (Vec::new(), Vec::new());
        for (name, r) in units {
            let installed = r.installed.as_ref();
            if let Some(why) = self.stays(name, unit, installed, wanted) {
                let known = installed.is_some_and(|v| self.installed_newer(unit, v, wanted));
                if known { &mut newer } else { &mut unknown }.push(why);
            }
        }
        newer.append(&mut unknown);
        (!newer.is_empty()).then(|| newer.join("; "))
    }

    /// The hosts with a unit that this round found, for what is judged once it is over.
    pub(crate) fn note_running<'a>(&mut self, hosts: impl Iterator<Item = (&'a String, &'a Host)>) {
        let units = hosts.flat_map(|(name, host)| host.units.iter().map(move |u| (name, u)));
        let units =
            units.map(|(name, (unit, r))| (name.clone(), unit.clone(), r.installed.clone()));
        self.running = units.collect();
    }

    /// The unit stays as it is on some host, by what is wanted now. An override would move
    /// it there too.
    pub(crate) fn staying(&self, unit: &str) -> bool {
        let Some(wanted) = self.wanted.get(unit) else {
            return false;
        };
        let mut hosts = self.running.iter().filter(|(_, u, _)| u == unit);
        hosts.any(|(host, _, v)| self.stays(host, unit, v.as_ref(), wanted).is_some())
    }

    /// The round has found what goes next while deploy is held.
    pub(crate) fn has_next(&self) -> bool {
        self.would.as_ref().is_some_and(|w| !w.is_empty())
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
