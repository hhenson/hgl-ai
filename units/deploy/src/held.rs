//! `held` in `[deploy]` of the host file: the service reads and answers, and gives no order
//! by itself. It is read again at each event, so a change needs no restart.
use super::*;
use proof::Age;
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
    // What `Proof::find_installed` found. `None`: the version is the wanted one, or a request
    // for that is not carried out yet.
    fn age(
        &self,
        unit: &str,
        installed: Option<&String>,
        build: &str,
        wanted: &str,
    ) -> Option<Age> {
        let installed = installed.filter(|v| *v != wanted)?;
        if self.rolling(unit, wanted, installed) {
            return None;
        }
        let of = (unit.to_owned(), installed.clone(), build.to_owned());
        let found = self.ages.get(&of).filter(|(beside, _)| beside == wanted);
        let unknown = || Age::Unknown("not looked up yet".into());
        Some(found.map_or_else(unknown, |(_, age)| age.clone()))
    }

    /// Why an ordinary round leaves the unit of this host as it is: its version is newer than
    /// the wanted one, or nobody can tell. A request for that version goes all the same.
    pub(crate) fn stays(&self, host: &str, unit: &str, r: &Record, wanted: &str) -> Option<String> {
        let installed = r.installed.as_deref().unwrap_or_default();
        let why = match self.age(unit, r.installed.as_ref(), &r.build, wanted)? {
            Age::Older => return None,
            Age::Newer => {
                return Some(format!(
                    "installed is newer: {installed} on {host} landed after {wanted}"
                ));
            }
            Age::Unbuilt => "no build of it is known".into(),
            Age::Unknown(why) => why,
        };
        Some(format!(
            "cannot tell if {installed} on {host} landed after {wanted}, \
             roll that one by request: {why}"
        ))
    }

    /// `stays` of each host with the unit, those with a newer version first. Where the wanted
    /// one has no build, only those: that is what the others wait for.
    pub(crate) fn all_stay(
        &self,
        hosts: &Map<String, Host>,
        unit: &str,
        wanted: &str,
    ) -> Option<String> {
        let (mut newer, mut unknown) = (Vec::new(), Vec::new());
        for (name, host) in hosts {
            let Some(r) = host.units.get(unit) else {
                continue;
            };
            match self.age(unit, r.installed.as_ref(), &r.build, wanted) {
                Some(Age::Newer) => newer.extend(self.stays(name, unit, r, wanted)),
                Some(Age::Unknown(_)) => unknown.extend(self.stays(name, unit, r, wanted)),
                _ => {}
            }
        }
        newer.append(&mut unknown);
        (!newer.is_empty()).then(|| newer.join("; "))
    }

    /// The hosts with a unit that this round found, for what is judged once it is over.
    pub(crate) fn note_running<'a>(&mut self, hosts: impl Iterator<Item = (&'a String, &'a Host)>) {
        let units = hosts.flat_map(|(name, host)| host.units.iter().map(move |u| (name, u)));
        let units = units.map(|(name, (unit, r))| {
            (
                name.clone(),
                unit.clone(),
                r.installed.clone(),
                r.build.clone(),
            )
        });
        self.running = units.collect();
    }

    /// The unit stays as it is on some host, by what is wanted now. An override would move
    /// it there too.
    pub(crate) fn staying(&self, unit: &str) -> bool {
        let Some(wanted) = self.wanted.get(unit) else {
            return false;
        };
        let mut hosts = self.running.iter().filter(|(_, u, ..)| u == unit);
        hosts.any(|(_, _, installed, build)| self.keeps(unit, installed.as_ref(), build, wanted))
    }

    /// It is no older one, as far as anybody can tell.
    pub(crate) fn keeps(
        &self,
        unit: &str,
        installed: Option<&String>,
        build: &str,
        wanted: &str,
    ) -> bool {
        let age = self.age(unit, installed, build, wanted);
        matches!(age, Some(Age::Newer | Age::Unknown(_)))
    }

    /// The round has found what goes next while deploy is held.
    pub(crate) fn has_next(&self) -> bool {
        self.would.as_ref().is_some_and(|w| !w.is_empty())
    }

    /// What this host lacks of the wanted versions. It lacks none that is older than its own.
    pub(crate) fn wanted_on(&self, host: &Host) -> Map<String, String> {
        let newer = |unit: &str, wanted: &str| {
            host.units.get(unit).is_some_and(|r| {
                let age = self.age(unit, r.installed.as_ref(), &r.build, wanted);
                matches!(age, Some(Age::Newer))
            })
        };
        let wanted = self.wanted.iter();
        let wanted = wanted.filter(|(unit, version)| !newer(unit, version));
        wanted.map(|(u, v)| (u.clone(), v.clone())).collect()
    }
}

#[cfg(test)]
mod tests;
