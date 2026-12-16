use super::*;

/// Use the same identity for ExecStartPre, runtime and stopped-runner
/// checks. A different caller can have an entirely empty, healthy hub.
fn installed_identity(sys: &dyn System, cfg: &Config) -> Result<(), Check> {
    let env = sys.env();
    if env.config_path != Path::new(LANDER_CONFIG)
        || env.credential_override.is_some()
        || cfg.github.landing_via_sudo
        || !sys
            .query(&Cmd::new("id").arg("-un").timeout(PROBE))
            .is_ok_and(|o| o.ok() && o.stdout.trim() == env.install.lander_user)
    {
        return Err(fail(
            "lander identity",
            "run as the installed lander with its fixed configuration and no credential override",
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Stores {
    state: i128,
    locks: i128,
    notes: String,
}

impl Stores {
    async fn read(bus: &Bus) -> Option<Self> {
        Some(Self {
            state: bus.state_identity().await.ok()?,
            locks: bus.locks_identity().await.ok()?,
            notes: bus.notes_tail().await.ok()?.0,
        })
    }
}

pub struct LandingHub {
    pub bus: Bus,
    stores: Stores,
    key: String,
    role: Role,
}

impl LandingHub {
    pub async fn open(sys: &dyn System, cfg: &Config, role: Role) -> Result<Self, Check> {
        if role == Role::Lander {
            installed_identity(sys, cfg)?;
        }
        if !cfg
            .token_file()
            .is_ok_and(|path| sys.mode(&path).is_ok_and(crate::token::mode_ok))
        {
            return Err(fail("lander hub", "require a private role credential"));
        }
        let bus = Bus::connect(cfg)
            .await
            .map_err(|_| fail("lander hub", "cannot connect"))?;
        Self::bind(bus, role).await
    }

    async fn bind(bus: Bus, role: Role) -> Result<Self, Check> {
        let Some(key) = bus
            .nkey_public()
            .filter(|_| bus.credential_role() == Some(role.as_str()))
        else {
            return Err(fail(
                "lander hub",
                "wrong hub credential role or missing NKey",
            ));
        };
        let stores = Stores::read(&bus)
            .await
            .ok_or_else(|| fail("lander hub", "cannot identify hub stores"))?;
        Ok(Self {
            bus,
            stores,
            key,
            role,
        })
    }

    pub(super) fn state(&self) -> i128 {
        self.stores.state
    }

    /// Bracket the lease, journal and Notes reads with the store incarnations.
    pub async fn confirm(&self) -> Check {
        if Stores::read(&self.bus).await.as_ref() != Some(&self.stores) {
            return fail("lander hub", "cannot confirm the same hub stores");
        }
        let digest = |s: &str| hex::encode(Sha256::digest(s.as_bytes()));
        Check::ok(
            "lander hub",
            format!(
                "{} key {} broker {} HGL_LOCKS {} HGL_STATE {} Notes {}",
                self.role.as_str(),
                digest(&self.key),
                digest(self.bus.url()),
                self.stores.locks,
                self.stores.state,
                self.stores.notes
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Os, Output, sys::fake::Fake};

    #[test]
    fn handoff_uses_only_the_installed_account_and_its_fixed_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let mut sys = Fake::new(dir.path(), Os::Linux);
        let mut cfg = Config::new("fixture");
        cfg.github.landing_via_sudo = false;
        let user = sys.env.install.lander_user.clone();
        sys.on(move |_| Output::success(&user));
        sys.env.credential_override = None;
        assert!(installed_identity(&sys, &cfg).is_err());
        sys.env.config_path = LANDER_CONFIG.into();
        assert!(installed_identity(&sys, &cfg).is_ok());
        sys.env.credential_override = Some("alternate".into());
        assert!(installed_identity(&sys, &cfg).is_err());
        sys.env.credential_override = None;
        cfg.github.landing_via_sudo = true;
        assert!(installed_identity(&sys, &cfg).is_err());
        cfg.github.landing_via_sudo = false;
        sys.on(|_| Output::success("other"));
        assert!(installed_identity(&sys, &cfg).is_err());
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn handoff_distinguishes_two_initialized_hubs_and_the_reader_role() {
        use crate::{nats, users::Registry};
        use hgl_ai_test_hub::HubOptions;
        let mut users = Registry::default();
        let admin = users.issue("admin", Role::Admin, false).unwrap();
        let landing = users.issue("landing", Role::Lander, false).unwrap();
        let coordinator = users.issue("coordinator", Role::Coord, false).unwrap();
        let mut evidence = Vec::new();
        for interrupted in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = dir.path().join("store");
            std::fs::create_dir(&store).unwrap();
            let hub = HubOptions::conf(nats::render_conf(
                &nats::loopback(0).ip().to_string(),
                0,
                &store,
                &nats::Auth::Accounts(&users),
            ))
            .dir(dir.path())
            .start();
            let connect = async |key: &str| {
                Bus::connect_with(hub.url(), hgl_ai_bus::parse_credential(key).unwrap())
                    .await
                    .unwrap()
            };
            let admin = connect(&admin).await;
            admin.provision().await.unwrap();
            if interrupted {
                admin.state_put("landing.one.7", "partial").await.unwrap();
            }
            assert!(
                LandingHub::bind(connect(&coordinator).await, Role::Lander)
                    .await
                    .is_err()
            );
            let hub_reader = LandingHub::bind(connect(&landing).await, Role::Lander)
                .await
                .unwrap();
            let coord = LandingHub::bind(connect(&coordinator).await, Role::Coord)
                .await
                .unwrap();
            assert_eq!(hub_reader.stores, coord.stores);
            assert_eq!(
                hub_reader
                    .bus
                    .landing_prs("one")
                    .await
                    .unwrap()
                    .contains(&7),
                interrupted
            );
            let check = hub_reader.confirm().await;
            assert_eq!(check.level, crate::doctor::Level::Ok);
            assert!(!check.detail.contains(hub.url()));
            assert!(check.detail.contains(&format!(
                "HGL_LOCKS {}",
                admin.locks_identity().await.unwrap()
            )));
            assert!(check.detail.contains(&format!(
                "HGL_STATE {}",
                admin.state_identity().await.unwrap()
            )));
            evidence.push((hub_reader.stores, check.detail));
        }
        assert_ne!(evidence[0].0, evidence[1].0);
        assert_ne!(evidence[0].1, evidence[1].1);
    }
}
