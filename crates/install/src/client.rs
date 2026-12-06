//! `hgl-ai client install|uninstall` (docs/install.md, Clients).

use std::path::PathBuf;

pub mod macos;
pub mod podman;
pub mod single_user;

use hgl_ai_bus::BusError;
use hgl_ai_config::Config;
use hgl_ai_proto::Runtime;

use crate::hub::Hub;
use crate::service::{self, Service, Spec};
use crate::skill::{self, Status};
use crate::sys::System;
use crate::{Result, done, io_at, load_config, other, save_config, token};

#[derive(Debug, Clone)]
pub struct ClientOpts {
    /// `nats://host:port` of the hub.
    pub hub: String,
    /// The hub token as copied to this host; it is copied beside `config.toml`.
    pub token_file: String,
    pub host: String,
    pub work_root: Option<String>,
    /// Run `loginctl enable-linger` (Linux).
    pub linger: bool,
    /// Install the builder service (`--no-builder` clears it).
    pub builder: bool,
    /// A separate OS user runs the builder.
    pub builder_user: Option<String>,
}

/// What `install` could not finish.
#[derive(Debug)]
pub struct ClientOutcome {
    /// Set when the hub did not answer; the configuration and token were kept
    /// and nothing after the check was installed.
    pub hub_error: Option<BusError>,
}

fn check_url(u: &str) -> Result<()> {
    let ok = ["nats://", "tls://", "ws://", "wss://"]
        .iter()
        .any(|s| u.strip_prefix(s).is_some_and(|rest| !rest.is_empty()));
    if ok {
        Ok(())
    } else {
        Err(other(format!(
            "hub URL {u:?}: expected nats://<host>:<port>"
        )))
    }
}

fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// Write or merge `config.toml`, copy the token, check the hub, install the
/// skill into each agent CLI found, and install and start the bridge service.
pub async fn install(sys: &dyn System, hub: &impl Hub, o: &ClientOpts) -> Result<ClientOutcome> {
    configure(sys, hub, o, None).await
}

fn daemon_credential(
    sys: &dyn System,
    file: &str,
    service: Service,
) -> Result<(String, hgl_ai_bus::Credential)> {
    // Read only once: the installer can pass an owner-opened file on stdin.
    let text = if file == "-" {
        use std::io::Read as _;
        let mut text = String::new();
        std::io::stdin()
            .take(16385)
            .read_to_string(&mut text)
            .map_err(|_| other("could not read daemon credential from stdin"))?;
        if text.len() > 16384 {
            return Err(other("daemon credential too large"));
        }
        text
    } else {
        let token_src = absolute(sys.env().expand(file));
        sys.read_to_string(&token_src).map_err(io_at(&token_src))?
    };
    let cred = hgl_ai_bus::parse_credential(&text).ok().flatten();
    let role = if service == Service::Builder {
        "builder"
    } else {
        "seat"
    };
    let cred = cred
        .filter(|c| c.role().is_none_or(|r| r == role))
        .ok_or_else(|| other(format!("the daemon requires a {role}-role credential")))?;
    if let hgl_ai_bus::Credential::Token(t) = &cred {
        token::validate(t)?;
    }
    Ok((text, cred))
}

/// Check the same credential the daemon will install without writing in either home.
pub async fn check_daemon_credential(
    sys: &dyn System,
    o: &ClientOpts,
    service: Service,
) -> Result<()> {
    let (_, cred) = daemon_credential(sys, &o.token_file, service)?;
    hgl_ai_bus::Bus::connect_with(&o.hub, Some(cred)).await?;
    Ok(())
}

/// Validate a Podman builder credential before it replaces the installed copy.
pub async fn check_container_credential(sys: &dyn System, o: &ClientOpts) -> Result<()> {
    let (_, cred) = daemon_credential(sys, &o.token_file, Service::Builder)?;
    if cred.role() != Some("builder") {
        return Err(other("supply the labelled builder-role NKey file"));
    }
    hgl_ai_bus::Bus::connect_with(&o.hub, Some(cred)).await?;
    Ok(())
}

/// Configure the role user's files without installing a login service.
pub async fn configure(
    sys: &dyn System,
    hub: &impl Hub,
    o: &ClientOpts,
    daemon: Option<Service>,
) -> Result<ClientOutcome> {
    if sys.env().os == crate::Os::MacOs && daemon.is_none() {
        macos::install(sys, o, None, None, sys.dry_run())?;
        return Ok(ClientOutcome { hub_error: None });
    }
    check_url(&o.hub)?;
    let _bridge_install = (daemon.is_none())
        .then(|| service::prepare_install(sys, Service::Bridge))
        .transpose()?;
    let _builder_install = (daemon.is_none() && o.builder && o.builder_user.is_none())
        .then(|| service::lock_install(sys, Service::Builder))
        .transpose()?;
    let env = sys.env();
    let existing = load_config(sys, env)?;
    let created = existing.is_none();
    let mut cfg = existing.unwrap_or_else(|| Config::new(o.host.clone()));
    cfg.host = o.host.clone();
    if daemon.is_some() {
        cfg.builder.user.clone_from(&o.builder_user);
    } else if let Some(user) = &o.builder_user {
        cfg.builder.user = Some(user.clone());
    }
    cfg.hub.url = o.hub.clone();
    let token_dst = env.client_token_path();
    cfg.hub.token_file = env.contract(&token_dst);
    if let Some(w) = &o.work_root {
        cfg.paths.work_root = env.contract(&absolute(env.expand(w)));
    }
    cfg.validate()?;

    let cred = if let Some(service) = daemon {
        let (text, cred) = daemon_credential(sys, &o.token_file, service)?;
        sys.write(&token_dst, text.as_bytes(), token::MODE)
            .map_err(io_at(&token_dst))?;
        if service == Service::Builder {
            cfg.builder.credential = Some(cfg.hub.token_file.clone());
        }
        cred
    } else {
        let token_src = absolute(env.expand(&o.token_file));
        let cred = token::read_credential(sys, &token_src)?
            .ok_or_else(|| other(format!("no credential at {}", token_src.display())))?;
        if let Some(r @ ("console" | "builder")) = cred.role() {
            return Err(other(format!(
                "that is a {r} credential; a client takes a seat credential \
             (`hgl-ai server user add <label> --role seat`){}",
                if r == "builder" {
                    ": every seat of the host would write the local build verdicts. A builder's \
                 goes in [builder] credential"
                } else {
                    ""
                }
            )));
        }
        token::copy(sys, &token_src, &token_dst)?;
        cred
    };
    sys.say(&format!(
        "credential: {} ({}, mode 600)",
        cfg.hub.token_file,
        if daemon.is_some() {
            cred.role().unwrap_or("unlabelled credential").to_owned()
        } else {
            cred.describe()
        }
    ));
    if cred.is_token() {
        sys.say(
            "auth: a shared token; any client can publish as the owner. Ask the hub for a              hub user (`hgl-ai server user add <label> --role seat`, docs/install.md)",
        );
    }
    save_config(sys, env, &cfg)?;
    let verb = if created { "created" } else { "updated" };
    sys.say(&format!("config: {} ({verb})", env.config_path.display()));
    let work_root = env.expand(&cfg.paths.work_root);
    sys.mkdir(&work_root).map_err(io_at(&work_root))?;
    sys.say(&format!("work_root: {}", cfg.paths.work_root));

    if sys.dry_run() {
        sys.say(&format!("would check the hub at {}", cfg.hub.url));
    } else if let Err(e) = hub.check(&cfg).await {
        sys.say(&format!("hub: {e}"));
        sys.say(
            "kept the configuration and token; fix the link to the hub, then rerun this command",
        );
        return Ok(ClientOutcome { hub_error: Some(e) });
    } else {
        sys.say(&format!("hub: reachable at {}", cfg.hub.url));
    }

    if daemon == Some(Service::Builder) {
        return Ok(ClientOutcome { hub_error: None });
    }
    for &rt in Runtime::ALL {
        let Some(bin) = skill::discover(sys, rt) else {
            sys.say(&format!(
                "skill: {rt} skipped (no `{rt}` in the bridge service PATH, its native directories, the local bin directory or PATH; install it and rerun)"
            ));
            continue;
        };
        let before = skill::install(sys, rt)?;
        let what = match before {
            Status::Missing => "installed",
            Status::Stale => "updated",
            Status::Current => "current",
        };
        sys.say(&format!(
            "skill: {} ({what}; {rt} at {})",
            env.contract(&skill::skill_path(env, rt)),
            bin.display()
        ));
    }

    if daemon.is_some() {
        return Ok(ClientOutcome { hub_error: None });
    }
    let data_dir = env.expand(&cfg.paths.data_dir);
    service::install(sys, &Spec::hgl_ai(Service::Bridge, sys, &data_dir))?;
    done(sys, "service: bridge started");
    if let Some(user) = &cfg.builder.user {
        sys.say(&format!("builder: install and start the service separately as {user}; remove any old client-user builder service"));
    }
    if o.builder && cfg.builder.user.is_none() {
        install_builder_service(sys, &data_dir)?;
    }
    if let Some(l) = service::linger_line(service::linger(sys, o.linger)?) {
        sys.say(&l);
    }
    if cfg.seats.is_empty() {
        sys.say("next: add this host's seats with `hgl-ai seat add`, then run `hgl-ai doctor`");
    } else {
        sys.say("next: `hgl-ai doctor`");
    }
    Ok(ClientOutcome { hub_error: None })
}

/// `hgl-ai client start`: start the bridge and the builder this user has installed, each
/// as its selected unit only. A unit the selection does not name that already runs is
/// adopted, so a restore script never names a unit file nor starts a second one
/// (hgl-ai#1195).
pub fn start(sys: &dyn System) -> Result<()> {
    let mut started = false;
    for s in [Service::Bridge, Service::Builder] {
        if service::state(sys, s) == service::State::NotInstalled
            && service::slot_mismatch(sys, s).is_none()
        {
            continue;
        }
        service::start(sys, s)?;
        sys.say(&format!("{}: started", s.short()));
        started = true;
    }
    if started {
        Ok(())
    } else {
        Err(other(
            "no bridge or builder service installed; run `hgl-ai client install`",
        ))
    }
}

/// Install the builder's service; on Linux its two units hand over to each other
/// (hgl-ai#1122). An interrupted handover is finished or undone first; while an outgoing
/// builder still drains, say so and leave it be. Called under the builder's install lock.
fn install_builder_service(sys: &dyn System, data_dir: &std::path::Path) -> Result<()> {
    if service::recover_handover(sys, Service::Builder)? {
        sys.say(
            "builder: a handover is in progress; rerun this install, or `hgl-ai builder handover`, once the outgoing builder has finished (`hgl-ai builder list`)",
        );
        return Ok(());
    }
    service::install(sys, &Spec::hgl_ai(Service::Builder, sys, data_dir))?;
    done(sys, "service: builder started");
    Ok(())
}

/// `client install --builder-only` (Linux), as a builder's own account: configure it as
/// a builder (its builder-role credential; no seats, skills or bridge) and install its
/// service, handing over from a running one (hgl-ai#1122).
pub async fn install_builder(
    sys: &dyn System,
    hub: &impl Hub,
    o: &ClientOpts,
) -> Result<ClientOutcome> {
    if sys.env().os != crate::Os::Linux {
        return Err(other("--builder-only installs a Linux builder's service"));
    }
    let _units = service::lock_install(sys, Service::Builder)?;
    let out = configure(sys, hub, o, Some(Service::Builder)).await?;
    if out.hub_error.is_some() {
        return Ok(out);
    }
    let env = sys.env();
    let cfg = load_config(sys, env)?.ok_or_else(|| other("config.toml was not written"))?;
    install_builder_service(sys, &env.expand(&cfg.paths.data_dir))?;
    if let Some(l) = service::linger_line(service::linger(sys, o.linger)?) {
        sys.say(&l);
    }
    Ok(out)
}

/// Remove the bridge service and the skills; keep `config.toml` and the token
/// unless `purge` (and always on the hub host, whose server uses them).
pub fn uninstall(sys: &dyn System, purge: bool) -> Result<()> {
    let env = sys.env();
    if crate::train::installed(sys) {
        crate::train::uninstall(sys, purge)?;
    }
    service::uninstall(sys, Service::Bridge)?;
    sys.say("service: bridge removed");
    service::uninstall(sys, Service::Builder)?;
    sys.say("service: builder removed");
    for rt in Runtime::ALL {
        if skill::remove(sys, *rt)? {
            sys.say(&format!(
                "skill: removed {}",
                env.contract(&skill::skill_dir(env, *rt))
            ));
        }
    }
    let token = env.client_token_path();
    if !purge {
        sys.say(&format!(
            "kept {} and {} (--purge removes them)",
            env.config_path.display(),
            env.contract(&token)
        ));
        return Ok(());
    }
    let hub_host = matches!(load_config(sys, env), Ok(Some(c)) if c.server.is_some());
    if hub_host {
        sys.say("this host runs the hub: kept the configuration and token; run `hgl-ai server uninstall` first");
        return Ok(());
    }
    for p in [&env.config_path, &token] {
        sys.remove_file(p).map_err(io_at(p))?;
    }
    sys.say(&format!(
        "purged {} and {}",
        env.config_path.display(),
        env.contract(&token)
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::hub::fake::FakeHub;
    use crate::sys::fake::{Fake, files};
    use crate::{DryRun, Os, Output};

    fn fake(d: &Path) -> Fake {
        let f = Fake::new(d, Os::Linux);
        for t in ["claude", "codex", "agy"] {
            f.tool(t);
        }
        f.on(
            |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", _) => Output::success("1000\n"),
                ("loginctl", Some("show-user")) => Output::success("no\n"),
                _ => Output::success(""),
            },
        );
        std::fs::write(f.env.home.join("hub.token"), "c0ffee\n").unwrap();
        f
    }

    pub(super) fn opts() -> ClientOpts {
        ClientOpts {
            hub: "nats://hub.example:4222".into(),
            token_file: "~/hub.token".into(),
            host: "build-1".into(),
            work_root: None,
            linger: false,
            builder: true,
            builder_user: None,
        }
    }

    /// hgl-ai#1201: a runtime that is only in a native directory or the local `bin`, not
    /// on `PATH`, still gets the skill; each skill written, kept or skipped is said.
    #[tokio::test]
    async fn skills_follow_runtimes_off_path_and_each_outcome_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let home = f.env.home.clone();
        let claude = f.tool_at("claude", &home.join(".claude/local"));
        let codex = f.tool_at("codex", &home.join(".local/bin"));
        let kimi = f.tool_at("kimi", &home.join(".kimi-code/bin"));
        f.on(
            |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", _) => Output::success("1000\n"),
                ("loginctl", Some("show-user")) => Output::success("no\n"),
                _ => Output::success(""),
            },
        );
        std::fs::write(home.join("hub.token"), "c0ffee\n").unwrap();
        assert!(!f.env.path_var.contains(".local/bin"));
        // Codex's skill is already current and Kimi's is out of date.
        skill::install(&f, Runtime::Codex).unwrap();
        skill::install(&f, Runtime::Kimi).unwrap();
        std::fs::write(skill::skill_path(&f.env, Runtime::Kimi), "old").unwrap();

        install(&f, &FakeHub::up(), &opts()).await.unwrap();

        for rt in [Runtime::Claude, Runtime::Codex, Runtime::Kimi] {
            assert_eq!(skill::status(&f, rt), Status::Current, "{rt}");
        }
        assert_eq!(skill::status(&f, Runtime::Agy), Status::Missing);
        let out = f.output();
        let line = |prefix: &str| out.lines().find(|l| l.starts_with(prefix)).unwrap_or("");
        for (prefix, what, bin) in [
            ("skill: ~/.claude/", "installed", &claude),
            ("skill: ~/.codex/", "current", &codex),
            ("skill: ~/.kimi-code/", "updated", &kimi),
        ] {
            let l = line(prefix);
            assert!(
                l.contains(&format!("({what};")) && l.contains(&bin.display().to_string()),
                "{out}"
            );
        }
        assert!(!line("skill: agy skipped (no `agy` in").is_empty(), "{out}");
        assert!(!out.contains("agent CLIs: none"), "{out}");
    }

    #[tokio::test]
    async fn separate_builder_user_is_recorded_without_installing_local_builder() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let o = ClientOpts {
            builder_user: Some("builder".into()),
            ..opts()
        };
        install(&f, &FakeHub::up(), &o).await.unwrap();
        assert_eq!(
            load_config(&f, &f.env)
                .unwrap()
                .unwrap()
                .builder
                .user
                .as_deref(),
            Some("builder")
        );
        assert!(!service::unit_path(&f.env, Service::Builder).exists());
        assert!(service::unit_path(&f.env, Service::Bridge).exists());
        let checks = crate::doctor::run(&f, &FakeHub::up()).await;
        assert!(!checks.iter().any(|c| c.name == "gh"));
    }

    #[tokio::test]
    async fn daemon_home_accepts_only_its_credential_and_never_starts_a_login_job() {
        for (job, role) in [(Service::Bridge, "seat"), (Service::Builder, "builder")] {
            let d = tempfile::tempdir().unwrap();
            let f = Fake::new(d.path(), Os::MacOs);
            f.tool_at("agy", &f.env.home.join(".local/bin"));
            f.tool("codex");
            let o = ClientOpts {
                work_root: Some("~/custom/work".into()),
                ..opts()
            };
            let source = f.env.expand(&o.token_file);
            let dest = f.env.client_token_path();
            let seed = nkeys::KeyPair::new_user().seed().unwrap();
            for r in ["console", role] {
                f.write(
                    &source,
                    hgl_ai_bus::Credential::render_nkey("test", r, &seed).as_bytes(),
                    0o600,
                )
                .unwrap();
                let result = configure(&f, &FakeHub::up(), &o, Some(job)).await;
                if r == role {
                    assert!(result.unwrap().hub_error.is_none());
                    assert_eq!(f.mode(&dest).unwrap(), 0o600);
                } else {
                    assert!(result.is_err());
                    assert!(!dest.exists());
                }
            }
            assert!(f.runs().is_empty());
            assert!(!f.env.home.join("Library/LaunchAgents").exists());
            assert_eq!(
                skill::skill_path(&f.env, Runtime::Codex).exists(),
                job == Service::Bridge
            );
            assert_eq!(
                skill::skill_path(&f.env, Runtime::Agy).exists(),
                job == Service::Bridge
            );
            assert!(
                f.env.home.join("custom/work").is_dir(),
                "work_root must exist before bootstrap"
            );
            assert!(!f.output().contains(&seed));
            let cfg = load_config(&f, &f.env).unwrap().unwrap();
            assert_eq!(cfg.builder.credential.is_some(), job == Service::Builder);
        }
    }

    #[tokio::test]
    async fn install_end_to_end() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let hub = FakeHub::up();
        let out = install(&f, &hub, &opts()).await.unwrap();
        assert!(out.hub_error.is_none());
        let home = &f.env.home;

        let cfg = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(cfg.host, "build-1");
        assert_eq!(cfg.hub.url, "nats://hub.example:4222");
        assert_eq!(cfg.hub.token_file, "~/.config/hgl-ai/hub.token");
        let tok = home.join(".config/hgl-ai/hub.token");
        assert_eq!(std::fs::read_to_string(&tok).unwrap(), "c0ffee\n");
        assert_eq!(f.mode(&tok).unwrap(), 0o600);
        assert!(home.join("hgl-ai/work").is_dir());
        for p in [".claude/skills", ".codex/skills", ".gemini/config/skills"] {
            assert_eq!(
                std::fs::read_to_string(home.join(p).join("hgl-ai/SKILL.md")).unwrap(),
                skill::SKILL
            );
        }
        let unit = std::fs::read_to_string(home.join(".config/systemd/user/hgl-ai-bridge.service"))
            .unwrap();
        assert!(unit.contains("bridge run"));
        assert!(unit.contains(&format!(
            "Environment=\"HGL_AI_CONFIG={}\"",
            f.env.config_path.display()
        )));
        assert!(unit.contains("Environment=\"PATH="));
        assert_eq!(*hub.calls.borrow(), ["check"]);
        assert!(
            f.runs()
                .contains(&"systemctl --user restart hgl-ai-bridge.service".to_string())
        );
        let builder =
            std::fs::read_to_string(home.join(".config/systemd/user/hgl-ai-builder.service"))
                .unwrap();
        assert!(builder.contains("builder run"));
        let d2 = tempfile::tempdir().unwrap();
        let f2 = fake(d2.path());
        let o = ClientOpts {
            builder: false,
            ..opts()
        };
        install(&f2, &FakeHub::up(), &o).await.unwrap();
        assert!(
            !f2.env
                .home
                .join(".config/systemd/user/hgl-ai-builder.service")
                .exists(),
            "--no-builder"
        );
        let said = f.output();
        assert!(!said.contains("c0ffee"), "the token is never printed");
        assert!(said.contains("lingering: off"));
        assert!(said.contains("seat add"));
    }

    #[tokio::test]
    async fn merges_an_existing_config() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let mut cfg = Config::new("old");
        cfg.limits.memcap_gb = 128;
        cfg.builder.user = Some("builder".into());
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let o = ClientOpts {
            work_root: Some("~/w".into()),
            ..opts()
        };
        install(&f, &FakeHub::up(), &o).await.unwrap();
        let c = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(
            (
                c.host.as_str(),
                c.limits.memcap_gb,
                c.paths.work_root.as_str()
            ),
            ("build-1", 128, "~/w")
        );
        assert!(c.server.is_some(), "the hub's section survives");
        assert_eq!(c.builder.user.as_deref(), Some("builder"));
        assert!(
            !f.env
                .home
                .join(".config/systemd/user/hgl-ai-builder.service")
                .exists()
        );
    }

    #[tokio::test]
    async fn failed_replacement_leaves_the_incumbent_selected_and_allows_client_config_repair() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let hub = FakeHub::up();
        let original = ClientOpts {
            builder: false,
            ..opts()
        };
        install(&f, &hub, &original).await.unwrap();
        let slot = service::unit_path(&f.env, Service::Bridge).with_file_name("hgl-ai-bridge.slot");
        f.on(|cmd| match cmd.line().as_str() {
            "systemctl --user is-active hgl-ai-bridge.service" => Output::success("active"),
            "systemctl --user is-active hgl-ai-bridge-next.service" => Output::success("inactive"),
            "systemctl --user start hgl-ai-bridge-next.service" => {
                Output::failure(1, "replacement failed before readiness")
            }
            _ => Output::success(""),
        });
        f.cmds.borrow_mut().clear();
        assert!(
            install(&f, &hub, &original)
                .await
                .unwrap_err()
                .to_string()
                .contains("failed before readiness")
        );
        assert_eq!(f.read_to_string(&slot).unwrap(), "a\n");
        assert_eq!(service::state(&f, Service::Bridge), service::State::Running);
        assert!(service::start_hint(&f, Service::Bridge).ends_with("hgl-ai-bridge.service"));
        let runs = f.runs();
        assert!(
            runs.iter()
                .any(|c| c.ends_with("disable --now hgl-ai-bridge-next.service"))
        );
        assert!(!runs.iter().any(|c| c.contains("--signal=HUP")));

        // Also recover from an interrupted installer that left a failed unit
        // trying to restart. The next install must save the fixed config before start.
        f.write(&slot, b"start b\n", 0o600).unwrap();
        let config_path = f.env.config_path.clone();
        f.on(move |cmd| match cmd.line().as_str() {
            "systemctl --user is-active hgl-ai-bridge.service" => Output::success("active"),
            "systemctl --user is-active hgl-ai-bridge-next.service" => {
                Output::success("activating")
            }
            "systemctl --user start hgl-ai-bridge-next.service" => {
                assert_eq!(
                    Config::load(&config_path).unwrap().paths.work_root,
                    "~/fixed"
                );
                Output::success("")
            }
            "systemctl --user show --property=Restart --value hgl-ai-bridge.service" => {
                Output::success("no")
            }
            _ => Output::success(""),
        });
        assert_eq!(service::state(&f, Service::Bridge), service::State::Running);
        assert!(service::start_hint(&f, Service::Bridge).ends_with("hgl-ai-bridge.service"));
        install(
            &f,
            &hub,
            &ClientOpts {
                work_root: Some("~/fixed".into()),
                ..original
            },
        )
        .await
        .unwrap();
        assert_eq!(f.read_to_string(&slot).unwrap(), "b\n");
    }

    /// hgl-ai#1195: a restore script started the unselected bridge unit. The install
    /// adopts it and hands over to the other unit: one bridge, on the new slot. `start`
    /// adopts it and starts nothing.
    #[tokio::test]
    async fn install_and_start_from_a_mismatched_slot_leave_exactly_one_bridge() {
        for (builder, stale) in [
            (false, "inactive"),
            (true, "inactive"),
            (false, "deactivating"),
            (true, "deactivating"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let f = fake(d.path());
            let hub = FakeHub::up();
            let s = if builder {
                Service::Builder
            } else {
                Service::Bridge
            };
            let o = ClientOpts { builder, ..opts() };
            let short = s.short();
            install(&f, &hub, &o).await.unwrap();
            let slot = service::unit_path(&f.env, s).with_file_name(format!("hgl-ai-{short}.slot"));
            // Slot a runs, though the selection names b.
            f.write(&slot, b"b\n", 0o600).unwrap();
            let (first, next) = (
                format!("hgl-ai-{short}.service"),
                format!("hgl-ai-{short}-next.service"),
            );
            let running = first.clone();
            let stopping = next.clone();
            f.on(move |cmd| {
                let line = cmd.line();
                Output::success(if line == format!("systemctl --user is-active {running}") {
                    "active"
                } else if line == format!("systemctl --user is-active {stopping}") {
                    stale
                } else if line.contains("is-active") {
                    "inactive"
                } else if line.starts_with("systemctl --user show --property=Restart") {
                    "no"
                } else {
                    ""
                })
            });
            let start_cmds = |f: &Fake| -> Vec<String> {
                f.runs()
                    .into_iter()
                    .filter(|c| c.starts_with("systemctl --user start "))
                    .filter(|c| c.contains(&format!("hgl-ai-{short}")))
                    .collect()
            };

            f.cmds.borrow_mut().clear();
            start(&f).unwrap();
            assert_eq!(f.read_to_string(&slot).unwrap(), "a\n");
            assert_eq!(start_cmds(&f), [format!("systemctl --user start {first}")]);

            f.write(&slot, b"b\n", 0o600).unwrap();
            f.cmds.borrow_mut().clear();
            if stale == "deactivating" {
                // The passed-over slot is still stopping: the install keeps the adopted
                // selection, starts nothing, and says so; retried once it stopped, it
                // hands over.
                let e = install(&f, &hub, &o).await.unwrap_err().to_string();
                assert!(e.contains("still stopping"), "{e}");
                assert_eq!(f.read_to_string(&slot).unwrap(), "a\n");
                assert!(start_cmds(&f).is_empty(), "{:?}", f.runs());
                assert!(!f.runs().iter().any(|c| c.contains("--signal=HUP")));
                let stopped = format!("systemctl --user is-active {next}");
                let running = first.clone();
                f.on(move |cmd| {
                    let line = cmd.line();
                    Output::success(if line == format!("systemctl --user is-active {running}") {
                        "active"
                    } else if line.contains("is-active") || line == stopped {
                        "inactive"
                    } else if line.starts_with("systemctl --user show --property=Restart") {
                        "no"
                    } else {
                        ""
                    })
                });
                f.cmds.borrow_mut().clear();
            }
            install(&f, &hub, &o).await.unwrap();
            assert!(!f.output().contains("handover is in progress"));
            assert_eq!(f.read_to_string(&slot).unwrap(), "b\n");
            assert_eq!(start_cmds(&f), [format!("systemctl --user start {next}")]);
            assert!(f.runs().contains(&format!(
                "systemctl --user kill --kill-whom=main --signal=HUP {first}"
            )));
        }
    }

    /// hgl-ai#1195: a dry run re-reads no selection it did not persist: `start` names the
    /// adopted unit, and `install` says nothing about a handover in progress.
    #[tokio::test]
    async fn a_dry_run_from_a_mismatched_slot_uses_the_adopted_selection() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let hub = FakeHub::up();
        install(&f, &hub, &opts()).await.unwrap();
        for short in ["bridge", "builder"] {
            let slot = service::unit_path(&f.env, Service::Bridge)
                .with_file_name(format!("hgl-ai-{short}.slot"));
            f.write(&slot, b"b\n", 0o600).unwrap();
        }
        f.on(|cmd| {
            let line = cmd.line();
            Output::success(
                if line.ends_with("-next.service") && line.contains("is-active") {
                    "inactive"
                } else if line.contains("is-active") {
                    "active"
                } else {
                    ""
                },
            )
        });
        let before = files(d.path());
        f.cmds.borrow_mut().clear();
        start(&DryRun::new(&f)).unwrap();
        let out = f.output();
        for short in ["bridge", "builder"] {
            assert!(
                out.contains(&format!(
                    "would run: systemctl --user start hgl-ai-{short}.service"
                )),
                "{out}"
            );
            assert!(
                !out.contains(&format!("start hgl-ai-{short}-next.service")),
                "{out}"
            );
        }
        install(&DryRun::new(&f), &hub, &opts()).await.unwrap();
        assert!(
            !f.output().contains("handover is in progress"),
            "{}",
            f.output()
        );
        assert!(
            f.runs().iter().all(|c| !c.contains(" start ")),
            "{:?}",
            f.runs()
        );
        assert_eq!(files(d.path()), before, "a dry run writes nothing");
    }

    #[tokio::test]
    async fn unreachable_hub_keeps_files_and_stops() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let out = install(&f, &FakeHub::down(), &opts()).await.unwrap();
        assert!(matches!(out.hub_error, Some(BusError::Unreachable { .. })));
        assert!(f.env.config_path.exists());
        assert!(f.env.home.join(".config/hgl-ai/hub.token").exists());
        assert!(!f.env.home.join(".claude/skills").exists());
        assert!(f.runs().is_empty(), "no service without a hub");
        assert!(f.output().contains("kept the configuration and token"));
    }

    #[tokio::test]
    async fn dry_run_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let before = files(d.path());
        let hub = FakeHub::up();
        install(&DryRun::new(&f), &hub, &opts()).await.unwrap();
        assert_eq!(files(d.path()), before);
        assert!(f.runs().is_empty() && hub.calls.borrow().is_empty());
        let out = f.output();
        assert!(out.contains("would write") && out.contains(".claude/skills/hgl-ai/SKILL.md"));
        assert!(out.contains("would run: systemctl --user enable hgl-ai-bridge.service"));
    }

    #[tokio::test]
    async fn rejects_bad_input() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        let hub = FakeHub::up();
        assert!(
            install(
                &f,
                &hub,
                &ClientOpts {
                    hub: "hub:4222".into(),
                    ..opts()
                }
            )
            .await
            .is_err()
        );
        assert!(
            install(
                &f,
                &hub,
                &ClientOpts {
                    host: "Build 1".into(),
                    ..opts()
                }
            )
            .await
            .is_err()
        );
        assert!(
            install(
                &f,
                &hub,
                &ClientOpts {
                    token_file: "~/none".into(),
                    ..opts()
                }
            )
            .await
            .is_err()
        );
        // The console's and a builder's credentials are no host's (hgl-ai#6).
        for role in ["console", "builder"] {
            let seed = nkeys::KeyPair::new_user().seed().unwrap();
            std::fs::write(
                f.env.home.join(format!("{role}.cred")),
                hgl_ai_bus::Credential::render_nkey("x", role, &seed),
            )
            .unwrap();
            let e = install(
                &f,
                &hub,
                &ClientOpts {
                    token_file: format!("~/{role}.cred"),
                    ..opts()
                },
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(e.contains(&format!("a {role} credential")), "{e}");
        }
        assert!(!f.env.config_path.exists());
    }

    #[tokio::test]
    async fn uninstall_keeps_config_unless_purged() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path());
        install(&f, &FakeHub::up(), &opts()).await.unwrap();
        uninstall(&f, false).unwrap();
        let home = &f.env.home;
        assert!(
            !home
                .join(".config/systemd/user/hgl-ai-bridge.service")
                .exists()
        );
        assert!(!home.join(".claude/skills/hgl-ai").exists());
        assert!(f.env.config_path.exists());
        uninstall(&f, true).unwrap();
        assert!(!f.env.config_path.exists());
        assert!(!home.join(".config/hgl-ai/hub.token").exists());
    }
}
