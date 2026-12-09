use super::*;

pub(super) const SLACK_CRED: &str = "hub-users/slack.cred";

pub(super) const SLACK_FILES: [&str; 3] = [SLACK_CRED, BOT_TOKEN_FILE, APP_TOKEN_FILE];

fn slack_server_checks(dir: &Path, uid: Option<u32>) -> Vec<Check> {
    SLACK_FILES
        .into_iter()
        .map(|file| {
            let name = format!("Slack {file}");
            let path = dir.join(file);
            match std::fs::symlink_metadata(&path) {
                Err(e) => Check::fail(
                    name,
                    e.to_string(),
                    "`hgl-ai server install --slack --keep-token`",
                ),
                Ok(meta) if !meta.is_file() => Check::fail(
                    name,
                    "expected a regular file",
                    format!(
                        "replace {} with a regular mode-0600 file owned by the server user",
                        path.display()
                    ),
                ),
                Ok(meta) if meta.mode() & 0o7777 != 0o600 => {
                    let mode = meta.mode() & 0o7777;
                    Check::fail(
                        name,
                        format!("mode {mode:o}, expected 600"),
                        format!("`chmod 600 {}`", path.display()),
                    )
                }
                Ok(meta) if Some(meta.uid()) != uid => Check::fail(
                    name,
                    "expected ownership by the server user",
                    format!("`sudo chown $(id -un) {}`", path.display()),
                ),
                Ok(_) => Check::ok(name, "owned by the server user, mode 600"),
            }
        })
        .collect()
}

/// The server side and the client side apart (docs/install.md): the server user's home
/// is its own (mode 0700), and owner-channel credentials are out of the client user's
/// reach (checked where the client runs: `client` false for an installer whose client
/// is another user); on the server user's side, its credentials are its own, mode 0600.
pub(super) fn separation_checks(
    sys: &dyn System,
    c: &Config,
    server_user: Option<&ServerUser>,
    client: bool,
) -> Vec<Check> {
    let env = sys.env();
    let mut out = Vec::new();
    let me = sys
        .query(&Cmd::new("id").arg("-u"))
        .ok()
        .and_then(|o| o.stdout.trim().parse::<u32>().ok());
    if let Some(su) = server_user {
        let home = env.expand(&su.home);
        let stat = match env.os {
            crate::Os::Linux => Cmd::new("stat").args(["-c", "%U %a"]),
            crate::Os::MacOs => Cmd::new("stat").args(["-f", "%Su %Lp"]),
        }
        .arg(home.display().to_string());
        let got = sys
            .query(&stat)
            .ok()
            .filter(|o| o.ok())
            .map(|o| o.stdout.trim().to_string());
        let want = format!("{} 700", su.name);
        out.push(match got {
            Some(g) if g == want => Check::ok(
                "server user",
                format!("{} owns {} (mode 700)", su.name, su.home),
            ),
            Some(g) => Check::fail(
                "server user",
                format!("{}: owner and mode are {g}, not {want}", su.home),
                format!(
                    "`sudo chown -R {0} {1} && sudo chmod 700 {1}`",
                    su.name, su.home
                ),
            ),
            None => Check::fail(
                "server user",
                format!("no {}", su.home),
                "`hgl-ai server install`",
            ),
        });
        let layout = crate::system::Layout::new(sys, home);
        let cred = layout.console_cred();
        if client {
            out.push(if sys.can_read(&cred) {
                Check::fail(
                    "console credential",
                    format!(
                        "{} is readable by you, the client user: an agent could speak as the owner",
                        cred.display()
                    ),
                    format!(
                        "`sudo chmod 700 {}` and `sudo chmod 600 {}`",
                        su.home,
                        cred.display()
                    ),
                )
            } else {
                Check::ok("console credential", "not readable by the client user")
            });
            if su.slack {
                let dir = layout.config_dir();
                for file in SLACK_FILES {
                    let name = format!("Slack {file}");
                    let path = dir.join(file);
                    out.push(if sys.can_read(&path) {
                        Check::fail(
                            name,
                            format!("{} is readable by the client user", path.display()),
                            format!("`sudo chmod 700 {}`", su.home),
                        )
                    } else {
                        Check::ok(name, "not readable by the client user")
                    });
                }
            }
        }
    } else if let Some(srv) = &c.server {
        let cred = env.config_dir().join("hub-users/console.cred");
        if srv.units == hgl_ai_config::Units::User && sys.exists(&cred) {
            out.push(Check::warn(
                "console credential",
                "a same-user install: this user, and every agent it runs, can read the console's credential",
                "install the server side as its own user (`hgl-ai server install` without --same-user)",
            ));
        }
        if srv.units == hgl_ai_config::Units::System {
            // As the server user: its secrets are its own, mode 0600.
            let config_dir = env.config_dir();
            let slack_cred = config_dir.join(SLACK_CRED);
            if c.slack.is_some() {
                out.extend(slack_server_checks(&config_dir, me));
            }
            let mut files = vec![env.expand(&c.hub.token_file)];
            let dir = config_dir.join("hub-users");
            if let Ok(rd) = std::fs::read_dir(&dir) {
                files.extend(rd.flatten().map(|e| e.path()));
            }
            for f in files.iter().filter(|f| sys.exists(f)) {
                if c.slack.is_some() && *f == slack_cred {
                    continue;
                }
                let shown = env.contract(f);
                let mode = sys.mode(f).ok();
                let uid = sys.owner_uid(f).ok();
                out.push(match (mode, uid, me) {
                    (Some(m), _, _) if !crate::token::mode_ok(m) => Check::fail(
                        format!("secret {shown}"),
                        format!("mode {m:o}"),
                        format!("`chmod 600 {shown}`"),
                    ),
                    (_, Some(u), Some(me)) if u != me => Check::fail(
                        format!("secret {shown}"),
                        "owned by another user".to_string(),
                        format!("`sudo chown $(id -un) {shown}`"),
                    ),
                    _ => Check::ok(format!("secret {shown}"), "mode 600, own"),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_server_credentials_under_its_own_config_root() {
        let d = tempfile::tempdir().unwrap();
        let mut sys = crate::sys::fake::Fake::new(d.path(), crate::Os::Linux);
        sys.env.install.target_paths.config_home = Some("server-settings".into());
        let cfg = Config::new("fixture");
        let server = ServerUser {
            name: "fixture-service".into(),
            home: "/fixture/server".into(),
            console_url: None,
            slack: true,
            client_user: None,
        };
        let dir = Path::new(&server.home).join("server-settings/hgl-ai");
        let checks = || separation_checks(&sys, &cfg, Some(&server), true);
        let private =
            |check: &Check| check.name == "console credential" || check.name.starts_with("Slack ");
        let before: Vec<_> = checks().into_iter().filter(private).collect();
        assert_eq!(before.len(), 4);
        assert!(before.iter().all(|c| c.level == Level::Ok));
        sys.readable
            .borrow_mut()
            .extend([dir.join("hub-users/console.cred"), dir.join(BOT_TOKEN_FILE)]);
        let failed: Vec<_> = checks()
            .into_iter()
            .filter(private)
            .filter(|c| c.level == Level::Fail)
            .collect();
        assert_eq!(failed.len(), 2);
        assert!(
            failed
                .iter()
                .all(|c| c.detail.contains(dir.to_str().unwrap()))
        );
    }
}
