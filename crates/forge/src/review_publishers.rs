//! Read-only projection of the hub's public user registry. Never derive
//! publication authority from a Notes header or a writable host heartbeat.
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default)]
pub struct ReviewPublishers {
    registry: Option<PathBuf>,
    coordinator_user: Option<String>,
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
    seat: Option<Seat>,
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
            coordinator_user: cfg.fleet.review_coordinator_user.clone(),
            registry: cfg.fleet.review_registry.clone().or_else(|| {
                cfg.server
                    .as_ref()
                    .filter(|server| server.auth == hgl_ai_config::HubAuth::Users)
                    .and_then(|_| cfg.data_dir().ok())
                    .map(|dir| dir.join("hub-users.toml"))
            }),
            bridges,
        }
    }

    pub fn host(&self, seat: &Seat) -> Option<&str> {
        let mut hosts = self
            .bridges
            .iter()
            .filter(|(_, seats)| seats.contains(seat));
        let (host, _) = hosts.next()?;
        hosts.next().is_none().then_some(host)
    }

    /// Refresh at evidence collection and dispatch, including after revocation.
    pub fn keys(&self, controller: &Seat, coord: &Seat) -> BTreeMap<Seat, Vec<String>> {
        self.registry
            .as_ref()
            .filter(|path| path.is_absolute())
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| toml::from_str::<Registry>(&text).ok())
            .map(|reg| self.resolve(&reg, controller, coord))
            .unwrap_or_default()
    }

    fn resolve(
        &self,
        reg: &Registry,
        controller: &Seat,
        coord: &Seat,
    ) -> BTreeMap<Seat, Vec<String>> {
        let mut keys = BTreeMap::<Seat, Vec<String>>::new();
        if reg.installing.is_some() {
            return keys;
        }
        let unique = |role, name: Option<&str>, seat: Option<&Seat>| {
            let mut users = reg.user.iter().filter(|u| {
                u.role == role && u.seat.as_ref() == seat && name.is_none_or(|n| u.name == n)
            });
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
        for seat in self.bridges.values().flatten() {
            if (seat != coord || coord == controller)
                && let Some(host) = self.host(seat)
                && let Some(key) = unique(PublisherRole::Seat, Some(host), None)
            {
                keys.insert(seat.clone(), vec![key]);
            }
        }
        // A dedicated bound controller can coexist with its ordinary bridge.
        // Unbound operator credentials never establish a seat.
        if let Some(key) = unique(PublisherRole::Controller, None, Some(controller)) {
            keys.entry(controller.clone()).or_default().push(key);
        }
        if coord != controller
            && let Some(user) = self.coordinator_user.as_deref()
            && let Some(key) = unique(PublisherRole::Coord, Some(user), None)
        {
            keys.insert(coord.clone(), vec![key]);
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
            name = "operator"
            role = "controller"
            nkey = "unbound"
        "#,
        )
        .unwrap();
        let keys = authority.resolve(&reg, &controller, &coord);
        assert_eq!(keys[&controller], ["shared"]);
        assert_eq!(keys[&reviewer], ["shared"]);
        assert!(!keys.contains_key(&coord));
        authority.coordinator_user = Some("dispatch".into());
        reg.user.push(
            toml::from_str(
                "name = 'dedicated'\nrole = 'controller'\nseat = 'controller'\nnkey = 'own'",
            )
            .unwrap(),
        );
        let keys = authority.resolve(&reg, &controller, &coord);
        assert_eq!(keys[&controller], ["shared", "own"]);
        assert_eq!(keys[&coord], ["coordinator"]);
        reg.revoking.push(Revoked {
            name: "dedicated".into(),
            nkey: "own".into(),
        });
        authority
            .bridges
            .insert("other".into(), [reviewer.clone()].into());
        let keys = authority.resolve(&reg, &controller, &coord);
        assert!(!keys.contains_key(&reviewer));
        assert_eq!(keys[&controller], ["shared"]);
        reg.installing = Some("partial".into());
        assert!(authority.resolve(&reg, &controller, &coord).is_empty());
    }
}
