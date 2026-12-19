//! `hgl-ai server install|start|stop|status|uninstall` (docs/install.md, Hub).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hgl_ai_config::{Config, HubAuth};

use crate::hub::Hub;
use crate::nats::{self, NatsSource};
use crate::service::{self, Service, Spec, State};
use crate::sys::System;
use crate::token::{self, TokenAction};
use crate::users::{self, Registry, Role};
use crate::{Error, HUB_WAIT_SECS, Result, done, io_at, load_config, other, save_config};

mod rotation;

/// The default host label of a fresh hub configuration.
pub const DEFAULT_HOST: &str = "hub";

#[derive(Debug, Clone)]
pub struct ServerOpts {
    /// Host label for a new configuration (default `hub`).
    pub host: Option<String>,
    pub listen: Option<String>,
    pub port: Option<u16>,
    pub store: Option<String>,
    pub rotate_token: bool,
    /// Give each client its own hub user (a new hub always does; an older token hub
    /// moves to users with this).
    pub users: bool,
    /// Also install the coordinator service (`hgl-ai gh coord run`).
    pub coord: bool,
    /// Also install the console service (`hgl-ai console run`) when `[console]` is set.
    pub console: bool,
    /// Provision the Slack adapter's hub user for a system install.
    pub slack: bool,
    /// Write `[console]` with this origin (`https://<stable name>`).
    pub console_url: Option<String>,
    pub console_listen: Option<String>,
    pub websocket_path: Option<String>,
    pub websocket_port: Option<u16>,
    /// GitHub logins and Apple emails added to `[console] users`.
    pub console_users: Vec<String>,
    /// Run `loginctl enable-linger` (Linux).
    pub linger: bool,
    /// Install, start and provision the services; `false` writes the configuration,
    /// credentials and `nats.conf` only (the server-user step of a system install).
    pub services: bool,
    /// Install `nats-server` with Homebrew when it is not on `PATH`.
    pub brew: bool,
    /// Where the services are installed (recorded in `[server] units`).
    pub units: hgl_ai_config::Units,
    /// `[github] token_file` for the coordinator's own GitHub token.
    pub github_token_file: Option<String>,
    /// The `nats-server` a system install chose for the hub unit; its server-user
    /// step uses it (downloading the pinned release when it names `<data_dir>/bin`).
    pub nats_server: Option<PathBuf>,
    /// Where the pinned `nats-server` release is downloaded from.
    pub artifact_lock: Option<String>,
    /// A system install's handoff id: the server step marks the registry with it, and
    /// only `server user apply` with the same id ends the handoff (hgl-ai#1624).
    pub handoff: Option<String>,
    /// The handoff ID of an interrupted system install this one replaces.
    pub take_over_handoff: Option<String>,
    /// How long to wait for the fresh hub to answer.
    pub wait: Duration,
}

impl Default for ServerOpts {
    fn default() -> Self {
        ServerOpts {
            host: None,
            listen: None,
            port: None,
            store: None,
            rotate_token: false,
            users: false,
            coord: true,
            console: true,
            slack: false,
            console_url: None,
            console_listen: None,
            websocket_path: None,
            websocket_port: None,
            console_users: Vec::new(),
            linger: false,
            services: true,
            brew: true,
            units: hgl_ai_config::Units::User,
            github_token_file: None,
            nats_server: None,
            artifact_lock: None,
            handoff: None,
            take_over_handoff: None,
            wait: Duration::from_secs(HUB_WAIT_SECS),
        }
    }
}

fn unspecified(addr: &str) -> bool {
    addr.is_empty()
        || addr
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified())
}

fn url_host(addr: &str) -> String {
    let a = addr.trim_start_matches('[').trim_end_matches(']');
    if a.contains(':') {
        format!("[{a}]")
    } else {
        a.to_string()
    }
}

/// The address a client on this host dials.
pub fn connect_host(listen: &str) -> String {
    if unspecified(listen) {
        if listen.contains(':') {
            std::net::Ipv6Addr::LOCALHOST.to_string()
        } else {
            std::net::Ipv4Addr::LOCALHOST.to_string()
        }
    } else {
        listen.trim_start_matches('[').trim_end_matches(']').into()
    }
}

/// `nats://<host>:<port>` for clients on this host.
pub fn local_url(listen: &str, port: u16) -> String {
    format!("nats://{}:{port}", url_host(&connect_host(listen)))
}

fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

fn wait_port(sys: &dyn System, host: &str, port: u16, wait: Duration) -> bool {
    let start = Instant::now();
    loop {
        if sys.port_open(host, port) {
            return true;
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(unix)]
async fn shutdown_requested() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Run NATS under the hub service, provisioning it as the configured admin on every start.
/// Startup retries until `wait`; failure stops NATS so the service manager can retry.
pub async fn run_hub(
    hub: &impl Hub,
    cfg: &Config,
    sys: &dyn System,
    nats_server: &Path,
    nats_conf: &Path,
    wait: Duration,
) -> Result<()> {
    let mut nats = tokio::process::Command::new(nats_server)
        .arg("-c")
        .arg(nats_conf)
        .kill_on_drop(true)
        .spawn()
        .map_err(io_at(nats_server))?;
    let provisioning = provision_locked(hub, cfg, sys, wait);
    let startup = tokio::select! {
        status = nats.wait() => {
            let status = status.map_err(|e| other(format!("waiting for nats-server: {e}")))?;
            Err(other(format!("nats-server exited before provisioning: {status}")))
        }
        result = provisioning => result,
    };
    if let Err(e) = startup {
        let _ = nats.kill().await;
        let _ = nats.wait().await;
        return Err(e);
    }

    let status = tokio::select! {
        status = nats.wait() => status.map_err(|e| other(format!("waiting for nats-server: {e}")))?,
        _ = shutdown_requested() => {
            #[cfg(unix)]
            if let Some(pid) = nats.id() {
                // SAFETY: `pid` is the live NATS child spawned above; SIGTERM asks it to stop.
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
            if tokio::time::timeout(Duration::from_secs(5), nats.wait()).await.is_err() {
                let _ = nats.kill().await;
            }
            let _ = nats.wait().await;
            return Ok(());
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(other(format!("nats-server exited: {status}")))
    }
}

/// Provision as the admin under the registry lock, retrying until `wait` (hgl-ai#1624).
/// nats-server already runs, so a writer that restarted this hub confirms its change
/// first; a writer that would remove the admin's credential waits for the provisioning.
async fn provision_locked(
    hub: &impl Hub,
    cfg: &Config,
    sys: &dyn System,
    wait: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + wait;
    let data_dir = sys.env().expand(&cfg.paths.data_dir);
    sys.mkdir(&data_dir).map_err(io_at(&data_dir))?;
    let lock = data_dir.join(REGISTRY_LOCK);
    let _registry = loop {
        match sys.lock_exclusive(&lock) {
            Ok(guard) => break guard,
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                return Err(io_at(&lock)(e));
            }
            Err(_) if tokio::time::Instant::now() >= deadline => {
                return Err(other(format!(
                    "another hub-user change held {} through the hub's start; nothing \
                     was provisioned",
                    sys.env().contract(&lock)
                )));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    loop {
        match hub.provision(cfg, sys).await {
            Ok(()) => return Ok(()),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(Error::Bus(e)),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Install `nats-server`, its configuration, the clients' credentials and the hub
/// service; start it, provision the stream and buckets, install the coordinator and
/// console services, and print the client command.
pub async fn install(sys: &dyn System, hub: &impl Hub, o: &ServerOpts) -> Result<Config> {
    let env = sys.env();
    // Every mode: a token hub moving to users is a registry writer too (hgl-ai#1624).
    let (_install, registry, existing) = locked_install(sys)?;
    let created = existing.is_none();
    let mut cfg =
        existing.unwrap_or_else(|| env.new_config(o.host.as_deref().unwrap_or(DEFAULT_HOST)));
    if let Some(h) = &o.host {
        cfg.host = h.clone();
    }
    let fresh_server = cfg.server.is_none();
    let mut srv = cfg.server.clone().unwrap_or_else(|| hgl_ai_config::Server {
        store_dir: env.contract(&env.expand(&cfg.paths.data_dir).join("nats")),
        ..Default::default()
    });
    if let Some(path) = &o.artifact_lock {
        srv.artifact_lock = Some(env.contract(&absolute(env.expand(path))));
    }
    let path = srv
        .artifact_lock
        .as_deref()
        .map(|p| env.config_dir().join(env.expand(p)));
    let artifacts = nats::Artifacts::load(sys, path.as_deref())?;
    if fresh_server || o.artifact_lock.is_some() {
        srv.nats_version = artifacts.version().to_owned();
    }
    if let Some(l) = &o.listen {
        srv.listen = l.clone();
    }
    if let Some(p) = o.port {
        srv.port = p;
    }
    if let Some(s) = &o.store {
        srv.store_dir = env.contract(&absolute(env.expand(s)));
    }
    if o.users {
        srv.auth = HubAuth::Users;
    }
    srv.units = o.units;
    if let Some(t) = &o.github_token_file {
        cfg.github.token_file = Some(t.clone());
    }
    cfg.hub.url = local_url(&srv.listen, srv.port);
    if o.console_url.is_some() || o.console_listen.is_some() || o.websocket_path.is_some() {
        let mut c = cfg.console.clone().unwrap_or_default();
        if let Some(url) = &o.console_url {
            c.url = url.clone();
        } else if cfg.console.is_none() {
            return Err(other("a new console needs --console-url"));
        }
        if let Some(path) = &o.websocket_path {
            c.websocket_path = path.clone();
        }
        if let Some(l) = &o.console_listen {
            c.listen = l.clone();
        }
        // `EMAIL=HANDLE` (OWN-10), or a bare `EMAIL` (no handle yet; doctor warns).
        for u in &o.console_users {
            let (email, handle) = match u.split_once('=') {
                Some((e, h)) => (e.trim().to_string(), Some(h.trim().to_string())),
                None => (u.trim().to_string(), None),
            };
            let entry = hgl_ai_config::User::Person(hgl_ai_config::Person {
                email,
                handle,
                github: None,
                apple: None,
                google: None,
            });
            if !c.users.contains(&entry) {
                c.users.push(entry);
            }
        }
        cfg.console = Some(c);
    }
    // The console's page reads the telemetry through the hub's WebSocket listener.
    if let Some(port) = o.websocket_port {
        srv.websocket_port = Some(port);
    }
    if cfg.console.is_some() && srv.auth == HubAuth::Users {
        srv.websocket_port
            .get_or_insert(hgl_ai_config::network::DEFAULTS.server.websocket_port);
    }
    cfg.server = Some(srv.clone());
    if o.slack {
        if srv.units != hgl_ai_config::Units::System || o.services || srv.auth != HubAuth::Users {
            return Err(other(
                "Slack requires a dedicated server user with system services and an NKey hub. Run server install --slack --users without --same-user",
            ));
        }
        if !o.console || cfg.console.is_none() || cfg.slack.is_none() {
            return Err(other(
                "Slack needs the console and [slack] in the server user's configuration",
            ));
        }
    }
    cfg.validate()?;

    let data_dir = env.expand(&cfg.paths.data_dir);
    let store = env.expand(&srv.store_dir);
    let token_path = env.expand(&cfg.hub.token_file);
    // An active handoff, even under this install's own ID (a saved script run twice), is
    // another install's: replacing its mark would let a user change land before that
    // install provisions (hgl-ai#1624). Checked under the locks before anything is
    // installed, nats-server included.
    let mut reg = Registry::load(sys, &data_dir)?;
    rotation::require_finished(&reg)?;
    if let Some(active) = reg.installing.as_deref()
        && o.take_over_handoff.as_deref() != Some(active)
    {
        return Err(other(format!(
            "a system install of this hub is still handing over (handoff {active}); \
             nothing changed. Let it finish, or, if it stopped, rerun the install with \
             `--take-over-handoff {active}`"
        )));
    }

    let (nats_bin, src) = match &o.nats_server {
        Some(p) => nats::ensure_chosen(sys, &data_dir, &srv.nats_version, &artifacts, p)?,
        None if o.units == hgl_ai_config::Units::System && !o.services => nats::ensure_chosen(
            sys,
            &data_dir,
            &srv.nats_version,
            &artifacts,
            &nats::release_path(&data_dir),
        )?,
        None => nats::ensure_server_with(sys, &data_dir, &srv.nats_version, &artifacts, o.brew)?,
    };
    let how = match src {
        NatsSource::Path => "on PATH".to_string(),
        NatsSource::Brew => "Homebrew".to_string(),
        NatsSource::Release(url, sha256) => {
            format!("release {} from {url}, SHA-256 {sha256}", srv.nats_version)
        }
    };
    sys.say(&format!("nats-server: {} ({how})", nats_bin.display()));

    let shown = env.contract(&token_path);
    let conf = data_dir.join("nats.conf");
    // The credentials the hub's own services use, and whether this host's client
    // credential changed (its bridge then restarts).
    let mut creds = ServiceCreds::default();
    let text = match srv.auth {
        HubAuth::Token => {
            let (tok, action) = token::ensure(sys, &token_path, o.rotate_token)?;
            match action {
                TokenAction::Kept => sys.say(&format!("token: {shown} (kept)")),
                TokenAction::Created => sys.say(&format!("token: {shown} (new, mode 600)")),
                TokenAction::Rotated => sys.say(&format!(
                    "token: {shown} (rotated; every client needs the new file and a rerun of `hgl-ai client install`)"
                )),
            }
            sys.say(
                "auth: single shared token; any client can publish as the owner. \
                 `hgl-ai server install --users` gives each client its own hub user (docs/install.md)",
            );
            Ok(nats::render_conf(
                &srv.listen,
                srv.port,
                &store,
                &nats::Auth::Token(&tok),
            ))
        }
        HubAuth::Users => {
            let cdir = env.config_dir();
            let admin = format!("{}-admin", cfg.host);
            creds.admin = Some(ensure_user(
                sys,
                &mut reg,
                &admin,
                Role::Admin,
                &users::cred_path(&cdir, &admin),
            )?);
            // This host's own client: its seat credential in `hub.token_file`.
            creds.client_changed =
                ensure_user_at(sys, &mut reg, &cfg.host, Role::Seat, &token_path)?;
            if creds.client_changed {
                sys.say(&format!(
                    "credential: {shown} (hub user {}, seat)",
                    cfg.host
                ));
            }
            if o.coord {
                let n = format!("{}-coord", cfg.host);
                creds.coord = Some(ensure_user(
                    sys,
                    &mut reg,
                    &n,
                    Role::Coord,
                    &users::cred_path(&cdir, &n),
                )?);
            }
            if o.console {
                creds.console = Some(ensure_user(
                    sys,
                    &mut reg,
                    CONSOLE_USER,
                    Role::Console,
                    &users::cred_path(&cdir, CONSOLE_USER),
                )?);
                // Read-only by subject, for the console's page (docs/owner.md §3; replies:
                // hgl-ai#141).
                let viewer = users::cred_path(&cdir, VIEWER_USER);
                ensure_user(sys, &mut reg, VIEWER_USER, Role::Viewer, &viewer)?;
                if let Some(c) = cfg.console.as_mut() {
                    c.viewer_credential = Some(env.contract(&viewer));
                }
            }
            if o.slack {
                ensure_user(
                    sys,
                    &mut reg,
                    SLACK_USER,
                    Role::Slack,
                    &users::cred_path(&cdir, SLACK_USER),
                )?;
            }
            creds.scheduler = Some(ensure_user(
                sys,
                &mut reg,
                SCHEDULER_USER,
                Role::Scheduler,
                &users::cred_path(&cdir, SCHEDULER_USER),
            )?);
            // The server step of a system install: root starts the hub, `init` provisions
            // it, and `server user apply` ends the handoff; user changes wait till then.
            reg.installing = o.handoff.clone().filter(|_| !o.services);
            reg.save(sys, &data_dir)?;
            sys.say(&format!(
                "auth: {} hub users ({})",
                reg.users.len(),
                env.contract(&users::registry_path(&data_dir))
            ));
            for r in &reg.revoking {
                sys.say(&format!(
                    "hub user {}: the removal of key {} is not confirmed yet; \
                     `hgl-ai server user apply` finishes it once the hub runs",
                    r.name,
                    users::fingerprint(&r.nkey)
                ));
            }
            user_layout(sys, &conf, &reg).map(|auth| {
                nats::render_conf_ws(
                    &srv.listen,
                    srv.port,
                    &store,
                    &auth,
                    nats::websocket_of(&cfg).as_ref(),
                )
            })
        }
    };

    // The configuration first: a stop between the two writes leaves it naming the
    // auth mode of the registry, and the next writer publishes from it (hgl-ai#1623).
    save_config(sys, env, &cfg)?;
    let verb = if created { "created" } else { "updated" };
    sys.say(&format!("config: {} ({verb})", env.config_path.display()));
    // A layout read failure belongs to the nats.conf step too.
    let text = text?;
    sys.mkdir(&store).map_err(io_at(&store))?;
    sys.write(&conf, text.as_bytes(), token::MODE)
        .map_err(io_at(&conf))?;
    sys.say(&format!("nats.conf: {}", env.contract(&conf)));
    if o.console
        && let Some(console) = &cfg.console
        && let Some(ws) = nats::websocket_of(&cfg)
    {
        sys.say(&proxy_steps(console, ws.port)?);
    }
    if !o.services {
        // The server user's step of a system install: its services are system units,
        // logging to the journal or a directory root owns (hgl-ai#63), never here.
        return Ok(cfg);
    }

    service::install(
        sys,
        &Spec::hub(
            &nats_bin,
            &env.service_exe(sys),
            &conf,
            &data_dir,
            &env.config_path,
        )
        .with_credential(creds.admin.as_deref()),
    )?;
    done(
        sys,
        &format!("service: {} started", service_name(sys, Service::Hub)),
    );

    let host = connect_host(&srv.listen);
    if sys.dry_run() {
        sys.say(&format!(
            "would wait for {host}:{} and provision the stream and buckets",
            srv.port
        ));
    } else {
        if !wait_port(sys, &host, srv.port, o.wait) {
            return Err(other(format!(
                "the hub did not answer on {host}:{} within {} s; see {}",
                srv.port,
                o.wait.as_secs(),
                service::log_path(&data_dir, Service::Hub).display()
            )));
        }
        sys.say(&format!("hub: answering on {host}:{}", srv.port));
        let mut admin_cfg = cfg.clone();
        if let Some(a) = &creds.admin {
            admin_cfg.hub.token_file = a.display().to_string();
        }
        hub.provision(&admin_cfg, sys).await.map_err(Error::Bus)?;
        sys.say("hub: stream and buckets provisioned");
    }
    // The hub serves the file and is provisioned: the other writers' turn, and the hub's
    // own provisioning at its next start (`run_hub`) needs the lock too. The install
    // lock stays to the last unit change: an uninstall waits for it.
    drop(registry);

    if o.coord {
        let spec =
            Spec::hgl_ai(Service::Coord, sys, &data_dir).with_credential(creds.coord.as_deref());
        service::install(sys, &spec)?;
        done(
            sys,
            &format!("service: {} started", service_name(sys, Service::Coord)),
        );
    }
    {
        let spec = Spec::hgl_ai(Service::Scheduler, sys, &data_dir)
            .with_credential(creds.scheduler.as_deref());
        service::install(sys, &spec)?;
        done(
            sys,
            &format!("service: {} started", service_name(sys, Service::Scheduler)),
        );
    }
    if o.console {
        if cfg.console.is_some() {
            let spec = Spec::hgl_ai(Service::Console, sys, &data_dir)
                .with_credential(creds.console.as_deref());
            service::install(sys, &spec)?;
            done(
                sys,
                &format!("service: {} started", service_name(sys, Service::Console)),
            );
        } else {
            sys.say(
                "console: not installed: no [console] in the configuration; rerun with \
                 --console-url https://<stable name> --console-user \"<email>=<handle>\" (docs/install.md)",
            );
        }
    }
    if creds.client_changed && sys.exists(&service::unit_path(sys, Service::Bridge)) {
        service::restart(sys, Service::Bridge)?;
        done(sys, "service: bridge restarted with the new credential");
    }
    if let Some(l) = service::linger_line(service::linger(sys, o.linger)?) {
        sys.say(&l);
    }

    sys.say("");
    sys.say("Next, on this host:");
    sys.say(&format!(
        "  hgl-ai client install --hub {} --token-file {shown} --host {}{}",
        crate::sys::shell_quote(&cfg.hub.url),
        cfg.host,
        if env.os == crate::Os::MacOs {
            " --no-builder --print-root-steps"
        } else {
            ""
        }
    ));
    let remote = if unspecified(&srv.listen) {
        "<hub-address>".to_string()
    } else {
        url_host(&srv.listen)
    };
    let remote_url = crate::sys::shell_quote(&format!("nats://{remote}:{}", srv.port));
    match srv.auth {
        HubAuth::Token => {
            sys.say(&format!(
                "On each other host, after copying {shown} there (same path, mode 600) by hand or a secret manager:"
            ));
            sys.say(&format!(
                "  hgl-ai client install --hub {remote_url} --token-file {shown} --host <label>"
            ));
        }
        HubAuth::Users => {
            sys.say(
                "For each other host, here: `hgl-ai server user add <label> --role seat`; copy the",
            );
            sys.say("credential it names to that host (mode 600) by hand or a secret manager, then there:");
            sys.say(&format!(
                "  hgl-ai client install --hub {remote_url} --token-file <credential> --host <label>"
            ));
        }
    }
    if unspecified(&srv.listen) {
        sys.say("  (the hub listens on every address; use the one other hosts reach, such as a tailnet address)");
    } else if host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
        || host.eq_ignore_ascii_case("localhost")
    {
        sys.say("  (the hub listens on loopback only: other hosts need an SSH forward, or reinstall with --listen <tailnet address>)");
    }
    Ok(cfg)
}

/// Print the routes after resolving the server account's actual configuration.
pub(crate) fn proxy_steps(console: &hgl_ai_config::Console, websocket_port: u16) -> Result<String> {
    let origin = console.public_origin().map_err(other)?;
    let https = origin
        .port_or_known_default()
        .expect("validated HTTPS origin");
    let route = &console.websocket_path;
    let mut steps = format!(
        "console: its page reads the hub at {}{route}; run once (not run here):",
        origin.origin().ascii_serialization()
    );
    if console.tls_cert.is_none() {
        steps.push_str(&format!(
            "\n  tailscale serve --bg --https={https} {}",
            crate::sys::shell_quote(&format!("http://{}", console.listen_addr().map_err(other)?))
        ));
    }
    steps.push_str(&format!(
        "\n  tailscale serve --bg --https={https} --set-path {route} http://{}",
        nats::loopback(websocket_port)
    ));
    Ok(steps)
}

/// The hub user name of the console.
pub const CONSOLE_USER: &str = "console";
/// The hub user name the console's page reads the telemetry as.
pub const VIEWER_USER: &str = "viewer";
pub const SLACK_USER: &str = "slack";
/// The hub user name of the scheduler service (hgl-ai#1018).
pub const SCHEDULER_USER: &str = "scheduler";

#[derive(Default)]
struct ServiceCreds {
    admin: Option<PathBuf>,
    coord: Option<PathBuf>,
    console: Option<PathBuf>,
    scheduler: Option<PathBuf>,
    client_changed: bool,
}

/// The NKey public key of a credential file, if it holds a hub user.
fn cred_key(sys: &dyn System, path: &Path) -> Option<String> {
    match token::read_credential(sys, path).ok()?? {
        hgl_ai_bus::Credential::Nkey { seed, .. } => nkeys::KeyPair::from_seed(&seed)
            .ok()
            .map(|k| k.public_key()),
        hgl_ai_bus::Credential::Token(_) => None,
    }
}

/// Keep `name` when the registry and the credential at `path` agree, else issue a key and
/// write the credential there. Returns whether it wrote one.
fn ensure_user_at(
    sys: &dyn System,
    reg: &mut Registry,
    name: &str,
    role: Role,
    path: &Path,
) -> Result<bool> {
    let current = reg
        .get(name)
        .filter(|u| u.role == role)
        .map(|u| u.nkey.clone());
    if current.is_some() && current == cred_key(sys, path) {
        return Ok(false);
    }
    let text = reg.issue(name, role, true)?;
    users::write_cred(sys, path, &text)?;
    Ok(true)
}

fn ensure_user(
    sys: &dyn System,
    reg: &mut Registry,
    name: &str,
    role: Role,
    path: &Path,
) -> Result<PathBuf> {
    if ensure_user_at(sys, reg, name, role, path)? {
        sys.say(&format!(
            "credential: {} (hub user {name}, {role})",
            sys.env().contract(path)
        ));
    }
    Ok(path.to_path_buf())
}

/// What `server user add` did.
#[derive(Debug)]
pub struct UserAdded {
    /// The credential written, unless the user was added by its public key.
    pub cred: Option<PathBuf>,
    /// The hub was reloaded (or restarted) with the new users.
    pub hub_restarted: bool,
}

/// The registry lock, and the configuration read under it: what a writer acts on is
/// what the last writer left, even when that one moved the hub to users or uninstalled it.
fn locked_hub_config(sys: &dyn System) -> Result<(Guard, Config, hgl_ai_config::Server)> {
    let (guard, cfg) = locked_config(sys)?;
    let cfg =
        cfg.ok_or_else(|| other("no configuration; run `hgl-ai server install` on the hub host"))?;
    let srv = cfg
        .server
        .clone()
        .ok_or_else(|| other("this host runs no hub; run this on the hub host"))?;
    Ok((guard, cfg, srv))
}

/// `<data_dir>/hub-users.lock`: one writer of the registry at a time, from its load
/// through the hub serving the result (hgl-ai#1624).
const REGISTRY_LOCK: &str = "hub-users.lock";
/// How long a registry change waits for another to finish: a reload with its probe, or
/// a restart.
const REGISTRY_WAIT: Duration = Duration::from_secs(300);
const REGISTRY_POLL: Duration = Duration::from_secs(1);

type Guard = Box<dyn std::any::Any>;

fn data_dir_of(sys: &dyn System, cfg: Option<&Config>) -> PathBuf {
    let env = sys.env();
    cfg.map_or_else(
        || env.account_paths.data_dir(&env.home),
        |c| env.expand(&c.paths.data_dir),
    )
}

/// The registry lock of the configured data directory, and the configuration read once
/// it is held (read again if it moved the directory meanwhile).
fn locked_config(sys: &dyn System) -> Result<(Guard, Option<Config>)> {
    let env = sys.env();
    let mut dir = data_dir_of(sys, load_config(sys, env)?.as_ref());
    for _ in 0..3 {
        let guard = lock_registry(sys, &dir)?;
        let cfg = load_config(sys, env)?;
        let now = data_dir_of(sys, cfg.as_ref());
        if now == dir {
            return Ok((guard, cfg));
        }
        dir = now;
    }
    Err(other(
        "the configured data directory keeps changing; rerun once installs finish",
    ))
}

/// Wait for and hold the registry lock until the guard drops.
fn lock_registry(sys: &dyn System, data_dir: &Path) -> Result<Guard> {
    lock_in(sys, data_dir, REGISTRY_LOCK, "hub-user change")
}

/// `<data_dir>/hub-install.lock`: `server install` and `server uninstall` exclude each
/// other to their last unit change; taken before the registry lock, which an install
/// lets go once the hub is provisioned.
const INSTALL_LOCK: &str = "hub-install.lock";

/// The install lock and the registry lock, and the configuration read under both.
fn locked_install(sys: &dyn System) -> Result<(Guard, Guard, Option<Config>)> {
    let env = sys.env();
    let mut dir = data_dir_of(sys, load_config(sys, env)?.as_ref());
    for _ in 0..3 {
        let install = lock_in(sys, &dir, INSTALL_LOCK, "hub install or uninstall")?;
        let (registry, cfg) = locked_config(sys)?;
        let now = data_dir_of(sys, cfg.as_ref());
        if now == dir {
            return Ok((install, registry, cfg));
        }
        dir = now;
    }
    Err(other(
        "the configured data directory keeps changing; rerun once installs finish",
    ))
}

/// Wait for and hold `<data_dir>/<name>` until the guard drops.
fn lock_in(sys: &dyn System, data_dir: &Path, name: &str, what: &str) -> Result<Guard> {
    sys.mkdir(data_dir).map_err(io_at(data_dir))?;
    let p = data_dir.join(name);
    let mut waited = Duration::ZERO;
    loop {
        match sys.lock_exclusive(&p) {
            Ok(guard) => return Ok(guard),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(io_at(&p)(e)),
        }
        let shown = sys.env().contract(&p);
        if waited >= REGISTRY_WAIT {
            return Err(other(format!(
                "another {what} still holds {shown} after {} s: nothing changed; \
                 rerun once it finishes",
                REGISTRY_WAIT.as_secs()
            )));
        }
        if waited.is_zero() {
            sys.say(&format!("waiting for another {what} ({shown})"));
        }
        sys.sleep(REGISTRY_POLL);
        waited += REGISTRY_POLL;
    }
}

/// What a user change acts on, under the registry lock: the configuration and the
/// registry. A system install's handoff (`installing`) is waited out like the lock.
fn locked_for_change(
    sys: &dyn System,
) -> Result<(Guard, Config, hgl_ai_config::Server, PathBuf, Registry)> {
    let mut waited = Duration::ZERO;
    loop {
        let (guard, cfg, srv) = locked_hub_config(sys)?;
        let data_dir = sys.env().expand(&cfg.paths.data_dir);
        let reg = load_registry(sys, &data_dir, &srv)?;
        rotation::require_finished(&reg)?;
        if reg.installing.is_none() {
            return Ok((guard, cfg, srv, data_dir, reg));
        }
        drop(guard);
        if waited >= REGISTRY_WAIT {
            return Err(other(format!(
                "the system install of this hub (handoff {}) has not finished after {} s: \
                 nothing changed. If it stopped, rerun the install with \
                 `--take-over-handoff {0}`, then this",
                reg.installing.as_deref().unwrap_or_default(),
                REGISTRY_WAIT.as_secs()
            )));
        }
        if waited.is_zero() {
            sys.say("waiting for the system install of this hub to finish");
        }
        sys.sleep(REGISTRY_POLL);
        waited += REGISTRY_POLL;
    }
}

/// The registry a users hub's writer changes: it must exist, since `nats.conf` is
/// rendered from it and an empty one would lock every user out.
fn load_registry(
    sys: &dyn System,
    data_dir: &Path,
    srv: &hgl_ai_config::Server,
) -> Result<Registry> {
    let p = users::registry_path(data_dir);
    if srv.auth == HubAuth::Users && !sys.exists(&p) {
        return Err(other(format!(
            "no hub-user registry at {}: nats.conf is left as it is; restore the file, \
             or rerun `hgl-ai server install` to issue the hub's own users again",
            sys.env().contract(&p)
        )));
    }
    Registry::load(sys, data_dir)
}

/// Remove the credential files the pending removals left: the file of a name with no
/// user any more, or one that still holds the revoked key. A later user's file stays.
fn drop_revoked_creds(sys: &dyn System, reg: &Registry) -> Result<()> {
    let dir = sys.env().config_dir();
    for r in &reg.revoking {
        let cred = users::cred_path(&dir, &r.name);
        if reg.get(&r.name).is_none() || cred_key(sys, &cred).as_deref() == Some(r.nkey.as_str()) {
            sys.remove_file(&cred).map_err(io_at(&cred))?;
        }
    }
    Ok(())
}

/// After [`apply_users`]: only a hub confirmed serving `reg` finishes its pending
/// removals. Not applied (a token hub, perhaps one whose move to users stopped part
/// way, or a dry run) keeps them.
fn confirmed(
    sys: &dyn System,
    data_dir: &Path,
    reg: &mut Registry,
    applied: UsersApplied,
) -> Result<()> {
    if applied != UsersApplied::NotApplied {
        return finish_revocations(sys, data_dir, reg);
    }
    if !sys.dry_run() && !reg.revoking.is_empty() {
        sys.say(
            "pending hub-user removals stay pending until the hub serves hub users; \
             `hgl-ai server user apply` then finishes them",
        );
    }
    Ok(())
}

/// The hub serves `reg`: every pending removal is finished, its leftover credential
/// file first.
fn finish_revocations(sys: &dyn System, data_dir: &Path, reg: &mut Registry) -> Result<()> {
    if reg.revoking.is_empty() {
        return Ok(());
    }
    drop_revoked_creds(sys, reg)?;
    reg.revoking.clear();
    reg.save(sys, data_dir)
}

/// How [`apply_users`] made the hub serve the new registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsersApplied {
    /// Signalled; the hub kept running and serves the new file (connections kept).
    Reloaded,
    /// Restarted; its start step provisions from the registry.
    Restarted,
    /// Not applied (a token hub, or a dry run).
    NotApplied,
}

/// Adding a host must never turn a role-account hub back into a single
/// account. Changing layouts and migrating the store are separate (#147).
fn user_layout<'a>(sys: &dyn System, conf: &Path, reg: &'a Registry) -> Result<nats::Auth<'a>> {
    if sys.exists(conf) {
        let text = sys.read_to_string(conf).map_err(io_at(conf))?;
        let parsed = crate::conf::parse(&text)
            .map_err(|_| other("cannot determine existing hub account layout"))?;
        if parsed.get("accounts").is_some() {
            return Ok(nats::Auth::Accounts(reg));
        }
    }
    Ok(nats::Auth::Users(reg))
}

/// Rewrite `nats.conf` from the registry and reload or restart the hub when it is
/// installed. Only in users mode; a token hub keeps its file.
fn apply_users(
    sys: &dyn System,
    cfg: &Config,
    srv: &hgl_ai_config::Server,
    reg: &Registry,
) -> Result<UsersApplied> {
    if srv.auth != HubAuth::Users {
        sys.say(
            "auth: the hub still takes its single shared token; `hgl-ai server install --users` \
             switches it to hub users (docs/install.md)",
        );
        return Ok(UsersApplied::NotApplied);
    }
    let env = sys.env();
    let data_dir = env.expand(&cfg.paths.data_dir);
    let conf = data_dir.join("nats.conf");
    // A key only this file holds: the hub accepts it once it serves the file.
    let probe = nkeys::KeyPair::new_user();
    let seed = probe
        .seed()
        .map_err(|e| other(format!("reload probe key: {e}")))?;
    let live = Registry {
        probe: Some(probe.public_key()),
        ..reg.clone()
    };
    let text = nats::render_conf_ws(
        &srv.listen,
        srv.port,
        &env.expand(&srv.store_dir),
        &user_layout(sys, &conf, &live)?,
        nats::websocket_of(cfg).as_ref(),
    );
    sys.write(&conf, text.as_bytes(), token::MODE)
        .map_err(io_at(&conf))?;
    let url = local_url(&srv.listen, srv.port);
    let store = env.expand(&srv.store_dir);
    let restart_line = service::hub_restart_line(sys, srv.units);
    if sys.dry_run() {
        // Nothing was written, so nothing is pending: say what a real run would do.
        let how = if service::reload_hub(sys, &conf, &store).unwrap_or(false) {
            "would reload the hub (SIGHUP) and check that it serves the new nats.conf".into()
        } else if service::hub_restart_runs_here(sys, srv.units) {
            format!(
                "would restart the hub and check that it serves the new nats.conf: {restart_line}"
            )
        } else {
            format!("the hub would need a restart to apply the change: {restart_line}")
        };
        sys.say(&how);
        return Ok(UsersApplied::NotApplied);
    }
    let not_applied = |what: &str, cause: Option<&crate::Error>| {
        other(format!(
            "nats.conf is written, but the hub {what} and does not serve it yet: the change \
             is not applied, and the hub keeps its previous users until it restarts: \
             {restart_line}{}",
            cause.map(|e| format!(" ({e})")).unwrap_or_default()
        ))
    };
    // A pid file that cannot be read is a hub that cannot be reloaded: the restart below
    // is the next way, and the cause stays for the report.
    let reload_failed = match service::reload_hub(sys, &conf, &store) {
        Ok(true) => {
            // A delivered signal that did not take is not followed by a restart: a hub that
            // refused the file would not start with it either.
            if sys.hub_serves(&url, &seed) {
                done(sys, "hub: reloaded with the new users (connections kept)");
                return Ok(UsersApplied::Reloaded);
            }
            return Err(not_applied("was signalled to reload", None));
        }
        Ok(false) => None,
        Err(e) => Some(e),
    };
    match service::restart_hub(sys, srv.units) {
        Ok(true) if sys.hub_serves(&url, &seed) => {
            done(sys, "hub: restarted with the new users");
            Ok(UsersApplied::Restarted)
        }
        Ok(true) => Err(not_applied("was restarted", None)),
        Ok(false) => Err(not_applied(
            "could not be reloaded here",
            reload_failed.as_ref(),
        )),
        Err(e) => Err(not_applied("did not restart", Some(&e))),
    }
}

/// `hgl-ai server user add NAME --role ROLE`: a hub user and its credential file (mode
/// 0600) under `<config_dir>/hub-users/`, to be copied to its host. With `nkey`, the user
/// is the holder of that public key, whose seed stays on its own host (FLEET-10), and
/// nothing secret is written.
pub async fn user_add(
    sys: &dyn System,
    hub: &impl Hub,
    name: &str,
    role: Role,
    nkey: Option<&str>,
    rotate: bool,
) -> Result<UserAdded> {
    user_add_for_seat(sys, hub, name, role, nkey, rotate, None).await
}

pub async fn user_add_for_seat(
    sys: &dyn System,
    hub: &impl Hub,
    name: &str,
    role: Role,
    nkey: Option<&str>,
    rotate: bool,
    seat: Option<&hgl_ai_proto::Seat>,
) -> Result<UserAdded> {
    if rotate && role == Role::ControllerBridge && nkey.is_some() {
        return Err(other(
            "controller-bridge --rotate cannot use --nkey. Issue the credential and pin together",
        ));
    }
    if seat.is_some() && (nkey.is_some() || role != Role::Controller) {
        return Err(other("--seat requires --role controller without --nkey"));
    }
    if matches!(role, Role::ScreenRules | Role::PrecheckRules) && nkey.is_none() {
        return Err(other(
            "rule writer requires --nkey with a public NKey generated by the owner's account (docs/install-profiles.md, Hub users)",
        ));
    }
    let (_registry, cfg, srv, data_dir, mut reg) = locked_for_change(sys)?;
    let env = sys.env();
    if rotate && role == Role::ControllerBridge {
        if srv.auth != HubAuth::Users {
            return Err(other(
                "controller-bridge rotation requires a hub serving NKey users",
            ));
        }
        rotation::begin(sys, &cfg, &mut reg, name)?;
    }
    let cred = match nkey {
        Some(k) => {
            if matches!(role, Role::ScreenRules | Role::PrecheckRules)
                && reg.get(name).is_some_and(|u| u.role != role && u.nkey == k)
            {
                return Err(other(
                    "rule writer requires a new key when changing an existing user's role",
                ));
            }
            reg.register(name, role, k, rotate)?;
            sys.say(&format!(
                "hub user {name} ({role}): public key {k}, fingerprint {}",
                users::fingerprint(k)
            ));
            None
        }
        None => {
            let text = reg.issue_for_seat(name, role, rotate, seat)?;
            let cred = users::cred_path(&env.config_dir(), name);
            let shown = env.contract(&cred);
            if reg.release_rotation.is_some() {
                users::write_cred(sys, &rotation::staged(&cred), &text)?;
                if !sys.dry_run() {
                    rotation::sync_dir(cred.parent().unwrap())?;
                }
                sys.say(&format!(
                    "staging the replacement for {shown} until its pin is ready"
                ));
            } else {
                users::write_cred(sys, &cred, &text)?;
                sys.say(&format!(
                    "credential: {shown} (hub user {name}, {role}, mode 600)"
                ));
            }
            if role == Role::Seat {
                sys.say(&format!(
                    "copy {shown} to host {name}, then there: hgl-ai client install --hub <hub url> --token-file <copied file> --host {name}"
                ));
            }
            if role == Role::Host {
                sys.say("keep this credential private to the host agent and run `hgl-ai init` as admin on the hub to provision its consumer");
            }
            if role == Role::Builder {
                sys.say(&format!(
                    "copy {shown} to the builder's host, readable only by the OS user that runs `hgl-ai builder run`; there set [builder] credential = <copied file>"
                ));
            }
            if role == Role::ControllerBridge && reg.release_rotation.is_none() {
                sys.say(&format!(
                    "copy {shown} to the controller host, readable only by the bridge service; there set [controller] credential_file = <copied file>"
                ));
            }
            if role == Role::Scheduler {
                sys.say(&format!(
                    "set HGL_AI_HUB_CREDENTIAL={shown} for the scheduler service (`hgl-ai scheduler run`)"
                ));
            }
            Some(cred)
        }
    };
    if matches!(role, Role::Controller | Role::HostRestart) {
        let option = seat.map_or_else(String::new, |s| format!(" --seat {s}"));
        sys.say(&format!(
            "before installing the {role} credential run `hgl-ai config check FILE --credential-role {role}{option}` as the recipient. Keep it only in that user's hgl-ai config directory, mode 0600."
        ));
        if role == Role::Controller {
            sys.say("Without a seat line allow no seats. With --seat allow only the named seat with role controller and matching [github] controller. Keep hub.token role seat.");
        } else {
            sys.say("The operator's OS account must have no seats.");
        }
    }
    reg.save(sys, &data_dir)?;
    let applied = apply_and_finish(sys, hub, &cfg, &srv, &data_dir, &mut reg).await?;
    Ok(UserAdded {
        cred,
        hub_restarted: applied != UsersApplied::NotApplied,
    })
}

/// `hgl-ai server user remove NAME`: the hub refuses its credential from then on. The
/// removal of its key stays pending in the registry until the hub serves a file without
/// it; `server user apply`, or a rerun while no user has the name, finishes it
/// (hgl-ai#1623).
pub fn user_remove(sys: &dyn System, name: &str) -> Result<bool> {
    let (_registry, cfg, srv, data_dir, mut reg) = locked_for_change(sys)?;
    let env = sys.env();
    if let Some(key) = reg.get(name).map(|u| u.nkey.clone()) {
        reg.remove(name);
        reg.revoke(name, &key);
        reg.save(sys, &data_dir)?;
    } else if reg.is_revoking(name) {
        sys.say(&format!(
            "hub user {name}: finishing its unconfirmed removal"
        ));
    } else {
        return Ok(false);
    }
    let cred = users::cred_path(&env.config_dir(), name);
    sys.remove_file(&cred).map_err(io_at(&cred))?;
    sys.say(&format!("removed hub user {name}"));
    let applied = apply_users(sys, &cfg, &srv, &reg).map_err(|e| {
        other(format!(
            "{e}; the removal of hub user {name} stays pending: \
             `hgl-ai server user apply` finishes it"
        ))
    })?;
    confirmed(sys, &data_dir, &mut reg, applied)?;
    Ok(true)
}

async fn apply_and_finish(
    sys: &dyn System,
    hub: &impl Hub,
    cfg: &Config,
    srv: &hgl_ai_config::Server,
    data_dir: &Path,
    reg: &mut Registry,
) -> Result<UsersApplied> {
    let rotating = reg.release_rotation.is_some();
    let result: Result<_> = async {
        if rotating && !sys.dry_run() {
            rotation::sync_dir(data_dir)?;
        }
        let applied = apply_users(sys, cfg, srv, reg)?;
        confirmed(sys, data_dir, reg, applied)?;
        if applied != UsersApplied::NotApplied {
            rotation::finish(sys, hub, cfg, srv, data_dir, reg).await?;
        }
        Ok(applied)
    }
    .await;
    result.map_err(|e| {
        if rotating {
            other(format!(
                "{e}. Run `hgl-ai server user apply` to finish the release rotation before copying the credential and pin"
            ))
        } else {
            e
        }
    })
}

/// `hgl-ai server user apply`: under the registry lock, make the hub serve the registry
/// (reload, or restart where this user may) and finish pending rotations and removals once it
/// does. Changes no user. The system installer runs it with its `handoff` id once the
/// hub runs and `init` has provisioned it; that confirmed run alone ends the handoff
/// its server step began (`installing`).
///
/// Returns the SHA-256 of the registry file the hub was confirmed to serve, read
/// before the registry lock is released, or `None` when nothing was applied (a token
/// hub or a dry run). The hub bootstrap keeps it as its evidence (hgl-ai#2371).
pub async fn user_apply(
    sys: &dyn System,
    hub: &impl Hub,
    handoff: Option<&str>,
) -> Result<Option<String>> {
    let (_registry, cfg, srv) = locked_hub_config(sys)?;
    let data_dir = sys.env().expand(&cfg.paths.data_dir);
    let mut reg = load_registry(sys, &data_dir, &srv)?;
    let n = reg.revoking.len();
    let applied = apply_and_finish(sys, hub, &cfg, &srv, &data_dir, &mut reg).await?;
    if let Some(id) = reg.installing.as_deref() {
        if handoff == Some(id) && applied != UsersApplied::NotApplied {
            // The system install's last step: user changes go on from here.
            reg.installing = None;
            reg.save(sys, &data_dir)?;
        } else if !sys.dry_run() {
            sys.say(
                "a system install of this hub is handing over: only its own last step \
                 ends that; user changes wait for it",
            );
        }
    }
    if applied != UsersApplied::NotApplied {
        // A no-change apply also bootstraps a newly enabled view and
        // repairs an interrupted publication under the same registry lock.
        reg.refresh_review_view(sys, &data_dir)?;
    }
    if n > 0 && applied != UsersApplied::NotApplied {
        sys.say(&format!("finished {n} pending hub-user removal(s)"));
    }
    if applied == UsersApplied::NotApplied {
        return Ok(None);
    }
    use sha2::Digest as _;
    let path = users::registry_path(&data_dir);
    let text = sys.read(&path).map_err(io_at(&path))?;
    Ok(Some(hex::encode(sha2::Sha256::digest(&text))))
}

/// The registered hub users.
pub fn user_list(sys: &dyn System) -> Result<Vec<users::User>> {
    let cfg = load_config(sys, sys.env())?
        .ok_or_else(|| other("no configuration; run `hgl-ai server install` on the hub host"))?;
    if cfg.server.is_none() {
        return Err(other("this host runs no hub; run this on the hub host"));
    }
    let data_dir = sys.env().expand(&cfg.paths.data_dir);
    Ok(Registry::load(sys, &data_dir)?.users)
}

fn service_name(sys: &dyn System, s: Service) -> String {
    match sys.env().os {
        crate::Os::Linux => s.unit(),
        crate::Os::MacOs => service::launchd_label(sys, s, false),
    }
}

/// The hub's services that are installed on this host, hub first.
fn installed(sys: &dyn System) -> Vec<Service> {
    [
        Service::Hub,
        Service::Scheduler,
        Service::Coord,
        Service::Console,
    ]
    .into_iter()
    .filter(|&s| sys.exists(&service::unit_path(sys, s)))
    .collect()
}

pub fn start(sys: &dyn System) -> Result<()> {
    let svcs = installed(sys);
    if svcs.is_empty() {
        return Err(other(
            "no hub service on this host; run `hgl-ai server install`",
        ));
    }
    for s in svcs {
        service::start(sys, s)?;
        sys.say(&format!("{}: started", s.short()));
    }
    Ok(())
}

pub fn stop(sys: &dyn System) -> Result<()> {
    for s in installed(sys).into_iter().rev() {
        service::stop(sys, s)?;
        sys.say(&format!("{}: stopped", s.short()));
    }
    Ok(())
}

/// Print each service's state and whether the port answers; `true` when all is up.
pub fn status(sys: &dyn System) -> Result<bool> {
    let env = sys.env();
    let Some(srv) = load_config(sys, env)?.and_then(|c| c.server) else {
        sys.say("no hub configured on this host; run `hgl-ai server install`");
        return Ok(false);
    };
    let mut up = true;
    for s in [
        Service::Hub,
        Service::Scheduler,
        Service::Coord,
        Service::Console,
    ] {
        let st = service::state(sys, s);
        let text = match st {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Unloaded => "installed, not loaded",
            State::NotInstalled => "not installed",
        };
        up &= st == State::Running || (s != Service::Hub && st == State::NotInstalled);
        sys.say(&format!("{}: {text}", s.short()));
    }
    let host = connect_host(&srv.listen);
    let open = sys.port_open(&host, srv.port);
    sys.say(&format!(
        "port {host}:{}: {}",
        srv.port,
        if open { "answering" } else { "not answering" }
    ));
    Ok(up && open)
}

/// Remove the hub services, `nats.conf` and the `[server]` section. The
/// JetStream store and the token stay unless `purge` (the token always stays:
/// this host's client uses it).
pub fn uninstall(sys: &dyn System, purge: bool) -> Result<()> {
    let env = sys.env();
    // A registry writer waiting behind this reads the configuration after it: with no
    // `[server]` it refuses, so no copy from before the purge is saved again.
    let (_install, _registry, mut cfg) = locked_install(sys)?;
    let data_dir = data_dir_of(sys, cfg.as_ref());
    for s in [
        Service::Console,
        Service::Coord,
        Service::Scheduler,
        Service::Hub,
    ] {
        if sys.exists(&service::unit_path(sys, s)) {
            service::uninstall(sys, s)?;
            sys.say(&format!("{}: removed", s.short()));
        }
    }
    let conf = data_dir.join("nats.conf");
    sys.remove_file(&conf).map_err(io_at(&conf))?;
    let store = cfg
        .as_ref()
        .and_then(|c| c.server.as_ref())
        .map(|s| env.expand(&s.store_dir))
        .unwrap_or_else(|| data_dir.join("nats"));
    if let Some(c) = cfg.as_mut().filter(|c| c.server.is_some()) {
        c.server = None;
        save_config(sys, env, c)?;
        sys.say(&format!(
            "config: removed [server] from {}",
            env.config_path.display()
        ));
    }
    if purge {
        remove_tree(sys, &store)?;
        let ours = data_dir.join("bin/nats-server");
        sys.remove_file(&ours).map_err(io_at(&ours))?;
        let receipt = ours.with_extension("sha256");
        sys.remove_file(&receipt).map_err(io_at(&receipt))?;
        let reg = users::registry_path(&data_dir);
        sys.remove_file(&reg).map_err(io_at(&reg))?;
        let creds = env.config_dir().join("hub-users");
        remove_tree(sys, &creds)?;
        sys.say(&format!(
            "purged the JetStream store {}",
            env.contract(&store)
        ));
    } else {
        sys.say(&format!(
            "kept the JetStream store {} (--purge removes it)",
            env.contract(&store)
        ));
    }
    Ok(())
}

fn remove_tree(sys: &dyn System, p: &Path) -> Result<()> {
    sys.remove_dir_all(p).map_err(io_at(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::fake::FakeHub;
    use crate::sys::fake::{Fake, files};
    use crate::{DryRun, Os, Output};

    #[test]
    fn urls() {
        assert_eq!(local_url("192.0.2.10", 4222), "nats://192.0.2.10:4222");
        assert_eq!(local_url("0.0.0.0", 4222), "nats://127.0.0.1:4222");
        assert_eq!(local_url("2001:db8::1", 4222), "nats://[2001:db8::1]:4222");
        assert_eq!(connect_host("::"), "::1");
    }

    fn fake(d: &Path, os: Os) -> Fake {
        let f = Fake::new(d, os);
        f.tool("nats-server");
        f.on(
            |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", _) => Output::success("1000\n"),
                ("loginctl", Some("show-user")) => Output::success("yes\n"),
                _ => Output::success(""),
            },
        );
        f
    }

    #[tokio::test]
    async fn installs_at_the_accounts_effective_config_data_and_store_paths() {
        let d = tempfile::tempdir().unwrap();
        let mut f = fake(d.path(), Os::Linux);
        let settings = d.path().join("settings");
        let data = d.path().join("data/hgl-ai");
        f.env.account_paths = hgl_ai_config::AccountPaths::capture(|key| match key {
            "XDG_CONFIG_HOME" => Some(settings.clone().into_os_string()),
            "XDG_DATA_HOME" => Some(data.parent().unwrap().as_os_str().to_owned()),
            _ => None,
        });
        let dir = settings.join("hgl-ai");
        f.env.config_path = dir.join("config.toml");
        let o = ServerOpts::default();
        install(&f, &FakeHub::up(), &o).await.unwrap();
        let mut cfg = Config::load(&f.env.config_path).unwrap();
        assert_eq!(cfg.data_dir().unwrap(), data);
        assert_eq!(
            cfg.server.as_ref().unwrap().store_dir,
            data.join("nats").display().to_string()
        );
        assert_eq!(
            cfg.hub.token_file,
            dir.join("hub.token").display().to_string()
        );
        let admin = dir.join("hub-users/hub-admin.cred");
        assert_eq!(f.mode(&admin).unwrap(), 0o600);
        let explicit_store = d.path().join("store");
        cfg.paths.data_dir = d.path().join("explicit-data").display().to_string();
        cfg.server.as_mut().unwrap().store_dir = explicit_store.display().to_string();
        let seat = d.path().join("seat.cred");
        cfg.hub.token_file = seat.display().to_string();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let installed = install(&f, &FakeHub::up(), &o).await.unwrap();
        let conf =
            std::fs::read_to_string(installed.data_dir().unwrap().join("nats.conf")).unwrap();
        assert!(conf.contains(explicit_store.to_str().unwrap()));
        assert_eq!(f.mode(&seat).unwrap(), 0o600);
        assert_eq!(
            token::read_credential(&f, &seat).unwrap().unwrap().role(),
            Some("seat")
        );
    }

    #[tokio::test]
    async fn install_end_to_end_linux() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let o = ServerOpts {
            listen: Some("192.0.2.10".into()),
            ..ServerOpts::default()
        };
        let cfg = install(&f, &hub, &o).await.unwrap();
        let home = &f.env.home;

        assert_eq!(cfg.host, "hub");
        assert_eq!(cfg.hub.url, "nats://192.0.2.10:4222");
        let saved = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(saved, cfg);
        let srv = saved.server.as_ref().unwrap();
        assert_eq!(srv.listen, "192.0.2.10");
        assert_eq!(srv.auth, HubAuth::Users, "a new hub has a user per client");

        // This host's own client is hub user `hub` (seat), in hub.token.
        let tok_path = home.join(".config/hgl-ai/hub.token");
        let c = token::read_credential(&f, &tok_path).unwrap().unwrap();
        assert_eq!(c.describe(), "hub user hub (seat)");
        assert_eq!(f.mode(&tok_path).unwrap(), 0o600);
        let creds = home.join(".config/hgl-ai/hub-users");
        for n in ["hub-admin", "hub-coord", "console", "scheduler", "viewer"] {
            assert_eq!(
                f.mode(&creds.join(format!("{n}.cred"))).unwrap(),
                0o600,
                "{n}"
            );
        }
        assert_eq!(f.mode(&creds).unwrap(), 0o700);
        let data = home.join(".local/share/hgl-ai");
        let reg = Registry::load(&f, &data).unwrap();
        let names: Vec<_> = reg
            .users
            .iter()
            .map(|u| (u.name.as_str(), u.role))
            .collect();
        assert_eq!(
            names,
            [
                ("console", Role::Console),
                ("hub", Role::Seat),
                ("hub-admin", Role::Admin),
                ("hub-coord", Role::Coord),
                ("scheduler", Role::Scheduler),
                ("viewer", Role::Viewer)
            ]
        );
        let conf_path = data.join("nats.conf");
        let conf = std::fs::read_to_string(&conf_path).unwrap();
        assert!(!conf.contains("token:"), "{conf}");
        assert!(!conf.contains("websocket"), "no console, no page to serve");
        for u in &reg.users {
            assert!(conf.contains(&u.nkey), "{}", u.name);
        }
        assert!(conf.contains("deny = [\"hgl.owner.>\", \"hgl.notes.owner.>\""));
        assert_eq!(f.mode(&conf_path).unwrap(), 0o600);
        // Provisioning ran as the admin user.
        assert_eq!(*hub.calls.borrow(), ["provision"]);
        assert_eq!(
            hub.creds.borrow()[0],
            creds.join("hub-admin.cred").display().to_string()
        );

        let unit = |n: &str| {
            std::fs::read_to_string(home.join(format!(".config/systemd/user/hgl-ai-{n}.service")))
                .unwrap()
        };
        let hub_unit = unit("hub");
        assert!(hub_unit.contains(&format!(
            "server run --nats-server /usr/bin/nats-server --nats-conf {}",
            conf_path.display()
        )));
        assert!(hub_unit.contains(&format!(
            "Environment=\"HGL_AI_HUB_CREDENTIAL={}\"",
            creds.join("hub-admin.cred").display()
        )));
        let coord = unit("coord");
        assert!(coord.contains("hgl-ai gh coord run"));
        assert!(coord.contains(&format!(
            "Environment=\"HGL_AI_HUB_CREDENTIAL={}\"",
            creds.join("hub-coord.cred").display()
        )));
        assert!(
            !home
                .join(".config/systemd/user/hgl-ai-console.service")
                .exists(),
            "no [console], no console service"
        );
        let runs = f.runs();
        let hub_at = runs
            .iter()
            .position(|r| r.ends_with("restart hgl-ai-hub.service"))
            .unwrap();
        let coord_at = runs
            .iter()
            .position(|r| r.ends_with("restart hgl-ai-coord.service"))
            .unwrap();
        assert!(hub_at < coord_at, "coordinator starts after the hub");

        let out = f.output();
        for p in [&tok_path, &creds.join("hub-admin.cred")] {
            let text = std::fs::read_to_string(p).unwrap();
            let seed = text.lines().find(|l| l.starts_with("seed")).unwrap();
            assert!(!out.contains(&seed[8..]), "a seed is never printed");
        }
        assert!(out.contains("hgl-ai client install --hub nats://192.0.2.10:4222 --token-file ~/.config/hgl-ai/hub.token --host hub"));
        assert!(out.contains("hgl-ai server user add <label> --role seat"));
        assert!(out.contains("console: not installed"));
        assert!(out.contains("--console-user \"<email>=<handle>\""));

        // Reinstall keeps every key.
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        assert_eq!(Registry::load(&f, &data).unwrap(), reg);
        assert_eq!(token::read_credential(&f, &tok_path).unwrap().unwrap(), c);
        let again = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(
            again.server.unwrap().listen,
            "192.0.2.10",
            "existing [server] is the default"
        );
    }

    /// A hub installed before hub users keeps its shared token, and moves with `--users`.
    #[tokio::test]
    async fn token_hub_keeps_working_then_migrates() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let home = f.env.home.clone();
        std::fs::create_dir_all(home.join(".config/hgl-ai")).unwrap();
        std::fs::write(
            home.join(".config/hgl-ai/config.toml"),
            "host = \"hub\"\n[server]\nlisten = \"192.0.2.10\"\nport = 4222\nstore_dir = \"~/.local/share/hgl-ai/nats\"\nnats_version = \"2.15.3\"\n",
        )
        .unwrap();
        let hub = FakeHub::up();
        let cfg = install(&f, &hub, &ServerOpts::default()).await.unwrap();
        assert_eq!(cfg.server.as_ref().unwrap().auth, HubAuth::Token);
        let tok_path = home.join(".config/hgl-ai/hub.token");
        let tok = token::read(&f, &tok_path).unwrap().unwrap();
        assert_eq!(tok.len(), 64);
        let conf_path = home.join(".local/share/hgl-ai/nats.conf");
        let conf = std::fs::read_to_string(&conf_path).unwrap();
        assert!(conf.contains(&format!("token: \"{tok}\"")));
        let out = f.output();
        assert!(!out.contains(&tok), "the token is never printed");
        assert!(out.contains("any client can publish as the owner"));
        assert!(out.contains("hgl-ai client install --hub nats://192.0.2.10:4222 --token-file ~/.config/hgl-ai/hub.token --host <label>"));
        assert!(
            !std::fs::read_to_string(home.join(".config/systemd/user/hgl-ai-coord.service"))
                .unwrap()
                .contains("HGL_AI_HUB_CREDENTIAL"),
            "token mode: the coordinator uses hub.token"
        );
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        assert_eq!(token::read(&f, &tok_path).unwrap().unwrap(), tok, "kept");

        // Migrate; this host's bridge is installed and gets the new credential.
        std::fs::write(home.join(".config/systemd/user/hgl-ai-bridge.service"), "").unwrap();
        let o = ServerOpts {
            users: true,
            ..ServerOpts::default()
        };
        let cfg = install(&f, &hub, &o).await.unwrap();
        assert_eq!(cfg.server.unwrap().auth, HubAuth::Users);
        let c = token::read_credential(&f, &tok_path).unwrap().unwrap();
        assert_eq!(c.describe(), "hub user hub (seat)");
        assert!(
            !std::fs::read_to_string(&conf_path)
                .unwrap()
                .contains("token:")
        );
        assert!(
            f.runs()
                .contains(&"systemctl --user restart hgl-ai-bridge.service".to_string())
        );
    }

    #[tokio::test]
    async fn precheck_rules_registers_only_a_new_owner_public_key() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        assert!(
            user_add(
                &f,
                &hub,
                "precheck-writer",
                Role::PrecheckRules,
                None,
                false
            )
            .await
            .is_err()
        );
        let key = nkeys::KeyPair::new_user();
        let seed = key.seed().unwrap();
        assert!(
            user_add(
                &f,
                &hub,
                "precheck-writer",
                Role::PrecheckRules,
                Some(&seed),
                false
            )
            .await
            .is_err()
        );
        let added = user_add(
            &f,
            &hub,
            "precheck-writer",
            Role::PrecheckRules,
            Some(&key.public_key()),
            false,
        )
        .await
        .unwrap();
        assert!(added.cred.is_none());
        assert!(!users::cred_path(&f.env.config_dir(), "precheck-writer").exists());
        user_add(&f, &hub, "seat-existing", Role::Seat, None, false)
            .await
            .unwrap();
        let old = user_list(&f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == "seat-existing")
            .unwrap()
            .nkey;
        assert!(
            user_add(
                &f,
                &hub,
                "seat-existing",
                Role::PrecheckRules,
                Some(&old),
                true
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn screen_rules_users_register_only_an_owner_public_key() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let name = "controller-rules";
        let role = Role::ScreenRules;
        let err = user_add(&f, &hub, name, role, None, false)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("requires --nkey"));
        assert!(user_list(&f).unwrap().iter().all(|u| u.name != name));

        let kp = nkeys::KeyPair::new_user();
        let seed = kp.seed().unwrap();
        let err = user_add(&f, &hub, name, role, Some(&seed), false)
            .await
            .err()
            .unwrap();
        assert!(!err.to_string().contains(&seed));
        let added = user_add(&f, &hub, name, role, Some(&kp.public_key()), false)
            .await
            .unwrap();
        assert!(added.hub_restarted);
        assert!(added.cred.is_none());
        assert!(!users::cred_path(&f.env.config_dir(), name).exists());
        let user = user_list(&f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == name)
            .unwrap();
        assert_eq!(user.role, role);
        assert_eq!(user.nkey, kp.public_key());
        let conf =
            std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        assert!(conf.contains("publish: $SCREEN_RULES_PUBLISH"));

        let seat = "existing-seat";
        user_add(&f, &hub, seat, Role::Seat, None, false)
            .await
            .unwrap();
        let key = user_list(&f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == seat)
            .unwrap()
            .nkey;
        let err = user_add(&f, &hub, seat, role, Some(&key), true)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("requires a new key"));
    }

    /// A hub run by system units (the default install): `user add` and `user remove` reload
    /// it through its pid file, and count only once the hub serves the new `nats.conf`.
    /// When it cannot reload and this is not root, or the hub does not take the file, the
    /// change is reported as written and not applied, with the restart to run.
    #[tokio::test]
    async fn a_system_hub_reloads_or_the_change_is_reported_unapplied() {
        for os in [Os::Linux, Os::MacOs] {
            let d = tempfile::tempdir().unwrap();
            let f = fake(d.path(), os);
            let hub = FakeHub::up();
            let o = ServerOpts {
                services: false,
                brew: false,
                units: hgl_ai_config::Units::System,
                nats_server: Some(PathBuf::from("/usr/bin/nats-server")),
                handoff: Some("h1".into()),
                ..ServerOpts::default()
            };
            install(&f, &hub, &o).await.unwrap();
            let data = f.env.home.join(".local/share/hgl-ai");
            let conf = data.join("nats.conf");
            let store = data.join("nats");
            let marked = |f: &Fake| Registry::load(f, &data).unwrap().installing;
            let restart = match os {
                Os::Linux => "systemctl restart hgl-ai-hub.service",
                Os::MacOs => "launchctl kickstart -k system/io.github.hhenson.hgl-ai.hub",
            };
            // The server step's handoff: a user change waits for its last step.
            let err = user_add(&f, &hub, "a", Role::Seat, None, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the system install of this hub (handoff h1) has not finished"),
                "{err}"
            );
            let err = user_apply(&f, &FakeHub::up(), Some("h1"))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("not applied"),
                "{os:?}: no hub service yet: {err}"
            );
            assert!(err.contains("no hub service is installed here"), "{err}");
            assert_eq!(marked(&f).as_deref(), Some("h1"), "still handing over");

            // The root step of the install wrote the system unit; the hub runs.
            f.system_files.borrow_mut().insert(
                service::system_unit_path(&f, Service::Hub),
                "written by the root step".into(),
            );
            std::fs::write(crate::nats::pid_path(&store), "4242\n").unwrap();
            f.procs.borrow_mut().insert(
                4242,
                crate::sys::Identity {
                    exe: "/usr/bin/nats-server".into(),
                    args: vec!["nats-server".into(), "-c".into(), conf.clone().into()],
                },
            );
            let hup = format!("signal {} 4242", libc::SIGHUP);
            // hgl-ai#1624, round 4: an apply that is not the install's own reloads the
            // hub, finishes nothing of the install's, and the handoff stays.
            user_apply(&f, &FakeHub::up(), None).await.unwrap();
            user_apply(&f, &FakeHub::up(), Some("other")).await.unwrap();
            assert_eq!(marked(&f).as_deref(), Some("h1"));
            assert!(f.output().contains("only its own last step ends that"));
            // The installer's last step: the hub serves the registry; the handoff ends.
            user_apply(&f, &FakeHub::up(), Some("h1")).await.unwrap();
            assert_eq!(marked(&f), None);
            assert!(
                user_add(&f, &hub, "a", Role::Seat, None, false)
                    .await
                    .unwrap()
                    .hub_restarted
            );
            let before = f.runs().len();
            assert!(
                user_add(&f, &hub, "b", Role::Seat, None, false)
                    .await
                    .unwrap()
                    .hub_restarted
            );
            assert!(user_remove(&f, "a").unwrap());
            assert_eq!(f.runs()[before..], [hup.clone(), hup.clone()], "{os:?}");
            // The new file holds the probe, a key without rights, and the check used it.
            let text = std::fs::read_to_string(&conf).unwrap();
            assert!(text.contains("# reload probe (no rights)"), "{text}");
            assert!(
                f.queries()
                    .iter()
                    .any(|q| q == "probe nats://127.0.0.1:4222"),
                "{:?}",
                f.queries()
            );

            // Adding a coordinator or scheduler user reloads the hub with no per-user
            // timer consumers (retired in hgl-ai#1018).
            user_add(&f, &hub, "coord", Role::Coord, None, false)
                .await
                .unwrap();

            // Signalled, but the hub does not serve the new file: not applied, and no
            // restart that would take it down.
            f.serves.set(false);
            let err = user_remove(&f, "b").unwrap_err().to_string();
            assert!(err.contains("not applied"), "{err}");
            assert!(err.contains(&format!("sudo {restart}")), "{err}");
            assert!(
                !std::fs::read_to_string(&conf)
                    .unwrap()
                    .contains("# b (seat)"),
                "written"
            );
            assert_eq!(
                f.runs().last().unwrap(),
                &hup,
                "signalled, nothing else run"
            );
            f.serves.set(true);

            // The hub is gone (a stale pid file) and this is the server user, not root.
            f.procs.borrow_mut().clear();
            let before = f.runs().len();
            let err = user_add(&f, &hub, "c", Role::Seat, None, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("could not be reloaded here"), "{err}");
            assert!(err.contains(&format!("sudo {restart}")), "{err}");
            assert_eq!(f.runs().len(), before, "nothing run");

            // As root, the system unit restarts; it counts once the hub serves the file.
            // TIMER-20: a restarted hub provisions every consumer itself at start, so
            // `user add` makes no consumer here, for a call role either.
            f.on(|c| match c.program.as_str() {
                "id" => Output::success("0\n"),
                _ => Output::success(""),
            });
            assert!(
                user_add(&f, &hub, "d", Role::Coord, None, false)
                    .await
                    .unwrap()
                    .hub_restarted
            );
            assert_eq!(f.runs().last().unwrap(), restart, "{os:?}");
            f.serves.set(false);
            let err = user_add(&f, &hub, "e", Role::Seat, None, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("was restarted"), "{err}");
        }
    }

    /// After `nats.conf` is written, every way the hub can fail to take it reports the
    /// change as not applied with the restart to run, and keeps the cause: a pid file
    /// that cannot be read, a service manager that fails. A dry run writes nothing and
    /// says what a real run would need, without failing.
    #[tokio::test]
    async fn errors_after_the_write_report_the_change_unapplied_and_dry_runs_preview() {
        // A system install, not root: a pid file that cannot be read.
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let o = ServerOpts {
            services: false,
            brew: false,
            units: hgl_ai_config::Units::System,
            nats_server: Some(PathBuf::from("/usr/bin/nats-server")),
            ..ServerOpts::default()
        };
        install(&f, &FakeHub::up(), &o).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let conf = data.join("nats.conf");
        f.system_files.borrow_mut().insert(
            service::system_unit_path(&f, Service::Hub),
            "written by the root step".into(),
        );
        // The installer's last step ran.
        let mut reg = Registry::load(&f, &data).unwrap();
        reg.installing = None;
        reg.save(&f, &data).unwrap();
        // A directory where the pid file should be: it exists and cannot be read.
        std::fs::create_dir_all(crate::nats::pid_path(&data.join("nats"))).unwrap();
        let err = user_add(&f, &FakeHub::up(), "a", Role::Seat, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not applied"), "{err}");
        assert!(
            err.contains("sudo systemctl restart hgl-ai-hub.service"),
            "{err}"
        );
        assert!(err.contains("nats.pid"), "the cause: {err}");
        assert!(
            std::fs::read_to_string(&conf)
                .unwrap()
                .contains("# a (seat)")
        );

        // A dry run: nothing written, the preview succeeds and says what is needed.
        let before = std::fs::read_to_string(&conf).unwrap();
        let added = user_add(
            &DryRun::new(&f),
            &FakeHub::up(),
            "b",
            Role::Seat,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(!added.hub_restarted);
        assert_eq!(
            std::fs::read_to_string(&conf).unwrap(),
            before,
            "nothing written"
        );
        let out = f.output();
        assert!(out.contains("would write"), "{out}");
        assert!(
            out.contains("the hub would need a restart to apply the change: sudo systemctl restart hgl-ai-hub.service"),
            "{out}"
        );
        assert!(!out.contains("is written"), "{out}");

        // A user install whose service manager fails the restart.
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        install(&f, &FakeHub::up(), &ServerOpts::default())
            .await
            .unwrap();
        f.on(
            |c| match (c.program.as_str(), c.args.iter().any(|a| a == "restart")) {
                ("id", _) => Output::success("1000\n"),
                ("systemctl", true) => Output::failure(1, "Job for hgl-ai-hub.service failed"),
                _ => Output::success(""),
            },
        );
        let err = user_add(&f, &FakeHub::up(), "c", Role::Seat, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("did not restart") && err.contains("not applied"),
            "{err}"
        );
        assert!(
            err.contains("systemctl --user restart hgl-ai-hub.service"),
            "{err}"
        );
        assert!(err.contains("failed"), "the cause: {err}");
        // A dry run of the same: it would restart.
        let added = user_add(
            &DryRun::new(&f),
            &FakeHub::up(),
            "d",
            Role::Seat,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(!added.hub_restarted);
        assert!(
            f.output().contains("would restart the hub"),
            "{}",
            f.output()
        );
    }

    #[tokio::test]
    async fn rotation_pins_the_registry_key_and_confirmed_sequence() {
        let d = tempfile::tempdir().unwrap();
        let sys = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&sys, &hub, &ServerOpts::default()).await.unwrap();
        let add = |rotate| user_add(&sys, &hub, "release", Role::ControllerBridge, None, rotate);
        let path = add(false).await.unwrap().cred.unwrap();
        let original = cred_key(&sys, &path).unwrap();
        let pin = hgl_ai_bus::release_pin_path(&path);
        assert!(!pin.exists());
        std::fs::write(&path, "untrusted").unwrap();
        add(true).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&pin).unwrap(),
            format!("{original} 112\n")
        );
        assert_ne!(cred_key(&sys, &path).unwrap(), original);
    }

    #[tokio::test]
    async fn release_rotation_rejects_external_issuance_before_changing_files() {
        let d = tempfile::tempdir().unwrap();
        let sys = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let cfg = install(&sys, &hub, &ServerOpts::default()).await.unwrap();
        let data = sys.env.expand(&cfg.paths.data_dir);
        let role = Role::ControllerBridge;
        let path = user_add(&sys, &hub, "release", role, None, false)
            .await
            .unwrap()
            .cred
            .unwrap();
        let reg = Registry::load(&sys, &data).unwrap();
        let public = nkeys::KeyPair::new_user().public_key();
        let err = user_add(&sys, &hub, "release", role, Some(&public), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--nkey"));
        assert_eq!(Registry::load(&sys, &data).unwrap(), reg);
        assert_eq!(
            cred_key(&sys, &path).unwrap(),
            reg.get("release").unwrap().nkey
        );
        assert!(!rotation::staged(&path).exists());
    }

    #[tokio::test]
    async fn apply_resumes_release_rotation_through_every_publication_boundary() {
        let d = tempfile::tempdir().unwrap();
        let sys = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let cfg = install(&sys, &hub, &ServerOpts::default()).await.unwrap();
        let data = sys.env.expand(&cfg.paths.data_dir);
        let registry = || Registry::load(&sys, &data).unwrap();
        let add = |rotate| user_add(&sys, &hub, "release", Role::ControllerBridge, None, rotate);
        let path = add(false).await.unwrap().cred.unwrap();
        let pin = hgl_ai_bus::release_pin_path(&path);
        let next = rotation::staged(&path);
        let old = cred_key(&sys, &path).unwrap();
        sys.serves.set(false);
        assert!(
            add(true)
                .await
                .unwrap_err()
                .to_string()
                .contains("user apply")
        );
        let pending = registry();
        let rotation = pending.release_rotation.as_ref().unwrap();
        assert_eq!(rotation.predecessor, old);
        assert_eq!(rotation.through, None);
        let new = pending.get("release").unwrap().nkey.clone();
        assert_ne!(new, old);
        assert_eq!(cred_key(&sys, &next).unwrap(), new);
        assert_eq!(cred_key(&sys, &path).unwrap(), old);
        assert!(!pin.exists());

        // A retry or a removal must not discard the predecessor or the staged seed.
        assert!(
            add(true)
                .await
                .unwrap_err()
                .to_string()
                .contains("user apply")
        );
        assert!(user_remove(&sys, "release").is_err());
        assert_eq!(registry(), pending);
        assert_eq!(cred_key(&sys, &next).unwrap(), new);
        sys.serves.set(true);
        let down = FakeHub::down();
        assert!(user_apply(&sys, &down, None).await.is_err());
        assert_eq!(registry(), pending);
        assert!(!pin.exists());

        // Fail the pin rename after the confirmed cutoff has been persisted.
        std::fs::create_dir(&pin).unwrap();
        assert!(user_apply(&sys, &hub, None).await.is_err());
        let bounded = registry();
        assert_eq!(
            bounded.release_rotation.as_ref().unwrap().through,
            Some(112)
        );
        assert_eq!(cred_key(&sys, &path).unwrap(), old);
        std::fs::remove_dir(&pin).unwrap();

        // Force a stop after pin publication but before credential promotion.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let expected = format!("{old} 112\n");
        assert!(user_apply(&sys, &down, None).await.is_err());
        assert_eq!(std::fs::read_to_string(&pin).unwrap(), expected);
        assert_eq!(registry(), bounded);
        std::fs::remove_dir(&path).unwrap();
        user_apply(&sys, &down, None).await.unwrap();
        assert!(registry().release_rotation.is_none());
        assert_eq!(cred_key(&sys, &path).unwrap(), new);
        assert!(!next.exists());

        // Recreate a crash between credential promotion and clearing the marker.
        bounded.save(&sys, &data).unwrap();
        user_apply(&sys, &down, None).await.unwrap();
        user_apply(&sys, &down, None).await.unwrap();
        assert!(registry().release_rotation.is_none());
        assert_eq!(cred_key(&sys, &path).unwrap(), new);
        assert_eq!(std::fs::read_to_string(&pin).unwrap(), expected);
        assert_eq!(down.calls.borrow().as_slice(), ["state_sequence"]);
    }

    #[tokio::test]
    async fn privileged_users_report_the_recipient_account_rule() {
        let dir = tempfile::tempdir().unwrap();
        let sys = fake(dir.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&sys, &hub, &ServerOpts::default()).await.unwrap();
        let seat = hgl_ai_proto::Seat::new("leader").unwrap();
        assert!(
            user_add_for_seat(&sys, &hub, "worker", Role::Seat, None, false, Some(&seat))
                .await
                .unwrap_err()
                .to_string()
                .contains("--seat")
        );
        for rotate in [false, true] {
            let issued = user_add_for_seat(
                &sys,
                &hub,
                "writer",
                Role::Controller,
                None,
                rotate,
                Some(&seat),
            )
            .await
            .unwrap();
            let cred = token::read_credential(&sys, &issued.cred.unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(cred.seat(), Some(&seat));
        }
        let key = nkeys::KeyPair::new_user().public_key();
        user_add(&sys, &hub, "restart", Role::HostRestart, Some(&key), false)
            .await
            .unwrap();
        let text = sys.output();
        for role in ["controller", "host-restart"] {
            assert!(text.contains(&format!("config check FILE --credential-role {role}")));
        }
        assert!(text.contains("--credential-role controller --seat leader"));
        assert!(text.contains("must have no seats"));
    }

    #[tokio::test]
    async fn forge_adaptor_user_keeps_its_private_credential_across_install() {
        let dir = tempfile::tempdir().unwrap();
        let sys = fake(dir.path(), Os::Linux);
        let hub = FakeHub::up();
        let opts = ServerOpts::default();
        let cfg = install(&sys, &hub, &opts).await.unwrap();
        let role = "forge-adaptor".parse().unwrap();
        let added = user_add(&sys, &hub, "forge-adaptor", role, None, false)
            .await
            .unwrap();
        let path = added.cred.unwrap();
        let Some(hgl_ai_bus::Credential::Nkey { seed, .. }) =
            token::read_credential(&sys, &path).unwrap()
        else {
            panic!("expected an issued NKey");
        };
        let data = sys.env.expand(&cfg.paths.data_dir);
        let registry = Registry::load(&sys, &data).unwrap();
        let user = registry.get("forge-adaptor").unwrap();
        assert_eq!(user.role, Role::ForgeAdaptor);
        assert_eq!(
            nkeys::KeyPair::from_seed(&seed).unwrap().public_key(),
            user.nkey
        );

        install(&sys, &hub, &opts).await.unwrap();
        assert_eq!(Registry::load(&sys, &data).unwrap(), registry);
        assert_eq!(cred_key(&sys, &path).as_ref(), Some(&user.nkey));
        assert_eq!(sys.mode(&path).unwrap(), 0o600);
        for rendered in [
            sys.output(),
            sys.read_to_string(&data.join("nats.conf")).unwrap(),
            sys.read_to_string(&users::registry_path(&data)).unwrap(),
            users::render_accounts(&registry),
        ] {
            assert!(!rendered.contains(&seed), "credential seed was exposed");
        }
    }

    #[tokio::test]
    async fn adding_a_host_preserves_the_existing_account_layout() {
        let d = tempfile::tempdir().unwrap();
        let sys = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let cfg = install(&sys, &hub, &ServerOpts::default()).await.unwrap();
        let data = sys.env.expand(&cfg.paths.data_dir);
        let conf = data.join("nats.conf");
        let reg = Registry::load(&sys, &data).unwrap();
        sys.write(&conf, users::render_accounts(&reg).as_bytes(), token::MODE)
            .unwrap();
        user_add(&sys, &hub, "lab-host", Role::Host, None, false)
            .await
            .unwrap();
        let reg = Registry::load(&sys, &data).unwrap();
        let text = sys.read_to_string(&conf).unwrap();
        let audit = users::audit(&text, &reg).unwrap();
        assert_eq!(audit.layout, users::Layout::Accounts);
        assert!(audit.problems.is_empty(), "{audit:?}");
        assert!(text.contains("HGL_ORDERS.host-lab"));
    }

    #[tokio::test]
    async fn users_are_added_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let before = f.runs().len();
        let added = user_add(&f, &hub, "build-1", Role::Seat, None, false)
            .await
            .unwrap();
        assert!(added.hub_restarted);
        let cred = added.cred.unwrap();
        assert_eq!(f.mode(&cred).unwrap(), 0o600);
        let c = token::read_credential(&f, &cred).unwrap().unwrap();
        assert_eq!(c.describe(), "hub user build-1 (seat)");
        let conf =
            std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        assert!(conf.contains("# build-1 (seat)"));
        assert_eq!(
            f.runs()[before..],
            ["systemctl --user restart hgl-ai-hub.service"],
            "no pid file yet: a restart"
        );
        // With the hub's pid file, a reload instead: connections stay.
        let store = f.env.home.join(".local/share/hgl-ai/nats");
        std::fs::write(crate::nats::pid_path(&store), "4242\n").unwrap();
        let conf = f.env.home.join(".local/share/hgl-ai/nats.conf");
        f.procs.borrow_mut().insert(
            4242,
            crate::sys::Identity {
                exe: "/usr/bin/nats-server".into(),
                args: vec!["nats-server".into(), "-c".into(), conf.into()],
            },
        );
        f.on(
            |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", _) => Output::success("1000\n"),
                _ => Output::success(""),
            },
        );
        let before = f.runs().len();
        user_add(&f, &hub, "build-2", Role::Seat, None, false)
            .await
            .unwrap();
        assert_eq!(
            f.runs()[before..],
            [format!("signal {} 4242", libc::SIGHUP)]
        );
        assert!(
            f.output()
                .contains("reloaded with the new users (connections kept)")
        );
        // A stale pid file (no such process): a restart, not a failure.
        f.procs.borrow_mut().clear();
        let before = f.runs().len();
        user_add(&f, &hub, "build-3", Role::Seat, None, false)
            .await
            .unwrap();
        assert_eq!(
            f.runs()[before..],
            ["systemctl --user restart hgl-ai-hub.service"]
        );
        assert!(
            user_add(&f, &hub, "build-1", Role::Seat, None, false)
                .await
                .is_err(),
            "exists"
        );
        let key = user_list(&f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == "build-1")
            .unwrap()
            .nkey;
        user_add(&f, &hub, "build-1", Role::Seat, None, true)
            .await
            .unwrap();
        let rotated = user_list(&f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == "build-1")
            .unwrap()
            .nkey;
        assert_ne!(key, rotated);
        assert!(user_remove(&f, "build-1").unwrap());
        assert!(!cred.exists());
        // A host that made its own key: only its public key is registered.
        let kp = nkeys::KeyPair::new_user();
        let by_key = user_add(
            &f,
            &hub,
            "host-2",
            Role::Seat,
            Some(&kp.public_key()),
            false,
        )
        .await
        .unwrap();
        assert!(by_key.cred.is_none());
        assert!(!users::cred_path(&f.env.config_dir(), "host-2").exists());
        let conf =
            std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        // Its inbox is its key's, so its bare seed finds it (hgl-ai#111).
        assert!(conf.contains(&format!(
            "{{ nkey: \"{k}\", permissions: {{ publish: $SEAT_PUBLISH, subscribe: {{ allow: [\"_INBOX.{k}.>\"] }} }} }}  # host-2 (seat)",
            k = kp.public_key()
        )));
        assert!(f.output().contains(&users::fingerprint(&kp.public_key())));
        assert!(!user_remove(&f, "build-1").unwrap());
        let conf =
            std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        assert!(!conf.contains("build-1"));

        let g = fake(&d.path().join("other"), Os::Linux);
        assert!(
            user_add(&g, &FakeHub::up(), "x", Role::Seat, None, false)
                .await
                .is_err(),
            "not a hub host"
        );
    }

    /// The registry's key of `name`, and whether the hub's file grants it.
    fn key_of(f: &Fake, name: &str) -> String {
        user_list(f)
            .unwrap()
            .into_iter()
            .find(|u| u.name == name)
            .unwrap()
            .nkey
    }

    fn served(f: &Fake, key: &str) -> bool {
        std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf"))
            .unwrap()
            .contains(key)
    }

    fn pending(f: &Fake) -> Vec<String> {
        let data = f.env.home.join(".local/share/hgl-ai");
        Registry::load(f, &data)
            .unwrap()
            .revoking
            .into_iter()
            .map(|r| r.name)
            .collect()
    }

    fn set_auth(f: &Fake, auth: HubAuth) {
        let mut cfg = load_config(f, &f.env).unwrap().unwrap();
        cfg.server.as_mut().unwrap().auth = auth;
        save_config(f, &f.env, &cfg).unwrap();
    }

    /// hgl-ai#1623: a removal stopped right after the registry save, or one the hub did not
    /// take, stays pending; a rerun finishes it.
    #[tokio::test]
    async fn an_interrupted_revocation_is_finished_by_a_rerun() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let cred = user_add(&f, &hub, "gone", Role::Seat, None, false)
            .await
            .unwrap()
            .cred
            .unwrap();
        let key = key_of(&f, "gone");
        assert!(served(&f, &key));

        // Stopped right after the save: the credential cannot be removed.
        std::fs::remove_file(&cred).unwrap();
        std::fs::create_dir_all(cred.join("held")).unwrap();
        assert!(user_remove(&f, "gone").is_err());
        let reg = Registry::load(&f, &data).unwrap();
        assert!(reg.get("gone").is_none());
        assert_eq!(
            reg.revoking,
            [users::Revoked {
                name: "gone".into(),
                nkey: key.clone()
            }]
        );
        assert!(served(&f, &key), "the hub still takes the old key");

        std::fs::remove_dir_all(&cred).unwrap();
        std::fs::write(&cred, "stale copy").unwrap();
        assert!(user_remove(&f, "gone").unwrap(), "the rerun finishes it");
        assert!(f.output().contains("finishing its unconfirmed removal"));
        assert!(!cred.exists());
        assert!(!served(&f, &key));
        assert!(pending(&f).is_empty());
        assert!(!user_remove(&f, "gone").unwrap(), "nothing left to do");

        // The hub does not take the new file: pending, and the error names the command
        // that finishes it without removing anyone.
        user_add(&f, &hub, "b", Role::Seat, None, false)
            .await
            .unwrap();
        let key = key_of(&f, "b");
        f.serves.set(false);
        let err = user_remove(&f, "b").unwrap_err().to_string();
        assert!(err.contains("not applied"), "{err}");
        assert!(
            err.contains("`hgl-ai server user apply` finishes it"),
            "{err}"
        );
        assert_eq!(pending(&f), ["b"]);
        f.serves.set(true);
        assert!(user_remove(&f, "b").unwrap());
        assert!(!served(&f, &key));
        assert!(pending(&f).is_empty());

        // Any change the hub confirms serving confirms the pending removal too.
        user_add(&f, &hub, "c", Role::Seat, None, false)
            .await
            .unwrap();
        f.serves.set(false);
        assert!(user_remove(&f, "c").is_err());
        f.serves.set(true);
        user_add(&f, &hub, "d", Role::Seat, None, false)
            .await
            .unwrap();
        assert!(pending(&f).is_empty());
    }

    /// hgl-ai#1623, round 1: another writer that finishes a pending removal also removes
    /// its leftover credential, and a name used again keeps its new user and credential.
    #[tokio::test]
    async fn pending_removals_are_bound_to_the_key_they_revoke() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let cdir = f.env.config_dir();

        // Removal of `a` stopped after its save, before its credential went; `b` is added.
        let a_cred = user_add(&f, &hub, "a", Role::Seat, None, false)
            .await
            .unwrap()
            .cred
            .unwrap();
        let a = key_of(&f, "a");
        let mut reg = Registry::load(&f, &data).unwrap();
        reg.remove("a");
        reg.revoke("a", &a);
        reg.save(&f, &data).unwrap();
        user_add(&f, &hub, "b", Role::Seat, None, false)
            .await
            .unwrap();
        assert!(!a_cred.exists(), "the other writer finished a's removal");
        assert!(!served(&f, &a));
        assert!(pending(&f).is_empty());

        // `x` is removed and added again while the hub takes neither.
        user_add(&f, &hub, "x", Role::Seat, None, false)
            .await
            .unwrap();
        let old = key_of(&f, "x");
        f.serves.set(false);
        assert!(user_remove(&f, "x").is_err());
        assert!(
            user_add(&f, &hub, "x", Role::Seat, None, false)
                .await
                .is_err()
        );
        let new = key_of(&f, "x");
        assert_ne!(old, new);
        assert_eq!(pending(&f), ["x"]);
        f.serves.set(true);
        user_apply(&f, &FakeHub::up(), None).await.unwrap();
        assert!(pending(&f).is_empty());
        assert_eq!(key_of(&f, "x"), new, "the new user stays");
        let x_cred = users::cred_path(&cdir, "x");
        assert_eq!(
            cred_key(&f, &x_cred),
            Some(new.clone()),
            "with its credential"
        );
        assert!(served(&f, &new) && !served(&f, &old));

        // A reinstall issues a pending service user again: `apply` keeps the new one.
        let old = key_of(&f, SCHEDULER_USER);
        f.serves.set(false);
        assert!(user_remove(&f, SCHEDULER_USER).is_err());
        f.serves.set(true);
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        assert!(
            f.output()
                .contains("is not confirmed yet; `hgl-ai server user apply` finishes it")
        );
        let new = key_of(&f, SCHEDULER_USER);
        assert_ne!(old, new);
        user_apply(&f, &FakeHub::up(), None).await.unwrap();
        assert!(pending(&f).is_empty());
        assert_eq!(key_of(&f, SCHEDULER_USER), new);
        assert_eq!(
            cred_key(&f, &users::cred_path(&cdir, SCHEDULER_USER)),
            Some(new.clone())
        );
        assert!(served(&f, &new) && !served(&f, &old));
    }

    /// hgl-ai#2371: apply reports the registry it made the hub serve, as left under
    /// its lock (the pending removal finished); a run that applies nothing reports none.
    #[tokio::test]
    async fn apply_reports_the_served_registry_digest() {
        use sha2::Digest as _;
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let file = users::registry_path(&f.env.home.join(".local/share/hgl-ai"));
        user_add(&f, &hub, "x", Role::Seat, None, false)
            .await
            .unwrap();
        f.serves.set(false);
        assert!(user_remove(&f, "x").is_err());
        let unserved = f.read(&file).unwrap();
        f.serves.set(true);
        let digest = user_apply(&f, &hub, None).await.unwrap().expect("applied");
        let served = f.read(&file).unwrap();
        assert_ne!(served, unserved, "the apply finished the removal");
        assert_eq!(digest, hex::encode(sha2::Sha256::digest(&served)));
        assert_eq!(
            user_apply(&DryRun::new(&f), &hub, None).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn no_change_apply_bootstraps_and_repairs_the_public_review_view() {
        let dir = tempfile::tempdir().unwrap();
        let f = fake(dir.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        user_add(&f, &hub, "a", Role::Seat, None, false)
            .await
            .unwrap();
        let key = key_of(&f, "a");
        let readers = f.env.home.join(".local/share/hgl-ai/review-authority");
        f.mkdir(&readers).unwrap();
        for _ in 0..2 {
            assert!(Registry::load(&f, &readers).unwrap().users.is_empty());
            user_apply(&f, &hub, None).await.unwrap();
            assert_eq!(
                Registry::load(&f, &readers).unwrap().get("a").unwrap().nkey,
                key
            );
            f.write(&users::registry_path(&readers), b"user = []\n", 0o644)
                .unwrap();
        }
    }

    /// hgl-ai#1624: every registry writer holds one lock from the load through the hub
    /// serving the result, so a change overlapping another waits for it instead of saving
    /// a stale copy; both changes hold in the hub's file.
    #[tokio::test]
    async fn registry_writers_take_turns_and_both_changes_hold() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        user_add(&f, &hub, "a", Role::Seat, None, false)
            .await
            .unwrap();
        let a = key_of(&f, "a");

        // Another process holds the lock: each writer waits, then gives up untouched.
        let before = Registry::load(&f, &data).unwrap();
        let held = lock_registry(&f, &data).unwrap();
        let waits = (REGISTRY_WAIT.as_secs() / REGISTRY_POLL.as_secs()) as u32;
        let busy = "another hub-user change still holds";
        let err = user_add(&f, &hub, "x", Role::Seat, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(busy), "{err}");
        assert_eq!(f.slept.get(), waits);
        for err in [
            user_remove(&f, "a").unwrap_err(),
            user_apply(&f, &FakeHub::up(), None).await.unwrap_err(),
            install(&f, &hub, &ServerOpts::default()).await.unwrap_err(),
            uninstall(&f, true).unwrap_err(),
        ] {
            assert!(err.to_string().contains(busy), "{err}");
        }
        // A token hub's install takes it too: moving to users writes the registry.
        set_auth(&f, HubAuth::Token);
        let err = install(&f, &hub, &ServerOpts::default()).await.unwrap_err();
        assert!(err.to_string().contains(busy), "{err}");
        set_auth(&f, HubAuth::Users);
        assert_eq!(Registry::load(&f, &data).unwrap(), before);
        assert!(f.output().contains("waiting for another hub-user change"));
        drop(held);

        // A remove of `a` starts while an add of `b` reloads the hub: it waits for the add.
        let mut g = fake(d.path(), Os::Linux);
        g.held_locks = f.held_locks.clone();
        let during = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = during.clone();
        f.on(move |c| {
            if c.program == "systemctl" && seen.borrow().is_none() {
                *seen.borrow_mut() = Some(user_remove(&g, "a").map_err(|e| e.to_string()));
            }
            match c.program.as_str() {
                "id" => Output::success("1000\n"),
                _ => Output::success(""),
            }
        });
        user_add(&f, &hub, "b", Role::Seat, None, false)
            .await
            .unwrap();
        let err = during.borrow_mut().take().unwrap().unwrap_err();
        assert!(err.contains(busy), "{err}");
        assert!(user_remove(&f, "a").unwrap(), "once the add is done");
        let b = key_of(&f, "b");
        assert!(served(&f, &b), "the add holds");
        assert!(!served(&f, &a), "the removal holds");
        let reg = Registry::load(&f, &data).unwrap();
        assert!(reg.get("a").is_none() && reg.get("b").is_some());
        assert!(reg.revoking.is_empty());
    }

    /// hgl-ai#1624, round 1: a writer reads the configuration once it holds the lock. A
    /// removal that waited out a move to users reloads the hub; one that waited out an
    /// uninstall refuses instead of saving its registry again.
    #[tokio::test]
    async fn a_waiting_writer_acts_on_what_the_last_writer_left() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        user_add(&f, &hub, "staged", Role::Seat, None, false)
            .await
            .unwrap();
        let staged = key_of(&f, "staged");

        // The configuration says token while another writer holds the lock; that writer
        // moves the hub to users and lets go.
        set_auth(&f, HubAuth::Token);
        let held = std::rc::Rc::new(std::cell::RefCell::new(Some(
            lock_registry(&f, &data).unwrap(),
        )));
        let mut g = fake(d.path(), Os::Linux);
        g.held_locks = f.held_locks.clone();
        let g = std::rc::Rc::new(g);
        let (h, gg) = (held.clone(), g.clone());
        *f.on_sleep.borrow_mut() = Some(Box::new(move || {
            if h.borrow_mut().take().is_some() {
                set_auth(&gg, HubAuth::Users);
            }
        }));
        let probes = f.queries().len();
        assert!(user_remove(&f, "staged").unwrap());
        assert!(
            !f.output()
                .contains("the hub still takes its single shared token"),
            "{}",
            f.output()
        );
        assert!(f.queries().len() > probes, "the hub was asked to serve it");
        assert!(!served(&f, &staged));
        assert!(pending(&f).is_empty());

        // An add waits while another process uninstalls with --purge.
        user_add(&f, &hub, "kept", Role::Seat, None, false)
            .await
            .unwrap();
        *held.borrow_mut() = Some(lock_registry(&f, &data).unwrap());
        let (h, gg) = (held.clone(), g.clone());
        *f.on_sleep.borrow_mut() = Some(Box::new(move || {
            if h.borrow_mut().take().is_some() {
                uninstall(&*gg, true).unwrap();
            }
        }));
        let err = user_add(&f, &hub, "late", Role::Seat, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("this host runs no hub"), "{err}");
        assert!(
            !users::registry_path(&data).exists(),
            "the purged registry is not saved again"
        );
    }

    /// hgl-ai#1623, round 2: a move to users stopped between its writes leaves the
    /// configuration naming users, so the next writer publishes and confirms; a
    /// configuration that says token keeps every pending removal.
    #[tokio::test]
    async fn a_move_to_users_stopped_between_its_writes_is_finished_by_the_next_writer() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let home = f.env.home.clone();
        std::fs::create_dir_all(home.join(".config/hgl-ai")).unwrap();
        std::fs::write(
            home.join(".config/hgl-ai/config.toml"),
            "host = \"hub\"\n[server]\nlisten = \"192.0.2.10\"\nport = 4222\nstore_dir = \"~/.local/share/hgl-ai/nats\"\nnats_version = \"2.15.3\"\n",
        )
        .unwrap();
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let conf = home.join(".local/share/hgl-ai/nats.conf");
        let token_conf = std::fs::read_to_string(&conf).unwrap();
        assert!(token_conf.contains("token: "));

        // `install --users` stops after the configuration, before nats.conf.
        std::fs::remove_file(&conf).unwrap();
        std::fs::create_dir_all(conf.join("held")).unwrap();
        let users = ServerOpts {
            users: true,
            ..ServerOpts::default()
        };
        assert!(install(&f, &hub, &users).await.is_err());
        let cfg = load_config(&f, &f.env).unwrap().unwrap();
        assert_eq!(cfg.server.unwrap().auth, HubAuth::Users);
        std::fs::remove_dir_all(&conf).unwrap();
        std::fs::write(&conf, &token_conf).unwrap();

        let key = key_of(&f, SCHEDULER_USER);
        assert!(user_remove(&f, SCHEDULER_USER).unwrap());
        assert!(!served(&f, "token: "), "the users' file is published");
        assert!(!served(&f, &key));
        assert!(pending(&f).is_empty(), "the hub confirmed it");

        // The configuration says token, yet nats.conf serves users: nothing confirms.
        user_add(&f, &hub, "staged", Role::Seat, None, false)
            .await
            .unwrap();
        let staged = key_of(&f, "staged");
        set_auth(&f, HubAuth::Token);
        assert!(user_remove(&f, "staged").unwrap());
        user_apply(&f, &FakeHub::up(), None).await.unwrap();
        assert_eq!(pending(&f), ["staged"]);
        assert!(
            f.output()
                .contains("stay pending until the hub serves hub users")
        );
        set_auth(&f, HubAuth::Users);
        user_apply(&f, &FakeHub::up(), None).await.unwrap();
        assert!(pending(&f).is_empty());
        assert!(!served(&f, &staged));
    }

    /// hgl-ai#1623, round 2: a key whose removal is not finished cannot be registered
    /// again, under any name, until `apply` finishes it.
    #[tokio::test]
    async fn a_key_pending_removal_is_not_registered_again() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let cred = user_add(&f, &hub, "a", Role::Seat, None, false)
            .await
            .unwrap()
            .cred
            .unwrap();
        let a = key_of(&f, "a");
        // Stopped after the save of a's removal.
        let mut reg = Registry::load(&f, &data).unwrap();
        reg.remove("a");
        reg.revoke("a", &a);
        reg.save(&f, &data).unwrap();
        for name in ["b", "a"] {
            let err = user_add(&f, &hub, name, Role::Seat, Some(&a), false)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("removal from hub user a is not finished"),
                "{err}"
            );
        }
        assert_eq!(pending(&f), ["a"]);
        assert!(cred.exists());
        user_apply(&f, &FakeHub::up(), None).await.unwrap();
        assert!(!cred.exists(), "the file holding its seed is gone first");
        user_add(&f, &hub, "b", Role::Seat, Some(&a), false)
            .await
            .unwrap();
        assert!(served(&f, &a));
    }

    /// hgl-ai#1623, round 2: a users hub whose registry is gone keeps its nats.conf; no
    /// writer renders an empty one.
    #[tokio::test]
    async fn a_users_hub_without_its_registry_keeps_nats_conf() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let conf = data.join("nats.conf");
        let before = std::fs::read_to_string(&conf).unwrap();
        std::fs::remove_file(users::registry_path(&data)).unwrap();
        let errs = [
            user_apply(&f, &FakeHub::up(), None).await.unwrap_err(),
            user_add(&f, &hub, "x", Role::Seat, None, false)
                .await
                .unwrap_err(),
            user_remove(&f, SCHEDULER_USER).unwrap_err(),
        ];
        for e in errs {
            assert!(e.to_string().contains("no hub-user registry"), "{e}");
        }
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), before);
        assert!(!users::registry_path(&data).exists());
    }

    /// hgl-ai#1624, round 2: the hub's own provisioning at start takes the registry lock:
    /// it waits for a writer that restarted it, and a writer waits for it.
    #[tokio::test(start_paused = true)]
    async fn the_hubs_start_provisions_under_the_registry_lock() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        install(&f, &FakeHub::up(), &ServerOpts::default())
            .await
            .unwrap();
        let cfg = load_config(&f, &f.env).unwrap().unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let lock = data.join(REGISTRY_LOCK);
        let wait = Duration::from_secs(HUB_WAIT_SECS);
        let provisions = |h: &FakeHub| {
            h.calls
                .borrow()
                .iter()
                .filter(|c| **c == "provision")
                .count()
        };

        // A writer holds the lock across the start: provisioning waits for it.
        let hub = FakeHub::up();
        let held = lock_registry(&f, &data).unwrap();
        let writer = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(provisions(&hub), 0, "not while the writer holds it");
            drop(held);
        };
        let (r, ()) = tokio::join!(provision_locked(&hub, &cfg, &f, wait), writer);
        r.unwrap();
        assert_eq!(provisions(&hub), 1);

        // While provisioning retries, the lock is held: a writer waits for it.
        let down = FakeHub::down();
        let writer = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            f.lock_exclusive(&lock).err().map(|e| e.kind())
        };
        let (r, meanwhile) = tokio::join!(provision_locked(&down, &cfg, &f, wait), writer);
        assert!(r.is_err());
        assert_eq!(meanwhile, Some(std::io::ErrorKind::WouldBlock));
        assert!(f.lock_exclusive(&lock).is_ok(), "released after");

        // Held past the hub's wait: nothing is provisioned.
        let hub = FakeHub::up();
        let held = lock_registry(&f, &data).unwrap();
        let err = provision_locked(&hub, &cfg, &f, wait).await.unwrap_err();
        assert!(err.to_string().contains("through the hub's start"), "{err}");
        assert_eq!(provisions(&hub), 0);
        drop(held);
    }

    /// hgl-ai#1624, round 3: from the end of a system install's server step through `init`
    /// to its last step (`server user apply`), a user change waits: removing the admin
    /// cannot land between the publication and the admin's provisioning.
    #[tokio::test]
    async fn a_user_change_waits_out_the_system_install_handoff() {
        let d = tempfile::tempdir().unwrap();
        let system = |f: &Fake| {
            let data = f.env.home.join(".local/share/hgl-ai");
            f.system_files.borrow_mut().insert(
                service::system_unit_path(f, Service::Hub),
                "written by the root step".into(),
            );
            f.procs.borrow_mut().insert(
                4242,
                crate::sys::Identity {
                    exe: "/usr/bin/nats-server".into(),
                    args: vec![
                        "nats-server".into(),
                        "-c".into(),
                        data.join("nats.conf").into(),
                    ],
                },
            );
        };
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let o = ServerOpts {
            services: false,
            brew: false,
            units: hgl_ai_config::Units::System,
            nats_server: Some(PathBuf::from("/usr/bin/nats-server")),
            handoff: Some("h1".into()),
            ..ServerOpts::default()
        };
        install(&f, &hub, &o).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let admin = users::cred_path(&f.env.config_dir(), "hub-admin");
        assert!(Registry::load(&f, &data).unwrap().installing.is_some());
        // Root starts the hub.
        system(&f);
        std::fs::write(crate::nats::pid_path(&data.join("nats")), "4242\n").unwrap();

        // A removal of the admin waits; `init` provisions with its credential meanwhile.
        // An unrelated `server user apply` does not end the handoff (round 4); the
        // installer's own last step does.
        let mut g = fake(d.path(), Os::Linux);
        g.held_locks = f.held_locks.clone();
        system(&g);
        let waits = std::rc::Rc::new(std::cell::Cell::new(0));
        let (n, a) = (waits.clone(), admin.clone());
        *f.on_sleep.borrow_mut() = Some(Box::new(move || {
            assert!(
                a.exists(),
                "the admin's credential stays through the handoff"
            );
            n.set(n.get() + 1);
            match n.get() {
                2 => {
                    futures::executor::block_on(user_apply(&g, &FakeHub::up(), None)).unwrap();
                }
                3 => {
                    futures::executor::block_on(user_apply(&g, &FakeHub::up(), Some("h1")))
                        .unwrap();
                }
                _ => {}
            }
        }));
        assert!(user_remove(&f, "hub-admin").unwrap());
        assert_eq!(waits.get(), 3);
        assert!(
            f.output()
                .contains("waiting for the system install of this hub to finish")
        );
        assert!(!admin.exists());
        assert!(Registry::load(&f, &data).unwrap().installing.is_none());

        // A handoff that never ends: the change gives up and changes nothing.
        *f.on_sleep.borrow_mut() = None;
        install(&f, &hub, &o).await.unwrap();
        let before = Registry::load(&f, &data).unwrap();
        assert!(before.installing.is_some());
        let err = user_remove(&f, "hub-admin").unwrap_err().to_string();
        assert!(err.contains("has not finished"), "{err}");
        assert!(err.contains("`--take-over-handoff h1`"), "{err}");
        assert_eq!(Registry::load(&f, &data).unwrap(), before);
        assert!(admin.exists());
    }

    /// hgl-ai#1624, round 5: while one system install hands over, another install's
    /// server step is refused (an ID-less one too) and the waiting removal still waits for
    /// the first install's own last step; `--take-over-handoff` replaces a stopped one.
    #[tokio::test]
    async fn a_second_install_cannot_replace_an_active_handoff() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        let step = |id: &str| ServerOpts {
            services: false,
            brew: false,
            units: hgl_ai_config::Units::System,
            nats_server: Some(PathBuf::from("/usr/bin/nats-server")),
            handoff: Some(id.into()),
            ..ServerOpts::default()
        };
        install(&f, &hub, &step("a")).await.unwrap();
        let data = f.env.home.join(".local/share/hgl-ai");
        let admin = users::cred_path(&f.env.config_dir(), "hub-admin");
        let marked = |f: &Fake| Registry::load(f, &data).unwrap().installing;
        let before = std::fs::read(&admin).unwrap();

        // Install B's server step, a replay of A's own (a saved script run twice, round 5),
        // B pinning its own nats-server, and a same-user install: all refused before
        // anything is installed. A's pinned executable and receipt stay as they are.
        let bin = crate::nats::release_path(&data);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "A's nats-server").unwrap();
        std::fs::write(bin.with_extension("sha256"), "A's receipt").unwrap();
        let commands = f.cmds.borrow().len();
        // B's own artifact lock, pinning another release.
        let lock = d.path().join("b-versions.toml");
        std::fs::write(
            &lock,
            format!(
                "artifact_sources = 'b-mirrors.toml'\nnats = '9.9.9'\n[nats_sha256]\n\
                 linux-amd64 = '{}'\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        std::fs::write(
            d.path().join("b-mirrors.toml"),
            "nats_url = 'https://mirror.example/{asset}'\n",
        )
        .unwrap();
        let own_release = ServerOpts {
            nats_server: None,
            artifact_lock: Some(lock.display().to_string()),
            ..step("b")
        };
        for o in [step("b"), step("a"), own_release, ServerOpts::default()] {
            let err = install(&f, &hub, &o).await.unwrap_err().to_string();
            assert!(err.contains("still handing over (handoff a)"), "{err}");
            assert!(err.contains("`--take-over-handoff a`"), "{err}");
        }
        assert_eq!(f.cmds.borrow().len(), commands, "nothing ran");
        assert_eq!(std::fs::read_to_string(&bin).unwrap(), "A's nats-server");
        assert_eq!(
            std::fs::read_to_string(bin.with_extension("sha256")).unwrap(),
            "A's receipt"
        );
        assert_eq!(marked(&f).as_deref(), Some("a"));
        assert_eq!(std::fs::read(&admin).unwrap(), before);

        // Root starts the hub. A removal of the admin waits through B's apply, and goes
        // on only once A's own last step ends the handoff.
        let system = |f: &Fake| {
            f.system_files.borrow_mut().insert(
                service::system_unit_path(f, Service::Hub),
                "written by the root step".into(),
            );
            f.procs.borrow_mut().insert(
                4242,
                crate::sys::Identity {
                    exe: "/usr/bin/nats-server".into(),
                    args: vec![
                        "nats-server".into(),
                        "-c".into(),
                        f.env.home.join(".local/share/hgl-ai/nats.conf").into(),
                    ],
                },
            );
        };
        system(&f);
        std::fs::write(crate::nats::pid_path(&data.join("nats")), "4242\n").unwrap();
        let mut g = fake(d.path(), Os::Linux);
        g.held_locks = f.held_locks.clone();
        system(&g);
        let waits = std::rc::Rc::new(std::cell::Cell::new(0));
        let (n, a) = (waits.clone(), admin.clone());
        *f.on_sleep.borrow_mut() = Some(Box::new(move || {
            assert!(
                a.exists(),
                "the admin's credential stays while A hands over"
            );
            n.set(n.get() + 1);
            match n.get() {
                1 => {
                    // The same saved plan run again meanwhile: its server step is
                    // refused, so it never reaches its own `apply --handoff a`.
                    let replay =
                        futures::executor::block_on(install(&g, &FakeHub::up(), &step("a")));
                    let err = replay.unwrap_err().to_string();
                    assert!(err.contains("still handing over (handoff a)"), "{err}");
                    futures::executor::block_on(user_apply(&g, &FakeHub::up(), Some("b"))).unwrap();
                }
                2 => {
                    futures::executor::block_on(user_apply(&g, &FakeHub::up(), Some("a"))).unwrap();
                }
                _ => {}
            }
        }));
        assert!(user_remove(&f, "hub-admin").unwrap());
        assert_eq!(waits.get(), 2, "B's id ended nothing; A's did");
        assert!(!admin.exists());
        assert_eq!(marked(&f), None);
        *f.on_sleep.borrow_mut() = None;

        // Reusing the ID once its install has finished is fine.
        install(&f, &hub, &step("a")).await.unwrap();
        assert_eq!(marked(&f).as_deref(), Some("a"));
        user_apply(&f, &FakeHub::up(), Some("a")).await.unwrap();
        assert_eq!(marked(&f), None);

        // A stopped install is taken over: the new id holds, the old one no longer ends it.
        install(&f, &hub, &step("c")).await.unwrap();
        let o = ServerOpts {
            take_over_handoff: Some("c".into()),
            ..step("d")
        };
        install(&f, &hub, &o).await.unwrap();
        assert_eq!(marked(&f).as_deref(), Some("d"));
        user_apply(&f, &FakeHub::up(), Some("c")).await.unwrap();
        assert_eq!(marked(&f).as_deref(), Some("d"));
        user_apply(&f, &FakeHub::up(), Some("d")).await.unwrap();
        assert_eq!(marked(&f), None);
    }

    /// hgl-ai#1624, round 3: an install lets the registry go once the hub is provisioned,
    /// but an uninstall still waits for its last unit; purge then leaves none.
    #[tokio::test]
    async fn an_uninstall_waits_for_an_install_to_its_last_unit() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let hub = FakeHub::up();
        install(&f, &hub, &ServerOpts::default()).await.unwrap();

        // A reinstall reaches the scheduler's unit; another process uninstalls.
        let mut g = fake(d.path(), Os::Linux);
        g.held_locks = f.held_locks.clone();
        let during = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = during.clone();
        f.on(move |c| {
            if c.args.iter().any(|a| a.contains("scheduler")) && seen.borrow().is_none() {
                *seen.borrow_mut() = Some(uninstall(&g, true).map_err(|e| e.to_string()));
            }
            match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", _) => Output::success("1000\n"),
                ("loginctl", Some("show-user")) => Output::success("yes\n"),
                _ => Output::success(""),
            }
        });
        install(&f, &hub, &ServerOpts::default()).await.unwrap();
        let err = during
            .borrow_mut()
            .take()
            .expect("a scheduler unit step")
            .unwrap_err();
        assert!(
            err.contains("another hub install or uninstall still holds"),
            "{err}"
        );
        assert!(load_config(&f, &f.env).unwrap().unwrap().server.is_some());

        // Once the install is done, the uninstall runs and no unit stays.
        let units = [
            Service::Hub,
            Service::Coord,
            Service::Scheduler,
            Service::Console,
        ];
        assert!(units.iter().any(|s| service::unit_path(&f, *s).exists()));
        uninstall(&f, true).unwrap();
        for s in units {
            assert!(!service::unit_path(&f, s).exists(), "{s:?}");
        }
    }

    #[tokio::test]
    async fn server_account_renders_its_effective_network_on_reinstall() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let initial = ServerOpts {
            listen: Some("::1".into()),
            port: Some(5129),
            websocket_port: Some(5130),
            console_url: Some("https://console.example.test:9143/".into()),
            console_listen: Some("[::1]:9100".into()),
            websocket_path: Some("/telemetry/view".into()),
            ..Default::default()
        };
        install(&f, &FakeHub::up(), &initial).await.unwrap();
        assert!(f.output().contains("hub: answering on ::1:5129"));
        assert!(
            f.output()
                .contains("client install --hub 'nats://[::1]:5129'")
        );
        // The system installer invokes the server account with --no-services.
        let inner = ServerOpts {
            services: false,
            ..Default::default()
        };
        let cfg = install(&f, &FakeHub::up(), &inner).await.unwrap();
        assert_eq!(cfg.hub.url, "nats://[::1]:5129");
        assert_eq!(cfg.console.unwrap().websocket_path, "/telemetry/view");
        let conf =
            std::fs::read_to_string(f.env.home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        assert!(conf.contains("host: \"::1\"\nport: 5129"));
        assert!(conf.contains("websocket {\n  host: \"127.0.0.1\"\n  port: 5130\n  no_tls: true"));
        assert!(conf.contains("allowed_origins: [\"https://console.example.test:9143\"]"));
        for step in [
            "https://console.example.test:9143/telemetry/view",
            "tailscale serve --bg --https=9143 'http://[::1]:9100'",
            "tailscale serve --bg --https=9143 --set-path /telemetry/view http://127.0.0.1:5130",
        ] {
            assert_eq!(f.output().matches(step).count(), 2, "{step}");
        }
    }

    #[tokio::test]
    async fn console_service_with_its_own_user() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let o = ServerOpts {
            console_url: Some("https://hub.example.com".into()),
            console_users: vec!["owner@example.com=This Dude".into()],
            ..ServerOpts::default()
        };
        let cfg = install(&f, &FakeHub::up(), &o).await.unwrap();
        let c = cfg.console.unwrap();
        assert_eq!(
            (c.url.as_str(), c.users.as_slice()),
            (
                "https://hub.example.com",
                &[hgl_ai_config::User::person(
                    "owner@example.com",
                    "This Dude"
                )][..]
            )
        );
        let home = &f.env.home;
        let unit =
            std::fs::read_to_string(home.join(".config/systemd/user/hgl-ai-console.service"))
                .unwrap();
        assert!(unit.contains("hgl-ai console run"), "{unit}");
        assert!(unit.contains(&format!(
            "Environment=\"HGL_AI_HUB_CREDENTIAL={}\"",
            home.join(".config/hgl-ai/hub-users/console.cred").display()
        )));
        // The page's read-only user, and the hub's WebSocket listener for it.
        assert_eq!(
            c.viewer_credential.as_deref(),
            Some("~/.config/hgl-ai/hub-users/viewer.cred")
        );
        assert_eq!(cfg.server.as_ref().unwrap().websocket_port, Some(4223));
        let conf = std::fs::read_to_string(home.join(".local/share/hgl-ai/nats.conf")).unwrap();
        assert!(
            conf.contains(
                "port: 4223\n  no_tls: true\n  allowed_origins: [\"https://hub.example.com\"]"
            ),
            "{conf}"
        );
        assert!(
            f.output().contains(
                "tailscale serve --bg --https=443 --set-path /nats http://127.0.0.1:4223"
            )
        );
        let o = ServerOpts {
            console: false,
            ..ServerOpts::default()
        };
        let d2 = tempfile::tempdir().unwrap();
        let g = fake(d2.path(), Os::Linux);
        install(&g, &FakeHub::up(), &o).await.unwrap();
        let reg = Registry::load(&g, &g.env.home.join(".local/share/hgl-ai")).unwrap();
        assert!(
            reg.get(CONSOLE_USER).is_none(),
            "--no-console: no console user"
        );
    }

    #[tokio::test]
    async fn dry_run_writes_and_runs_nothing() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let before = files(d.path());
        let hub = FakeHub::up();
        let o = ServerOpts {
            host: Some("hub-1".into()),
            linger: true,
            ..ServerOpts::default()
        };
        install(&DryRun::new(&f), &hub, &o).await.unwrap();
        assert_eq!(files(d.path()), before);
        assert!(f.runs().is_empty());
        assert!(hub.calls.borrow().is_empty());
        let out = f.output();
        assert!(
            out.contains("would write")
                && out.contains("would run: systemctl --user enable hgl-ai-hub.service")
        );
        assert!(out.contains("would run: loginctl enable-linger"));
    }

    #[tokio::test]
    async fn downloads_release_without_nats_or_brew() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let o = ServerOpts {
            coord: false,
            ..ServerOpts::default()
        };
        install(&DryRun::new(&f), &FakeHub::up(), &o).await.unwrap();
        let out = f.output();
        assert!(out.contains("would run: curl -fsSL --retry 3 -o"), "{out}");
        assert!(out.contains("nats-server-v2.15.3-linux-amd64.tar.gz"));
        assert!(out.contains("would verify"));
        assert!(!out.contains("coord"));
    }

    /// The server user's step of a system install uses the `nats-server` the install
    /// chose, and makes no logs in its home: root would open them (hgl-ai#63).
    #[tokio::test]
    async fn server_user_step_uses_the_chosen_nats_server() {
        let d = tempfile::tempdir().unwrap();
        // On this step's PATH first, but the install chose another one.
        let f = fake(d.path(), Os::Linux);
        let o = ServerOpts {
            services: false,
            brew: false,
            units: hgl_ai_config::Units::System,
            nats_server: Some(PathBuf::from("/usr/local/bin/nats-server")),
            ..ServerOpts::default()
        };
        install(&f, &FakeHub::up(), &o).await.unwrap();
        let out = f.output();
        assert!(
            out.contains("nats-server: /usr/local/bin/nats-server (on PATH)"),
            "{out}"
        );
        assert!(f.runs().is_empty(), "nothing downloaded: {:?}", f.runs());
        assert!(!f.env.home.join(".local/share/hgl-ai/logs").exists());

        // Chosen: the pinned release, which is not there yet: it is downloaded.
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        let o = ServerOpts {
            nats_server: Some(nats::release_path(&f.env.home.join(".local/share/hgl-ai"))),
            ..o
        };
        install(&DryRun::new(&f), &FakeHub::up(), &o).await.unwrap();
        let out = f.output();
        assert!(
            out.contains("nats-server-v2.15.3-linux-amd64.tar.gz"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn hub_that_never_answers_fails() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        f.ports_open.set(false);
        let hub = FakeHub::up();
        let o = ServerOpts {
            wait: Duration::ZERO,
            ..ServerOpts::default()
        };
        let err = install(&f, &hub, &o).await.unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
        assert!(
            hub.calls.borrow().is_empty(),
            "no provisioning without a hub"
        );
    }

    #[tokio::test]
    async fn macos_uses_launch_agents() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::MacOs);
        install(&f, &FakeHub::up(), &ServerOpts::default())
            .await
            .unwrap();
        let agents = f.env.home.join("Library/LaunchAgents");
        assert!(agents.join("io.github.hhenson.hgl-ai.hub.plist").exists());
        assert!(agents.join("io.github.hhenson.hgl-ai.coord.plist").exists());
        assert!(
            f.runs()
                .iter()
                .any(|r| r == "launchctl kickstart -k gui/1000/io.github.hhenson.hgl-ai.hub")
        );
        assert!(!f.output().contains("lingering"));
    }

    #[tokio::test]
    async fn status_and_uninstall() {
        let d = tempfile::tempdir().unwrap();
        let f = fake(d.path(), Os::Linux);
        install(&f, &FakeHub::up(), &ServerOpts::default())
            .await
            .unwrap();
        f.on(|c| {
            if c.args.contains(&"is-active".to_string()) {
                Output::success("active\n")
            } else {
                Output::success("")
            }
        });
        assert!(status(&f).unwrap());
        let store = f.env.home.join(".local/share/hgl-ai/nats");
        std::fs::write(store.join("data"), "x").unwrap();

        uninstall(&f, false).unwrap();
        let home = &f.env.home;
        assert!(
            !home
                .join(".config/systemd/user/hgl-ai-hub.service")
                .exists()
        );
        assert!(!home.join(".local/share/hgl-ai/nats.conf").exists());
        assert!(store.join("data").exists(), "store kept");
        assert!(home.join(".config/hgl-ai/hub.token").exists(), "token kept");
        assert!(load_config(&f, &f.env).unwrap().unwrap().server.is_none());
        assert!(!status(&f).unwrap());

        uninstall(&f, true).unwrap();
        assert!(!store.exists(), "store purged");
    }
}
