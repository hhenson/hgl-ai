//! Read-only projection of the hub's public user registry. Never derive
//! publication authority from a Notes header or a writable host heartbeat.
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default)]
pub struct ReviewPublishers {
    registry: Option<PathBuf>,
    coordinator_user: Option<String>,
    controller_user: Option<String>,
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
            controller_user: cfg.fleet.review_controller_user.clone(),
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

    /// Why `seat` has no publisher key, for refusal reasons (hgl-ai#2526).
    /// Names configuration facts only: never a key, user or path.
    pub fn why_absent(&self, seat: &Seat) -> &'static str {
        self.why_absent_as(seat, None)
    }

    /// [`Self::why_absent`] for a review request's sender: the controller,
    /// or a distinct coordinator, whose key comes only from the configured
    /// coordinator user, never from bridge placement. A configured controller
    /// user likewise replaces the controller's placement.
    pub fn why_assigner_absent(
        &self,
        seat: &Seat,
        controller: &Seat,
        coord: &Seat,
    ) -> &'static str {
        self.why_absent_as(seat, Some((controller, coord)))
    }

    fn why_absent_as(&self, seat: &Seat, assigners: Option<(&Seat, &Seat)>) -> &'static str {
        let Some(path) = self.registry.as_ref().filter(|path| path.is_absolute()) else {
            return "no review registry configured";
        };
        match std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<Registry>(&text).ok())
        {
            None => "review registry unreadable",
            Some(reg) => self.absent_in_as(&reg, seat, assigners),
        }
    }

    #[cfg(test)]
    fn absent_in(&self, reg: &Registry, seat: &Seat) -> &'static str {
        self.absent_in_as(reg, seat, None)
    }

    fn absent_in_as(
        &self,
        reg: &Registry,
        seat: &Seat,
        assigners: Option<(&Seat, &Seat)>,
    ) -> &'static str {
        if reg.installing.is_some() {
            return "review registry mid-install";
        }
        if let Some((controller, coord)) = assigners {
            if seat == coord && coord != controller {
                return if self.coordinator_user.is_some() {
                    "no unique, unrevoked registry user for the review coordinator"
                } else {
                    "no review coordinator user configured"
                };
            }
            if seat == controller && self.controller_user.is_some() {
                return "no unique, unrevoked registry user for the review controller";
            }
            if seat == controller && self.host(seat).is_none() {
                return "no unique, unrevoked registry user bound to the controller";
            }
        }
        match self.bridges.values().filter(|s| s.contains(seat)).count() {
            0 => "no seat placement in [fleet.bridge_hosts]; run hgl-ai seat register-review",
            1 => {
                "no unique, unrevoked seat user for its bridge; see hgl-ai server user add --role seat"
            }
            _ => "seat on more than one bridge",
        }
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
                && (seat != controller || self.controller_user.is_none())
                && let Some(host) = self.host(seat)
                && let Some(key) = unique(PublisherRole::Seat, Some(host), None)
            {
                keys.insert(seat.clone(), vec![key]);
            }
        }
        // The named user stands in for the bridge on the controller's host,
        // which can be another seat's bridge (hgl-ai#2917).
        if let Some(user) = self.controller_user.as_deref()
            && let Some(key) = unique(PublisherRole::Seat, Some(user), None)
        {
            keys.insert(controller.clone(), vec![key]);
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
        assert_eq!(
            authority.absent_in(&reg, &reviewer),
            "seat on more than one bridge"
        );
        let stranger = Seat::new("r9").unwrap();
        assert_eq!(
            authority.absent_in(&reg, &stranger),
            "no seat placement in [fleet.bridge_hosts]; run hgl-ai seat register-review"
        );
        // A distinct coordinator's key comes only from its configured user.
        let assigner = |authority: &ReviewPublishers, seat: &Seat| {
            authority.absent_in_as(&reg, seat, Some((&controller, &coord)))
        };
        assert_eq!(
            assigner(&authority, &coord),
            "no unique, unrevoked registry user for the review coordinator"
        );
        let mut unset = authority.clone();
        unset.coordinator_user = None;
        assert_eq!(
            assigner(&unset, &coord),
            "no review coordinator user configured"
        );
        let mut unplaced = authority.clone();
        unplaced.bridges.clear();
        assert_eq!(
            assigner(&unplaced, &controller),
            "no unique, unrevoked registry user bound to the controller"
        );
        reg.installing = Some("partial".into());
        assert!(authority.resolve(&reg, &controller, &coord).is_empty());
        assert_eq!(
            authority.absent_in(&reg, &controller),
            "review registry mid-install"
        );
        authority.registry = None;
        assert_eq!(
            authority.why_absent(&controller),
            "no review registry configured"
        );
        authority.registry = Some("/nonexistent/hub-users.toml".into());
        assert_eq!(
            authority.why_absent(&controller),
            "review registry unreadable"
        );
    }

    /// The controller and `w1` on host `shared`, whose bridge signs with
    /// `bridge`. The controller's own bridge is registered as `desk` and
    /// signs with `own`.
    fn shared_host() -> (ReviewPublishers, Registry, Seat, Seat) {
        let controller = Seat::new("controller").unwrap();
        let worker = Seat::new("w1").unwrap();
        let mut cfg = Config::new("shared");
        cfg.fleet
            .bridge_hosts
            .insert("shared".into(), [controller.clone(), worker.clone()].into());
        cfg.fleet.review_controller_user = Some("desk".into());
        let reg = toml::from_str(
            r#"
            [[user]]
            name = "shared"
            role = "seat"
            nkey = "bridge"
            [[user]]
            name = "desk"
            role = "seat"
            nkey = "own"
        "#,
        )
        .unwrap();
        (ReviewPublishers::new(&cfg), reg, controller, worker)
    }

    // hgl-ai#2917: the controller's bridge shares its host with another
    // bridge, so placement alone names the other bridge's key.
    #[test]
    fn a_named_controller_user_replaces_the_key_of_the_bridge_on_its_host() {
        let (mut authority, mut reg, controller, worker) = shared_host();
        let coord = Seat::new("coord").unwrap();
        for coord in [&coord, &controller] {
            let keys = authority.resolve(&reg, &controller, coord);
            assert_eq!(keys[&controller], ["own"]);
            assert_eq!(keys[&worker], ["bridge"]);
        }
        // A user bound to the controller seat still adds its key.
        reg.user.push(
            toml::from_str(
                "name = 'bound'\nrole = 'controller'\nseat = 'controller'\nnkey = 'console'",
            )
            .unwrap(),
        );
        let keys = authority.resolve(&reg, &controller, &coord);
        assert_eq!(keys[&controller], ["own", "console"]);
        authority.controller_user = None;
        let keys = authority.resolve(&reg, &controller, &coord);
        assert_eq!(keys[&controller], ["bridge", "console"]);
    }

    #[test]
    fn a_missing_revoked_or_duplicate_controller_user_gives_no_key() {
        let user = |text: &str| toml::from_str::<User>(text).unwrap();
        for case in [
            "missing",
            "other role",
            "revoked name",
            "revoked key",
            "duplicate name",
            "duplicate key",
        ] {
            let (authority, mut reg, controller, worker) = shared_host();
            let revoked = |name: &str, nkey: &str| Revoked {
                name: name.into(),
                nkey: nkey.into(),
            };
            match case {
                "missing" => reg.user.retain(|u| u.name != "desk"),
                "other role" => reg.user[1].role = PublisherRole::Coord,
                "revoked name" => reg.revoking.push(revoked("desk", "old")),
                "revoked key" => reg.revoking.push(revoked("old", "own")),
                "duplicate name" => reg
                    .user
                    .push(user("name = 'desk'\nrole = 'seat'\nnkey = 'second'")),
                _ => reg
                    .user
                    .push(user("name = 'copy'\nrole = 'coord'\nnkey = 'own'")),
            }
            let coord = Seat::new("coord").unwrap();
            let keys = authority.resolve(&reg, &controller, &coord);
            assert_eq!(keys.get(&controller), None, "{case}");
            assert_eq!(keys[&worker], ["bridge"], "{case}");
            assert_eq!(
                authority.absent_in_as(&reg, &controller, Some((&controller, &coord))),
                "no unique, unrevoked registry user for the review controller",
                "{case}"
            );
        }
    }
}
