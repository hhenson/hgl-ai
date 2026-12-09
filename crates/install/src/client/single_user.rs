//! An attended macOS client. launchd owns the login items, while all runtime
//! state and credentials belong to a separate stack below the login home.
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_config::Config;

use super::ClientOpts;
use crate::service::{self, Service, Spec};
use crate::{Cmd, Os, Result, System, other};

pub const STATE: &str = ".hgl-ai-single-user";
// Exact owner-run revision from #404, required again after every executable upgrade.
const PROFILE_REVISION: &str = "bcfd2cbfb80188a1e90ce338ffbe2246fae8f01a";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const ROLES: [Service; 2] = [Service::Bridge, Service::Builder];

mod credentials;
mod files;
pub(crate) use credentials::check_credentials;
pub(crate) use credentials::hub_key;
use files::{directory, private_file};

fn state(sys: &dyn System) -> PathBuf {
    sys.env().home.join(STATE)
}

/// Doctor uses the installed stack even if the caller's default configuration
/// still describes an older client. Fail closed during an incomplete install.
pub(crate) fn installed_config(sys: &dyn System) -> Result<Config> {
    let dir = directory(&state(sys), false)?;
    let bytes = files::read_at(&dir, "config.toml", MAX_CONFIG_BYTES)?;
    let config: Config = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .filter(|c: &Config| c.single_user.is_some())
        .ok_or_else(|| other("invalid private stack configuration"))?;
    config.validate()?;
    Ok(config)
}

fn paths(root: &Path, role: Service) -> (PathBuf, PathBuf) {
    let home = root.join(if role == Service::Builder {
        "builder-home"
    } else {
        "cli-home"
    });
    let key = root.join(if role == Service::Builder {
        "builder.nk"
    } else {
        "seat.nk"
    });
    (home, key)
}

fn job(sys: &dyn System, root: &Path, role: Service) -> Spec {
    let (home, key) = paths(root, role);
    let exe = sys.env().service_exe(sys);
    let path = exe
        .parent()
        .map_or_else(|| PATH.into(), |dir| format!("{}:{PATH}", dir.display()));
    let args = vec![
        "-i".into(),
        format!("HOME={}", home.display()),
        format!("PATH={path}"),
        format!("HGL_AI_CONFIG={}", root.join("config.toml").display()),
        format!("HGL_AI_HUB_CREDENTIAL={}", key.display()),
        exe.display().to_string(),
        role.short().into(),
        "run".into(),
        "--single-user".into(),
        "--require-profile".into(),
        PROFILE_REVISION.into(),
    ];
    Spec {
        service: role,
        program: "/usr/bin/env".into(),
        args,
        env: vec![],
        log: Some(root.join(format!("{}.log", role.short()))),
    }
}

fn login_domain(sys: &dyn System) -> Result<String> {
    if sys.env().os != Os::MacOs {
        return Err(other("--single-user requires macOS"));
    }
    let uid = sys
        .query(&Cmd::new("/usr/bin/id").arg("-u"))
        .ok()
        .filter(|o| o.ok())
        .and_then(|o| o.stdout.trim().parse::<u32>().ok())
        .filter(|u| *u != 0)
        .ok_or_else(|| other("run single-user install from your login session"))?;
    let console = sys.query(&Cmd::new("/usr/bin/stat").args(["-f", "%u", "/dev/console"]));
    if !console.is_ok_and(|o| o.ok() && o.stdout.trim().parse::<u32>() == Ok(uid)) {
        return Err(other(
            "single-user install requires the active console login",
        ));
    }
    let registered = crate::doctor::user_name(sys)
        .filter(|u| super::macos::account_name(u))
        .and_then(|u| crate::system::home_of(sys, &u));
    if registered.as_deref() != Some(&sys.env().home) {
        return Err(other(
            "run single-user installation with the console user's registered HOME",
        ));
    }
    Ok(format!("gui/{uid}"))
}

fn loaded(sys: &dyn System, target: &str) -> Result<bool> {
    match sys
        .query(&Cmd::new("/bin/launchctl").args(["print", target]))
        .ok()
        .and_then(|o| o.code)
    {
        Some(0) => Ok(true),
        Some(3 | 113) => Ok(false),
        _ => Err(other("cannot inspect the login service")),
    }
}

fn launchctl(sys: &dyn System, args: &[&str]) -> Result<()> {
    if !sys
        .run(&Cmd::new("/bin/launchctl").args(args.iter().copied()))
        .is_ok_and(|o| o.ok())
    {
        return Err(other(format!("launchctl {} failed", args[0])));
    }
    Ok(())
}

fn owned_plist(sys: &dyn System, role: Service) -> Result<Option<Vec<u8>>> {
    let path = service::unit_path(sys, role);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() && m.len() < 32768 => {
            let bytes = sys
                .read(&path)
                .map_err(|_| other("cannot inspect login item"))?;
            if bytes
                .windows(b"<string>--single-user</string>".len())
                .any(|w| w == b"<string>--single-user</string>")
            {
                Ok(Some(bytes))
            } else {
                Err(other("another client owns this LaunchAgent"))
            }
        }
        _ => Err(other("unexpected login item")),
    }
}

fn reconcile(sys: &dyn System, domain: &str, role: Service, spec: Option<&Spec>) -> Result<()> {
    let path = service::unit_path(sys, role);
    let label = service::checked_launchd_label(sys, role, false)?;
    let target = format!("{domain}/{label}");
    let old = owned_plist(sys, role)?;
    let running = loaded(sys, &target)?;
    if running && old.is_none() {
        return Err(other("another client owns this loaded job"));
    }
    let plist = spec.map(|spec| service::render_launchd_as(spec, &label));
    if old.as_deref() == plist.as_ref().map(|s| s.as_bytes()) && running == spec.is_some() {
        return Ok(());
    }
    if running {
        launchctl(sys, &["bootout", &target])?;
    }
    if let Some(contents) = plist {
        if old.as_deref() != Some(contents.as_bytes()) {
            sys.write(&path, contents.as_bytes(), 0o600)
                .map_err(|_| other("cannot install login item"))?;
        }
        launchctl(sys, &["enable", &target])?;
        launchctl(
            sys,
            &[
                "bootstrap",
                domain,
                path.to_str()
                    .ok_or_else(|| other("invalid login item path"))?,
            ],
        )?;
    } else {
        sys.remove_file(&path)
            .map_err(|_| other("cannot remove login item"))?;
    }
    Ok(())
}

pub async fn install(
    sys: &dyn System,
    hub: &impl crate::Hub,
    opts: &ClientOpts,
    builder_key: Option<&str>,
) -> Result<()> {
    let domain = login_domain(sys)?;
    let root = state(sys);
    super::macos::validate_options(opts)?;
    if opts.work_root.is_some() {
        return Err(other(
            "single-user work lives in the private stack directory",
        ));
    }
    if sys.dry_run() {
        sys.say("would prepare private stack state, verify logins and profile support, then install login items");
        return Ok(());
    }
    let _lock = sys
        .macos_client_install_lock()
        .map_err(|_| other("cannot acquire the macOS client installation lock"))?;
    if super::macos::present(sys) {
        return Err(other(
            "a multi-user client is installed; uninstall it before changing modes",
        ));
    }
    directory(&root, true)?;
    for name in ["cli-home", "builder-home", "probe-home", "work", "data"] {
        directory(&root.join(name), true)?;
    }
    let home = directory(&root.join("cli-home"), false)?;
    files::initialize_codex(&home)?;
    let source = crate::load_config(sys, sys.env()).map_err(|_| other("invalid fleet configuration for single-user mode"))?
        .ok_or_else(|| other("configure github.repos, github.note_authors and single_user.fleet_bot in the fleet configuration"))?;
    if source.single_user.is_none() {
        return Err(other(
            "configure the single_user policy in the fleet configuration",
        ));
    }
    if source.main_node()
        || sys.exists(&service::system_unit_path(sys, Service::Hub))
        || sys.exists(&service::unit_path(sys, Service::Hub))
    {
        sys.say("a Mac running the hub or controller must stay awake; an always-on main node is preferred");
        if source.single_user.as_ref().is_some_and(|p| p.sleep_capable) {
            return Err(other("a hub or controller Mac must stay awake"));
        }
    }
    // The input fleet configuration may also manage the hub. Copy only the
    // client settings, never its server credentials, tool paths or helpers.
    let mut cfg = Config::new(&opts.host);
    cfg.github.owner = source.github.owner;
    cfg.github.clone_url = source.github.clone_url;
    cfg.github.web_url = source.github.web_url;
    cfg.github.legacy_presence = source.github.legacy_presence;
    cfg.forge = source.forge.map(|mut forge| {
        // Webhook provisioning belongs to the server. Its signing-key paths stay there.
        forge.webhooks.clear();
        for repo in forge.repositories.values_mut() {
            repo.webhooks.clear();
        }
        forge
    });
    cfg.github.repos = source.github.repos;
    cfg.github.note_authors = source.github.note_authors;
    cfg.github.controller = source.github.controller;
    cfg.github.coord_seat = source.github.coord_seat;
    cfg.github.branch_prefix = source.github.branch_prefix;
    cfg.github.screen_intake = source.github.screen_intake;
    cfg.screen = source.screen;
    let screen_key = if let Some(screen) = &mut cfg.screen {
        let key = hub_key(&sys.env().expand(&screen.credential_file), "screen")?;
        screen.credential_file = root.join("screen.nk").display().to_string();
        Some(key)
    } else {
        None
    };
    cfg.seats = source.seats;
    cfg.models = source.models;
    cfg.usage = source.usage;
    cfg.egress = source.egress;
    cfg.limits = source.limits;
    // The bridge, builder and doctor read sleep, grace and main-node policy here.
    cfg.power = source.power;
    cfg.single_user = source.single_user;
    cfg.github.token_file = Some(root.join("github.token").display().to_string());
    cfg.paths.work_root = root.join("work").display().to_string();
    cfg.paths.data_dir = root.join("data").display().to_string();
    cfg.hub.url.clone_from(&opts.hub);
    cfg.hub.token_file = paths(&root, Service::Bridge).1.display().to_string();
    cfg.builder.credential =
        builder_key.map(|_| paths(&root, Service::Builder).1.display().to_string());
    cfg.validate()?;
    let runtimes: std::collections::BTreeSet<_> = cfg
        .seats
        .iter()
        .flat_map(|s| s.runtimes())
        .chain(
            cfg.screen
                .iter()
                .flat_map(|s| s.bindings.iter().map(|b| b.runtime)),
        )
        .collect();
    for rt in runtimes {
        files::install_skill(&home, rt)?;
    }
    let seat = hub_key(&sys.env().expand(&opts.token_file), "seat")?;
    let builder = builder_key
        .map(|key| hub_key(&sys.env().expand(key), "builder"))
        .transpose()?;
    let mut distinct = std::collections::BTreeSet::new();
    for (_, cred) in std::iter::once(&seat)
        .chain(builder.iter())
        .chain(screen_key.iter())
    {
        if !distinct.insert(cred.inbox_prefix()) {
            return Err(other("each role needs its own hub NKey"));
        }
        hub.check_credential(&cfg, cred.clone())
            .await
            .map_err(|_| other("expected a role credential on a role-account hub"))?;
    }
    check_credentials(sys, &cfg, &root)?;
    let config = cfg
        .to_toml()
        .map_err(|_| other("cannot render stack configuration"))?;
    if config.len() as u64 > MAX_CONFIG_BYTES {
        return Err(other("stack configuration exceeds the size limit"));
    }
    let config_path = root.join("config.toml");
    let mut files = vec![
        (config_path, config.as_bytes()),
        (paths(&root, Service::Bridge).1, seat.0.as_slice()),
    ];
    if let Some((key, _)) = &builder {
        files.push((paths(&root, Service::Builder).1, key));
    }
    if let Some((key, _)) = &screen_key {
        files.push((root.join("screen.nk"), key));
    }
    // Stop all consumers before the first changed write. If the installer dies,
    // the next run can finish the copies and bootstrap each missing job once.
    for role in ROLES {
        let owned = owned_plist(sys, role)?.is_some();
        if loaded(
            sys,
            &format!(
                "{domain}/{}",
                service::checked_launchd_label(sys, role, false)?
            ),
        )? && !owned
        {
            return Err(other("another client owns this loaded job"));
        }
    }
    let updates: Vec<_> = files
        .into_iter()
        .filter(|(p, b)| private_file(p, MAX_CONFIG_BYTES).ok().as_deref() != Some(*b))
        .collect();
    if !updates.is_empty() {
        for role in ROLES {
            reconcile(sys, &domain, role, None)?;
        }
        for (path, bytes) in updates {
            sys.write(&path, bytes, 0o600)
                .map_err(|_| other("cannot write private stack state"))?;
        }
    }
    let jobs = ROLES.map(|r| job(sys, &root, r));
    for spec in jobs.iter().take(if builder.is_some() { 2 } else { 1 }) {
        let check = Cmd::new("/usr/bin/env")
            .args(spec.args.clone())
            .arg("--check-profile")
            .bounded_output(1024)
            .timeout(Duration::from_secs(20));
        if !sys
            .query(&check)
            .is_ok_and(|o| o.ok() && o.stdout.trim_end() == PROFILE_REVISION)
        {
            return Err(other(
                "private stack prepared; activation requires the single-user Seatbelt launcher",
            ));
        }
    }
    for spec in &jobs {
        let wanted = spec.service == Service::Bridge || builder.is_some();
        reconcile(sys, &domain, spec.service, wanted.then_some(spec))?;
    }
    Ok(())
}

pub fn present(sys: &dyn System) -> bool {
    ROLES
        .iter()
        .any(|r| owned_plist(sys, *r).ok().flatten().is_some())
        || (fs::symlink_metadata(state(sys)).is_ok()
            && ROLES
                .iter()
                .all(|r| !sys.exists(&service::system_unit_path(sys, *r))))
}

pub fn uninstall(sys: &dyn System, purge: bool) -> Result<()> {
    let domain = login_domain(sys)?;
    if sys.dry_run() {
        sys.say("would remove single-user login items and keep CLI logins");
        return Ok(());
    }
    let root = state(sys);
    let _lock = sys
        .macos_client_install_lock()
        .map_err(|_| other("cannot acquire the macOS client installation lock"))?;
    if !sys.exists(&root)
        && !ROLES
            .iter()
            .any(|r| sys.exists(&service::unit_path(sys, *r)))
    {
        return Ok(());
    }
    directory(&root, false)?;
    for role in ROLES {
        owned_plist(sys, role)?;
    }
    for role in ROLES {
        reconcile(sys, &domain, role, None)?;
    }
    if purge {
        for name in ["config.toml", "seat.nk", "builder.nk", "screen.nk"] {
            sys.remove_file(&root.join(name))
                .map_err(|_| other("cannot purge private client configuration"))?;
        }
    }
    sys.say("single-user login items removed; CLI state kept");
    Ok(())
}

#[cfg(test)]
mod tests;
