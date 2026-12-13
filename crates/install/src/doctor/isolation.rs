use super::Check;
use hgl_ai_bus::privilege::Inventory;
use hgl_ai_config::{CREDENTIAL_ENV, Config};

pub(super) fn checks(env: &crate::Env, cfg: &Config) -> Vec<Check> {
    let dir = env.account_paths.config_dir(&env.home);
    let selected = std::env::var_os(CREDENTIAL_ENV)
        .filter(|p| !p.is_empty())
        .map(|p| env.expand(&p.to_string_lossy()));
    let mut checks = vec![];
    let result = Inventory::scan(&dir, &env.expand(&cfg.hub.token_file), selected.as_deref())
        .and_then(|files| {
            for file in &files.unknown {
                checks.push(Check::warn(
                    "credential role",
                    format!("{} has unknown role", file.display()),
                    "install a credential with a role line",
                ));
            }
            files.check(cfg)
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
            "role = \"controller\"\nseed = hidden",
        )
        .unwrap();
        verify(&cfg, Some("w1"));
        cfg.seats = vec![control.clone(), worker.clone()];
        verify(&cfg, Some("w1"));
        cfg.seats[1].role = Role::Controller;
        verify(&cfg, Some("w1"));
        cfg.seats.remove(0);
        verify(&cfg, Some("w1"));
        cfg.seats = vec![control];
        verify(&cfg, None);
        std::fs::write(dir.join("restart.cred"), "role = host-restart").unwrap();
        verify(&cfg, Some("leader"));
        cfg.seats = vec![worker];
        std::fs::remove_file(dir.join("other.cred")).unwrap();
        verify(&cfg, Some("w1"));
        cfg.seats.clear();
        std::fs::write(dir.join("other.cred"), "role = controller").unwrap();
        verify(&cfg, None);
        std::fs::write(dir.join("missing.cred"), "seed = hidden").unwrap();
        let all = checks(&f.env, &cfg);
        assert!(all.iter().any(|c| c.level == Level::Warn
            && c.detail.contains("missing.cred")
            && c.detail.contains("unknown")));
        assert!(!format!("{all:?}").contains("hidden"));
    }
}
