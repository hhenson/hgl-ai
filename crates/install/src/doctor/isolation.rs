use super::Check;
use hgl_ai_bus::privilege::Inventory;
use hgl_ai_config::Config;

pub(super) fn checks(env: &crate::Env, cfg: &Config) -> Vec<Check> {
    let dir = env.account_paths.config_dir(&env.home);
    let selected = env.credential_override.as_deref().map(|p| env.expand(p));
    let mut checks = vec![];
    let result =
        Inventory::scan(cfg, &dir, selected.as_deref(), |p| Ok(env.expand(p))).and_then(|files| {
            for file in &files.unknown {
                checks.push(Check::warn(
                    "credential role",
                    format!("{} has unknown role", file.display()),
                    "install a credential with a role line",
                ));
            }
            files.check_bridge(
                cfg,
                selected
                    .as_deref()
                    .unwrap_or(&env.expand(&cfg.hub.token_file)),
            )
        });
    let name = "controller credential isolation";
    checks.push(match result {
        Ok(()) => Check::ok(name, "seat rows allowed for this account"),
        Err(e) => Check::fail(name, e.to_string(), "keep controller credentials with the controller alone and restart credentials in a seatless account"),
    });
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::{Level, tests::healthy};
    use hgl_ai_proto::{Role, Seat};

    #[test]
    fn doctor_checks_an_override_outside_the_account_directory() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        let cfg = Config::load(&f.env.config_path).unwrap();
        std::fs::write(f.env.home.join("external"), "role = controller").unwrap();
        f.env.credential_override = Some("~/external".into());
        let all = checks(&f.env, &cfg);
        assert!(all.iter().any(|c| c.level == Level::Fail
            && c.detail.contains("external")
            && c.detail.contains("w1")));
    }

    #[test]
    fn doctor_checks_the_account_even_with_another_config_and_no_override() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        let mut cfg = Config::load(&f.env.config_path).unwrap();
        let worker = cfg.seats[0].clone();
        let mut control = worker.clone();
        control.role = Role::Controller;
        control.name = Seat::new("leader").unwrap();
        cfg.github.controller = "leader".into();
        let dir = f.env.config_dir();
        f.env.config_path = d.path().join("other.toml");
        let verify = |cfg: &Config, refused: Option<&str>| {
            let all = checks(&f.env, cfg);
            let check = all.last().unwrap();
            if let Some(name) = refused {
                assert_eq!(check.level, Level::Fail, "{all:?}");
                assert!(check.detail.contains(name), "{check:?}");
            } else {
                assert_eq!(check.level, Level::Ok, "{all:?}");
            }
        };
        std::fs::write(dir.join("shared.cred"), "role = \"coord\"").unwrap();
        std::fs::write(dir.join("bridge.cred"), "role = \"controller-bridge\"").unwrap();
        verify(&cfg, None);
        std::fs::write(
            dir.join("other.cred"),
            "role = \"controller\"\nseat = \"leader\"\nseed = hidden",
        )
        .unwrap();
        verify(&cfg, Some("w1"));
        cfg.seats = vec![control.clone(), worker.clone()];
        verify(&cfg, Some("w1"));
        cfg.seats[1].role = Role::Controller;
        verify(&cfg, Some("w1"));
        cfg.seats.remove(0);
        verify(&cfg, Some("w1"));
        cfg.seats = vec![control.clone()];
        // The default still has the worker even though the supplied config passes.
        verify(&cfg, Some("w1"));
        let default = dir.join("config.toml");
        cfg.save(&default).unwrap();
        verify(&cfg, None);
        let mut other = cfg.clone();
        other.github.controller = "ctl2".into();
        other.seats[0].name = Seat::new("ctl2").unwrap();
        verify(&other, Some("ctl2"));
        std::fs::write(dir.join("second.cred"), "role = controller\nseat = ctl2").unwrap();
        verify(&cfg, Some("leader"));
        verify(&other, Some("ctl2"));
        std::fs::remove_file(dir.join("second.cred")).unwrap();
        cfg.seats.clear();
        cfg.save(&default).unwrap();
        verify(&cfg, None);
        cfg.seats = vec![control];
        std::fs::write(dir.join("other.cred"), "role = controller").unwrap();
        verify(&cfg, Some("leader"));
        std::fs::write(dir.join("restart.cred"), "role = host-restart").unwrap();
        verify(&cfg, Some("leader"));
        std::fs::remove_file(dir.join("other.cred")).unwrap();
        verify(&cfg, Some("leader"));
        cfg.seats = vec![worker];
        verify(&cfg, Some("w1"));
        cfg.seats.clear();
        std::fs::write(dir.join("other.cred"), "role = controller").unwrap();
        verify(&cfg, None);
        std::fs::remove_file(dir.join("restart.cred")).unwrap();
        verify(&cfg, None);
        std::fs::write(dir.join("missing.cred"), "seed = hidden").unwrap();
        let all = checks(&f.env, &cfg);
        assert!(all.iter().any(|c| c.level == Level::Warn
            && c.detail.contains("missing.cred")
            && c.detail.contains("unknown")));
        assert!(!format!("{all:?}").contains("hidden"));
    }
}
