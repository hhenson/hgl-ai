//! Read-only projection of the hub's public user registry. Never derive
//! publication authority from a Notes header or a writable host heartbeat.
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default)]
pub struct ReviewPublishers {
    registry: Option<PathBuf>,
    bridges: BTreeMap<String, BTreeSet<Seat>>,
}

#[derive(Deserialize)]
struct Registry {
    installing: Option<String>,
    #[serde(default)]
    revoking: Vec<Revoked>,
    user: Vec<User>,
}

#[derive(Deserialize)]
struct Revoked {
    name: String,
    nkey: String,
}

#[derive(Deserialize)]
struct User {
    name: String,
    role: PublisherRole,
    nkey: String,
}

/// The subset of hub user roles that can publish review evidence.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PublisherRole {
    Seat,
    Controller,
    Coord,
    #[serde(other)]
    Other,
}

impl ReviewPublishers {
    pub(super) fn new(cfg: &Config) -> Self {
        let mut bridges = cfg.fleet.bridge_hosts.clone();
        bridges
            .entry(cfg.host.clone())
            .or_default()
            .extend(cfg.seats.iter().map(|s| s.name.clone()));
        Self {
            registry: cfg
                .server
                .as_ref()
                .filter(|server| server.auth == hgl_ai_config::HubAuth::Users)
                .and_then(|_| cfg.data_dir().ok())
                .map(|dir| dir.join("hub-users.toml")),
            bridges,
        }
    }

    /// Refresh at evidence collection and dispatch, including after revocation.
    pub fn keys(&self, controller: &Seat, coord: &Seat) -> BTreeMap<Seat, String> {
        self.registry
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| toml::from_str::<Registry>(&text).ok())
            .map(|reg| self.resolve(&reg, controller, coord))
            .unwrap_or_default()
    }

    fn resolve(&self, reg: &Registry, controller: &Seat, coord: &Seat) -> BTreeMap<Seat, String> {
        let mut keys = BTreeMap::new();
        if reg.installing.is_some() {
            return keys;
        }
        let unique = |role: PublisherRole, name: Option<&str>| {
            let mut users = reg
                .user
                .iter()
                .filter(|u| u.role == role && name.is_none_or(|n| u.name == n));
            let u = users.next()?;
            (users.next().is_none()
                && !reg
                    .revoking
                    .iter()
                    .any(|old| old.name == u.name || old.nkey == u.nkey)
                && reg
                    .user
                    .iter()
                    .filter(|x| x.name == u.name || x.nkey == u.nkey)
                    .count()
                    == 1)
                .then_some(u.nkey.clone())
        };
        for (host, seats) in &self.bridges {
            if let Some(key) = unique(PublisherRole::Seat, Some(host)) {
                for seat in seats {
                    if self
                        .bridges
                        .values()
                        .filter(|members| members.contains(seat))
                        .count()
                        == 1
                    {
                        keys.insert(seat.clone(), key.clone());
                    }
                }
            }
        }
        // A dedicated controller credential takes precedence over the host's
        // shared seat key. The release-only controller-bridge role cannot sign.
        if reg.user.iter().any(|u| u.role == PublisherRole::Controller) {
            keys.remove(controller);
            if let Some(key) = unique(PublisherRole::Controller, None) {
                keys.insert(controller.clone(), key);
            }
        }
        if coord != controller {
            keys.remove(coord);
            if let Some(key) = unique(PublisherRole::Coord, None) {
                keys.insert(coord.clone(), key);
            }
        }
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_comes_from_the_registry_and_unambiguous_seat_placement() {
        let controller = Seat::new("controller").unwrap();
        let coord = Seat::new("coord").unwrap();
        let reviewer = Seat::new("r1").unwrap();
        let mut cfg = Config::new("hub");
        cfg.fleet.bridge_hosts.insert(
            "worker".into(),
            [controller.clone(), reviewer.clone()].into(),
        );
        let mut authority = ReviewPublishers::new(&cfg);
        let mut reg: Registry = toml::from_str(
            r#"
            [[user]]
            name = "worker"
            role = "seat"
            nkey = "shared"
            [[user]]
            name = "dispatch"
            role = "coord"
            nkey = "coordinator"
            [[user]]
            name = "release"
            role = "controller-bridge"
            nkey = "release-only"
        "#,
        )
        .unwrap();
        let keys = authority.resolve(&reg, &controller, &coord);
        assert_eq!(keys[&controller], "shared");
        assert_eq!(keys[&reviewer], "shared");
        assert_eq!(keys[&coord], "coordinator");

        reg.user
            .push(toml::from_str("name = 'dedicated'\nrole = 'controller'\nnkey = 'own'").unwrap());
        assert_eq!(
            authority.resolve(&reg, &controller, &coord)[&controller],
            "own"
        );
        reg.revoking.push(Revoked {
            name: "dedicated".into(),
            nkey: "own".into(),
        });
        authority
            .bridges
            .insert("other".into(), [reviewer.clone()].into());
        let keys = authority.resolve(&reg, &controller, &coord);
        assert!(!keys.contains_key(&reviewer));
        assert!(!keys.contains_key(&controller));
        reg.installing = Some("partial".into());
        assert!(authority.resolve(&reg, &controller, &coord).is_empty());
    }
}
