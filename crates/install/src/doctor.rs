//! `hgl-ai doctor`: one line per check, with the fix. Without `--fix` it changes nothing
//! (but for a probe directory it removes again, and the `HGL_CANARY` keys a hub that does not
//! enforce role boundaries lets `hub boundary` write) and never spends a model turn.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_bus::{InboxCheck, InboxCheckResult};
use hgl_ai_config::slack::{APP_TOKEN_FILE, BOT_TOKEN_FILE};
use hgl_ai_config::{CODEX_PROFILE, Config, ServerUser, codex_profile};
use hgl_ai_proto::{KV_HOSTS, Runtime};
use serde::Serialize;

use crate::hub::Hub;
use crate::service::{self, Service, State};
use crate::skill::{self, Status};
use crate::sys::{Cmd, System};
use crate::token;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip)]
    pub identity: Option<String>,
}

impl Check {
    fn new(
        name: impl Into<String>,
        level: Level,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Check {
            name: name.into(),
            level,
            detail: detail.into(),
            fix,
            identity: None,
        }
    }
    fn with_identity(mut self, identity: String) -> Self {
        self.identity = Some(identity);
        self
    }
    pub fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Check::new(name, Level::Ok, detail, None)
    }
    pub fn warn(
        name: impl Into<String>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Check::new(name, Level::Warn, detail, Some(fix.into()))
    }
    pub fn fail(
        name: impl Into<String>,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Check::new(name, Level::Fail, detail, Some(fix.into()))
    }
    pub fn line(&self) -> String {
        let fix = self
            .fix
            .as_ref()
            .map(|f| format!("; fix: {f}"))
            .unwrap_or_default();
        format!(
            "{:<4} {}: {}{fix}",
            self.level.as_str(),
            self.name,
            self.detail
        )
    }
}

pub fn any_fail(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.level == Level::Fail)
}

const PROBE: Duration = Duration::from_secs(20);

mod codex;
mod console;
mod deps;
mod forge;
pub use forge::{
    checks as forge_checks, checks_at as forge_checks_at, checks_for as forge_checks_for,
    checks_for_at as forge_checks_for_at, checks_for_inventory as forge_checks_for_inventory,
    checks_with_inventory as forge_checks_with_inventory, watch as watch_forge_fixes,
};
mod host;
mod isolation;
pub mod lander;
mod macos;
mod note_authors;
mod podman;
mod podman_probe;
pub use macos::{record_bridge_sign_in, refresh_bridge_sign_in};
pub use podman::podman_checks;
pub use podman_probe::{ARG as PODMAN_PROBE_ARG, main as podman_probe};
mod recipes;
use recipes::checks as recipe_checks;
pub use recipes::{
    ForgeFiles, MainBlob, MainFile, RecipeCheck, RecipeSourceCheck, RecipeSourceOutcome,
    RecipeStatus, check_active_recipe,
};
mod separation;
mod single_user;
mod train;

pub use codex::*;
use console::*;
pub use host::*;
use separation::*;

// Never retain or report an endpoint response: providers may echo credentials in errors.
async fn provider_probe(env: &hgl_ai_config::provider::ProviderEnv, model: &str) -> bool {
    let Some(base) = env.get("ANTHROPIC_BASE_URL") else {
        return false;
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Ok(client) = reqwest::Client::builder()
        .timeout(PROBE)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    let body = serde_json::json!({"model": model, "max_tokens": 1, "messages": [{"role":"user", "content":"Hi"}]}).to_string();
    let mut request = client
        .post(format!("{}/v1/messages", base.trim_end_matches('/')))
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(body);
    request = if let Some(token) = env.get("ANTHROPIC_AUTH_TOKEN") {
        request.bearer_auth(token)
    } else if let Some(token) = env.get("ANTHROPIC_API_KEY") {
        request.header("x-api-key", token)
    } else {
        return false;
    };
    request.send().await.is_ok_and(|r| r.status().is_success())
}

/// Run every check. Checks that need the configuration are skipped when it
/// does not load.
pub async fn run(sys: &dyn System, hub: &impl Hub) -> Vec<Check> {
    run_inner(sys, hub, None, Mode::Fleet).await
}

/// Check this host's readiness without fetching fleet recipe sources.
pub async fn run_local(sys: &dyn System, hub: &impl Hub) -> Vec<Check> {
    run_inner(sys, hub, None, Mode::Local).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    Fleet,
    Fix,
}

/// [`run`], with the recipe drift check reading each source through `files`.
pub async fn run_with(
    sys: &dyn System,
    hub: &impl Hub,
    files: Option<&dyn ForgeFiles>,
) -> Vec<Check> {
    run_inner(sys, hub, files, Mode::Fleet).await
}

/// Run every check and restore provision-owned forge differences, recording each change.
pub async fn run_fix_with(
    sys: &dyn System,
    hub: &impl Hub,
    files: Option<&dyn ForgeFiles>,
) -> Vec<Check> {
    run_inner(sys, hub, files, Mode::Fix).await
}

async fn run_inner(
    sys: &dyn System,
    hub: &impl Hub,
    files: Option<&dyn ForgeFiles>,
    mode: Mode,
) -> Vec<Check> {
    let local = mode == Mode::Local;
    let env = sys.env();
    let mut out = Vec::new();
    if env.os == crate::Os::MacOs && crate::client::single_user::present(sys) {
        return match crate::client::single_user::installed_config(sys) {
            Ok(c) => single_user::checks(sys, hub, &c).await,
            Err(_) => vec![Check::fail(
                "config",
                "private stack configuration missing or invalid",
                "complete the single-user client install",
            )],
        };
    }
    let config = crate::load_config(sys, env);
    match &config {
        Ok(Some(c)) if c.single_user.is_some() => return single_user::checks(sys, hub, c).await,
        Err(_) if env.os == crate::Os::MacOs => {
            return vec![Check::fail(
                "config",
                "invalid macOS configuration",
                "check the configuration before probing CLI logins",
            )];
        }
        _ => {}
    }
    if env.os == crate::Os::Linux && sys.exists(&podman::podman_unit(sys)) {
        out.extend(podman_checks(sys));
    }
    let me = user_name(sys);
    let managed_client = (env.os == crate::Os::MacOs
        && me.is_some()
        && macos::installing_owner(sys, Service::Bridge) == me)
        .then(|| service::system_account(sys, Service::Bridge))
        .flatten()
        .map(|(user, _)| user);
    let cfg = match config {
        Ok(Some(c)) => {
            out.push(Check::ok(
                "config",
                format!(
                    "{} (host {}, {} seats)",
                    env.config_path.display(),
                    c.host,
                    c.seats.len()
                ),
            ));
            out.push(Check::ok("owner timezone", c.owner.timezone.name()));
            out.extend(isolation::checks(env, &c));
            if c.node_policy().main_node && c.power.portable {
                out.push(Check::warn(
                    "main node power",
                    c.node_policy().label(),
                    "keep the main node awake",
                ));
            }
            if let Ok(text) = sys.read_to_string(&env.config_path) {
                out.push(github_defaults_check(&text, &c));
            }
            // Missing deployment values are findings, not parse failures
            // (hgl-ai#942): the file loads, and each gap is reported here.
            for m in c.missing_deployment_values() {
                out.push(Check::fail(m.name, m.detail, m.fix));
            }
            if c.github.landing_via_sudo {
                for repo in &c.github.repos {
                    if c.github.gate.get(repo).is_some_and(|gate| gate.train) {
                        out.push(landing_train_check(sys, repo));
                    }
                }
            }
            Some(c)
        }
        Ok(None) if managed_client.is_some() => None,
        Ok(None) => {
            out.push(Check::fail(
                "config",
                format!("no {}", env.config_path.display()),
                "`hgl-ai client install`",
            ));
            None
        }
        Err(e) => {
            out.push(Check::fail(
                "config",
                e.to_string(),
                format!("edit {}", env.config_path.display()),
            ));
            None
        }
    };
    match cfg
        .as_ref()
        .filter(|_| !local)
        .map(|c| c.resolve_forge_install())
    {
        Some(Ok(Some(f))) => match crate::forge::api::Client::for_install(&f) {
            Ok(client) => {
                let hub_store = cfg
                    .as_ref()
                    .and_then(|c| c.server.as_ref())
                    .map(|srv| env.expand(&srv.store_dir));
                let checks = match cfg.as_ref().and_then(|c| c.forge.as_ref()) {
                    Some(inventory) => {
                        forge::checks_for_inventory(
                            sys,
                            &f,
                            inventory,
                            &client,
                            hub_store.as_deref(),
                        )
                        .await
                    }
                    None => forge::checks_for(sys, &f, &client, hub_store.as_deref()).await,
                };
                let checks = if mode == Mode::Fix
                    && let Some(c) = cfg.as_ref()
                {
                    forge::fix(
                        sys,
                        hub,
                        c,
                        &f,
                        c.forge.as_ref(),
                        &client,
                        hub_store.as_deref(),
                        checks,
                        forge::FixSource::Manual,
                    )
                    .await
                } else {
                    checks
                };
                out.extend(checks);
            }
            Err(e) => out.push(Check::fail("forge service", e, "check [forge_install] url")),
        },
        // A [forge_install] that does not resolve against the shared [forge] profiles is a
        // failure to report, not a forge to skip.
        Some(Err(e)) => out.push(Check::fail(
            "forge install",
            e.to_string(),
            "check [forge_install] profile against [forge.profiles]",
        )),
        _ => {}
    }
    let reinstall = cfg.as_ref().map_or_else(
        || "`hgl-ai client install`".to_string(),
        |c| {
            format!(
                "`hgl-ai client install --hub {} --token-file {} --host {}`",
                c.hub.url, c.hub.token_file, c.host
            )
        },
    );
    if env.os == crate::Os::MacOs {
        out.extend(macos::checks(sys, cfg.as_ref(), me.as_deref()));
    }
    let su = cfg
        .as_ref()
        .and_then(|c| server_user(sys, c, me.as_deref()));
    // The installer of a hub host whose client runs as another user (`--client-user`):
    // the client's checks are that user's, against its home.
    let client_user = cfg
        .as_ref()
        .and_then(|c| c.server_user.as_ref())
        .and_then(|s| s.client_user.clone())
        .or(managed_client)
        .filter(|u| Some(u.as_str()) != me.as_deref());
    if let Some(u) = &client_user {
        // A service account may have no login shell: `env HOME=`, not `sudo -i` (nor
        // `-H`, which sudo-rs lacks).
        let home = crate::system::home_of(sys, u)
            .map_or_else(|| "<its home>".to_string(), |h| h.display().to_string());
        out.push(Check::ok(
            "client user",
            format!(
                "{u} runs this host's client (bridge, agents); its checks: \
                 `sudo -u {u} env HOME={home} hgl-ai doctor`"
            ),
        ));
    }

    if cfg.is_none() && client_user.is_some() {
        return out;
    }

    let no_seats = cfg.as_ref().is_some_and(|c| c.seats.is_empty());
    let builder_only = cfg
        .as_ref()
        .is_some_and(|c| c.seats.is_empty() && c.server.is_none() && client_user.is_none());
    let mut live_hosts = Err("the hub is unreachable".into());
    let mut check_builder_role = false;
    if let Some(c) = cfg.as_ref().filter(|_| client_user.is_none()) {
        let shown = if local && let Some(path) = &env.credential_override {
            path
        } else if builder_only {
            c.builder.credential.as_ref().unwrap_or(&c.hub.token_file)
        } else {
            &c.hub.token_file
        };
        let tp = env.expand(shown);
        let cred = token::read_credential(sys, &tp);
        let what = match &cred {
            Ok(Some(c)) => c.describe(),
            _ => String::new(),
        };
        out.push(match &cred {
            Ok(None) => Check::fail(
                "token",
                format!("no {shown}"),
                format!("copy the hub credential there, then {reinstall}"),
            ),
            Err(e) => Check::fail(
                "token",
                e.to_string(),
                format!("copy the hub credential to {shown}"),
            ),
            Ok(Some(_)) => match sys.mode(&tp) {
                Ok(m) if token::mode_ok(m) => {
                    Check::ok("token", format!("{shown} ({what}, mode {m:o})"))
                }
                Ok(m) => Check::fail(
                    "token",
                    format!("{shown} has mode {m:o}"),
                    format!("`chmod 600 {shown}`"),
                ),
                Err(e) => Check::fail("token", e.to_string(), format!("`chmod 600 {shown}`")),
            },
        });
        let token_mode = c
            .server
            .as_ref()
            .is_some_and(|s| s.auth == hgl_ai_config::HubAuth::Token)
            || matches!(&cred, Ok(Some(c)) if c.is_token());
        out.push(if token_mode {
            Check::warn(
                "hub auth",
                "single shared token: any client can publish as the owner (OWN-5)",
                "give each client its own hub user: docs/install-profiles.md, Hub users",
            )
        } else {
            let reg = c
                .server
                .as_ref()
                .map(|_| crate::users::Registry::load(sys, &env.expand(&c.paths.data_dir)));
            match reg {
                Some(Err(e)) => Check::warn(
                    "hub auth",
                    format!(
                        "cannot read the hub-user registry, so pending removals are unchecked: {e}"
                    ),
                    "check hub-users.toml in the server's data directory",
                ),
                // A removal the hub has not confirmed serving: the old credential may
                // still work (hgl-ai#1623).
                Some(Ok(r)) if !r.revoking.is_empty() => Check::warn(
                    "hub auth",
                    format!(
                        "hub users ({} registered); removal not confirmed by the hub: {}",
                        r.users.len(),
                        r.revoking
                            .iter()
                            .map(|r| format!("{} ({})", r.name, crate::users::fingerprint(&r.nkey)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    "`hgl-ai server user apply` on the hub host finishes them",
                ),
                Some(Ok(r)) => Check::ok(
                    "hub auth",
                    format!("hub users ({} registered)", r.users.len()),
                ),
                None => Check::ok("hub auth", "hub user"),
            }
        });
        let mut health_cfg = c.clone();
        health_cfg.hub.token_file = tp.display().to_string();
        let health = hub.health(&health_cfg).await;
        let reached = health.is_ok();
        let management = matches!(&cred, Ok(Some(c)) if c.is_host_management());
        check_builder_role = reached && !management;
        out.push(match health {
            Err(e) => Check::fail(
                "hub",
                format!("unreachable at {}: {e}", c.hub.url),
                "check the link to the hub and the token",
            ),
            Ok(m) if m.iter().any(|s| s == crate::hub::HOST_CREDENTIAL) => Check::fail(
                "hub",
                format!("host credential does not match {}", c.host),
                format!("select the {}-host credential in HGL_AI_HUB_CREDENTIAL or hub.token_file", c.host),
            ),
            Ok(m) if m.iter().any(|s| s == crate::hub::HOST_ACCOUNTS) => Check::fail(
                "hub",
                format!("{} does not provide a separate host role account", c.hub.url),
                "connect the host agent to a hub with one account per role",
            ),
            Ok(m) if !m.is_empty() => Check::fail(
                "hub",
                format!("{} missing {}", c.hub.url, m.join(", ")),
                if m.contains(&crate::hub::host_feed_requirement(&c.host)) {
                    "ask a hub admin to run `hgl-ai init` on the hub with its server configuration to provision the host consumer and both filters"
                } else if m.len() == 1 && m[0] == KV_HOSTS {
                    "`hgl-ai server install` installs startup provisioning; restart the hub service to recreate HGL_HOSTS as admin (or run `hgl-ai init` as admin)"
                } else {
                    "`hgl-ai init`"
                },
            ),
            Ok(_) => Check::ok("hub", format!("{} (stream and buckets present)", c.hub.url)),
        });
        if reached && let Ok(v) = hub.server_version(&health_cfg).await {
            out.push(hub_version_check(&v));
        }
        let slack = (c
            .server
            .as_ref()
            .is_some_and(|server| server.units == hgl_ai_config::Units::System)
            && c.slack.is_some())
            || su.as_ref().is_some_and(|user| user.slack);
        if reached && slack {
            let log = service::system_log_hint(env.os, Service::Slack);
            out.push(match hub.slack_startup(&health_cfg).await {
                Ok(Some(error)) if error != "ok" => Check::warn(
                    "Slack startup", error,
                    format!("logs: {log}; for missing_scope, use groups:history, chat:write and app_mentions:read; the app token needs connections:write; remove channels:history, im:history and mpim:history, then reinstall the app. If the channel was made private, check its scopes and app membership; for not_in_channel invite the app; for channel_not_found check the channel ID, including [slack] design_channel when configured"),
                ),
                Ok(Some(_)) => Check::ok("Slack startup", "startup succeeded"),
                Ok(None) => Check::warn("Slack startup", "no startup status recorded", format!("logs: {log}; check that the adapter is running and refresh hub user permissions with `hgl-ai server install --slack --keep-token`")),
                Err(_) => Check::warn("Slack startup", "cannot read startup status", "check hub connectivity and refresh hub user permissions with `hgl-ai server install --slack --keep-token`"),
            });
        }
        // A hub whose `nats.conf` predates per-user inboxes lets every user read every
        // client's JetStream and KV replies (hgl-ai#111). The file when this host has it;
        // else the live hub, as on a system install, whose `nats.conf` is not readable.
        if reached && (c.server.is_some() || su.is_some()) {
            let conf = c
                .server
                .as_ref()
                .is_some_and(|s| s.auth == hgl_ai_config::HubAuth::Users)
                .then(|| env.expand(&c.paths.data_dir).join("nats.conf"))
                .and_then(|p| sys.read_to_string(&p).ok())
                .is_some_and(|text| text.contains("\"_INBOX.>\""));
            let detail = if conf {
                Some("nats.conf lets every hub user read every client's replies (`_INBOX.>`)")
            } else if hub.shared_inbox(&health_cfg).await == Some(true) {
                Some(
                    "the hub lets this host's user subscribe to every client's replies (`_INBOX.>`)",
                )
            } else {
                None
            };
            if let Some(d) = detail {
                out.push(Check::warn(
                    "hub inboxes",
                    d,
                    "once every client runs this version, rerun `hgl-ai server install` (docs/install-profiles.md, Hub users)",
                ));
            }
        }
        // On the hub's host: the accounts `nats.conf` gives the users (hgl-ai#141), when this
        // host can read it.
        let hub_host = reached && (c.server.is_some() || su.is_some());
        if hub_host && !local {
            let name = "controller inbox watchdog";
            let fix = "check the coordinator service on the hub";
            out.push(match hub.controller_inbox(&health_cfg).await {
                Ok(Some(InboxCheck { checked_at, result })) => {
                    let at = hgl_ai_proto::utc_stamp(checked_at);
                    match result {
                        InboxCheckResult::Clear => Check::ok(name, format!("clear at {at}")),
                        InboxCheckResult::Overdue(note) => Check::warn(
                            name,
                            if note.known {
                                format!(
                                    "overdue at {at}. Oldest unread note #{} queued at {}",
                                    note.seq,
                                    hgl_ai_proto::utc_stamp(note.published_at)
                                )
                            } else {
                                format!(
                                    "overdue at {at}. A note unread since at least {}",
                                    hgl_ai_proto::utc_stamp(note.published_at)
                                )
                            },
                            "check the controller inbox watcher",
                        ),
                        InboxCheckResult::Unavailable => {
                            Check::warn(name, format!("inbox unreadable at {at}"), fix)
                        }
                    }
                }
                Ok(None) => Check::warn(name, "no result recorded", fix),
                Err(_) => Check::warn(name, "cannot read last result", fix),
            });
            out.push(match hub.scheduler_health(&health_cfg).await {
                Ok(h) => scheduler_check_at(&h, chrono::Utc::now().timestamp()),
                Err(e) => Check::fail(
                    "scheduler",
                    format!("cannot read HGL_TIMERS: {e}"),
                    "check hub connectivity and role grants",
                ),
            });
        }
        let dir = env.expand(&c.paths.data_dir);
        let audit = c
            .server
            .as_ref()
            .filter(|s| hub_host && s.auth == hgl_ai_config::HubAuth::Users)
            .and_then(|_| sys.read_to_string(&dir.join("nats.conf")).ok())
            .map(|text| {
                let reg = crate::users::Registry::load(sys, &dir).unwrap_or_default();
                crate::users::audit(&text, &reg)
            });
        // Any host: the live probe detects a write outside this host's role that reaches the
        // hub; it never shows that none can. That the boundary holds is the audit's
        // (r6 on #192): `ok` only on the hub, from an audited account layout.
        // Unreachable: the probe cannot run, which is "cannot test" (seq 2068).
        let boundary = if reached {
            hub.boundary(&health_cfg).await
        } else {
            Err("the hub is unreachable".to_string())
        };
        let canary = hgl_ai_proto::KV_CANARY;
        match &boundary {
            Ok(None) => {}
            Ok(Some(b)) if !b.wrote.is_empty() && b.accounts => out.push(Check::fail(
                "hub boundary",
                format!(
                    "on role accounts, the hub stored a write to {canary} this role may not \
                     make, {}: role boundaries are not enforced",
                    b.wrote.join(" and ")
                ),
                "check `hub accounts` on the hub; render nats.conf from the registry again",
            )),
            // The owner accepted one account's risk until the cutover (hgl-ai#141): a
            // warning, so that it hides no other failure.
            Ok(Some(b)) if !b.accounts => out.push(Check::warn(
                "hub boundary",
                format!(
                    "single account: replies not isolated until the hgl-ai#147 cutover, see \
                     hgl-ai#141{}",
                    if b.wrote.is_empty() {
                        String::new()
                    } else {
                        format!(" (a write to {canary} arrived {})", b.wrote.join(" and "))
                    }
                ),
                "the cutover to one account per role (hgl-ai#147)",
            )),
            Ok(Some(_)) => {
                let unaudited = match &audit {
                    Some(Ok(a)) if a.layout == crate::users::Layout::Accounts => {
                        (!a.problems.is_empty())
                            .then(|| "nats.conf fails the account audit (`hub accounts`)".into())
                    }
                    Some(Ok(_)) => {
                        Some("nats.conf is not the account layout the hub serves".to_string())
                    }
                    Some(Err(e)) => Some(format!("cannot read nats.conf: {e}")),
                    None => Some("no account audit here: nats.conf is the hub's".into()),
                };
                out.push(match unaudited {
                    None => Check::ok(
                        "hub boundary",
                        "role accounts, and nats.conf passes the account audit; the live \
                         probe saw no breach",
                    ),
                    Some(why) => Check::warn(
                        "hub boundary",
                        format!("cannot test: {why}; the live probe saw no breach"),
                        "run `hgl-ai doctor` on the hub, as its server user, where \
                         `hub accounts` audits nats.conf",
                    ),
                });
            }
            Err(e) => out.push(Check::warn(
                "hub boundary",
                format!("cannot test: {e}"),
                if reached {
                    "`hgl-ai init` provisions the canary bucket"
                } else {
                    "check the link to the hub and the token"
                },
            )),
        }
        if reached && !management {
            live_hosts = hub.hosts(&health_cfg).await;
            if let Ok(hosts) = &live_hosts {
                for host in hosts
                    .iter()
                    .filter(|h| !local || h.host == c.host)
                    .filter(|h| h.policy.main_node && h.policy.can_sleep)
                {
                    out.push(Check::fail(
                        "main node power",
                        format!(
                            "{}: {}",
                            hgl_ai_proto::redact::single_line(&host.host, 32),
                            host.policy.label()
                        ),
                        "disable power.can_sleep in this host's client configuration",
                    ));
                }
            }
        }
        if hub_host {
            let rerender = "render nats.conf from the registry again (`hgl-ai server \
                            install`); do not edit its accounts by hand";
            let one = |n: String| {
                Check::warn(
                    "hub accounts",
                    format!("{n} in one account: role boundaries are not enforced"),
                    "move the hub to one account per role once `hub clients` lists no host \
                     (hgl-ai#141)",
                )
            };
            match &audit {
                Some(Err(e)) => out.push(Check::warn(
                    "hub accounts",
                    format!("cannot read nats.conf: {e}"),
                    rerender,
                )),
                Some(Ok(a)) => match a.layout {
                    crate::users::Layout::Token => {}
                    crate::users::Layout::OneAccount { users } => {
                        out.push(one(format!("{users} hub users")));
                    }
                    crate::users::Layout::Accounts if a.problems.is_empty() => {
                        out.push(Check::ok(
                            "hub accounts",
                            "one account per role, the admin alone in HUB, service exports \
                             and imports within the access table",
                        ));
                    }
                    crate::users::Layout::Accounts => {
                        out.push(Check::fail("hub accounts", a.problems.join("; "), rerender))
                    }
                },
                // What the hub showed this host's user: its layout, not an audit.
                None => match &boundary {
                    Ok(Some(b)) if b.accounts => out.push(Check::ok(
                        "hub accounts",
                        "this host's user is in a role account (nats.conf is not readable \
                         here: run doctor as the server user for the full check)",
                    )),
                    Ok(Some(_)) => out.push(one("this host's user and the rest".into())),
                    _ => {}
                },
            }
        }
        if hub_host && !local {
            // Hosts whose client cannot use role accounts yet: the cutover waits for them.
            out.push(match &live_hosts {
                Ok(hosts) => {
                    let old: std::collections::BTreeSet<&str> = hosts
                        .iter()
                        .filter(|h| !h.accounts_capable)
                        .map(|h| h.host.as_str())
                        .collect();
                    if old.is_empty() {
                        Check::ok(
                            "hub clients",
                            format!(
                                "every live host's client can use role accounts ({} live)",
                                hosts
                                    .iter()
                                    .map(|h| &h.host)
                                    .collect::<std::collections::BTreeSet<_>>()
                                    .len()
                            ),
                        )
                    } else {
                        Check::warn(
                            "hub clients",
                            format!(
                                "live hosts whose client predates role accounts: {}",
                                old.into_iter().collect::<Vec<_>>().join(", ")
                            ),
                            "upgrade hgl-ai on each and rerun `hgl-ai client install` there, \
                             which restarts its bridge",
                        )
                    }
                }
                Err(e) => Check::warn(
                    "hub clients",
                    format!("cannot read the live hosts: {e}"),
                    "check the hub",
                ),
            });
        }
        // On the hub's host (this user's own server, or a server user found from the hub
        // unit, as for a `--client-user`): consumers on the telemetry streams that outlive
        // a page. No fleet part makes one; the `viewer` user can (docs/design.md §9).
        if hub_host && !local {
            out.push(match hub.durables(&health_cfg).await {
                Ok(d) if d.is_empty() => {
                    Check::ok("telemetry consumers", "none that outlives its page")
                }
                Ok(d) => Check::warn(
                    "telemetry consumers",
                    format!(
                        "consumers no fleet part makes, durable or long-lived: {} (the \
                         console page's `viewer` hub user can create them)",
                        d.join(", ")
                    ),
                    "rerun `hgl-ai server install`, which retires the viewer's consumers on \
                     the buckets it no longer reads; delete the rest as the admin hub user \
                     (`nats consumer rm <stream> <name>`); if they come back, reissue the \
                     viewer's credential",
                ),
                Err(e) => Check::warn(
                    "telemetry consumers",
                    format!("cannot list them: {e}"),
                    "rerun `hgl-ai server install`, which lets hub users list them",
                ),
            });
        }
    }

    // The server user (a system install) runs no agents: no CLIs, skills, work_root
    // or tmux to check there.
    let server_side = cfg.as_ref().is_some_and(|c| {
        c.server
            .as_ref()
            .is_some_and(|s| s.units == hgl_ai_config::Units::System)
    });
    let no_client = server_side || client_user.is_some() || no_seats;
    let path = skill::search_path(sys);
    if let Some(cfg) = &cfg
        && let Some(credential_file) = &cfg.precheck.credential_file
    {
        let name = "precheck credential";
        let credential_path = env.expand(credential_file);
        let valid = matches!(token::read_credential(sys, &credential_path),
            Ok(Some(hgl_ai_bus::Credential::Nkey { role, .. })) if role.as_deref() == Some("precheck"))
            && sys.mode(&credential_path).is_ok_and(token::mode_ok);
        out.push(if valid {
            Check::ok(name, "precheck-role NKey (mode 600)")
        } else {
            Check::fail(
                name,
                "missing or invalid precheck-role credential",
                "install the service credential with mode 600 (docs/install-profiles.md)",
            )
        });
        let saved = env.probe_credentials.saved_agent();
        for runtime in cfg
            .precheck
            .models
            .iter()
            .filter_map(|name| {
                cfg.precheck_binding(name)
                    .ok()
                    .map(|binding| binding.runtime)
            })
            .collect::<std::collections::BTreeSet<_>>()
        {
            let name = format!("precheck CLI {runtime}");
            out.push(match sys.which_on(&path, runtime.as_str()) {
                None => Check::fail(
                    name,
                    "not on PATH",
                    format!("install {runtime} for the bridge user"),
                ),
                Some(_) if !saved.present(runtime) => Check::fail(
                    name,
                    "no saved login for the bridge user",
                    sign_in_fix(env.os, runtime),
                ),
                Some(_) => Check::ok(name, "saved login present"),
            });
        }
    }
    let mut signed_in_codex = None;
    // The codex binary, signed in natively or not: login profiles probe with it.
    let mut codex_bin = None;
    // Signed-in codex login profiles: their own permission and config probes.
    let mut codex_logins: Vec<(String, std::path::PathBuf)> = Vec::new();
    for rt in Runtime::ALL
        .iter()
        .copied()
        .filter(|&rt| !no_client && seat_uses(cfg.as_ref(), rt))
    {
        let name = format!("cli {rt}");
        let Some(bin) = skill::discover(sys, rt) else {
            out.push(Check::fail(
                name,
                "not on PATH; a seat uses it",
                format!("install {rt}"),
            ));
            continue;
        };
        if rt == Runtime::Codex {
            codex_bin = Some(bin.clone());
        }
        let provider_only = hgl_ai_config::login::supported(rt)
            && cfg.as_ref().is_some_and(|c| {
                c.seats
                    .iter()
                    .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback))
                    .filter(|b| b.runtime == rt)
                    .all(|b| b.profile.is_some())
            });
        // The Kimi check runs through the same `[usage.kimi]` wiring as the
        // bridge's sources (hgl-ai#942): the saved login only counts when the
        // managed profile is configured.
        let kimi_managed = (rt == Runtime::Kimi)
            .then(|| cfg.as_ref().and_then(|c| c.usage.kimi.as_ref()))
            .flatten()
            .map(|k| k.managed.clone());
        let creds = sys
            .env()
            .probe_credentials
            .clone()
            .with_kimi_managed(kimi_managed.clone());
        if provider_only {
            out.push(Check::ok(
                &name,
                "installed; profile authentication checked separately",
            ));
        } else if rt == Runtime::Kimi && kimi_managed.is_none() {
            // No sign-in entry beside the `usage.kimi` finding: without
            // [usage.kimi] the bridge reports the seat not signed in.
        } else {
            out.push(match signed_in(sys, &creds, rt, &bin) {
                Some(true) => {
                    if rt == Runtime::Codex {
                        signed_in_codex = Some(bin.clone());
                    }
                    Check::ok(name, format!("{} (signed in)", bin.display()))
                }
                Some(false) => Check::fail(
                    name,
                    "not signed in; a seat uses it",
                    sign_in_fix(env.os, rt),
                ),
                None => Check::new(
                    name,
                    Level::Warn,
                    format!("{} (sign-in unknown)", bin.display()),
                    None,
                ),
            });
        }
        let sp = env.contract(&skill::skill_path(env, rt));
        out.push(match skill::status(sys, rt) {
            Status::Current => Check::ok(format!("skill {rt}"), sp),
            Status::Stale => Check::warn(
                format!("skill {rt}"),
                format!("{sp} is outdated"),
                reinstall.clone(),
            ),
            Status::Missing => {
                Check::fail(format!("skill {rt}"), format!("no {sp}"), reinstall.clone())
            }
        });
    }
    if !no_client {
        let used: Vec<Runtime> = Runtime::ALL
            .iter()
            .copied()
            .filter(|&rt| seat_uses(cfg.as_ref(), rt))
            .collect();
        out.extend(bridge_service_checks(sys, &used));
    }

    if !no_client && let Some(cfg) = &cfg {
        // Match the bridge: ignore unresolvable hints from unrelated profiles.
        let profile_dirs: Vec<_> = cfg
            .profile
            .iter()
            .filter_map(|(name, profile)| {
                let path = if let Some(dir) = &profile.config_dir {
                    hgl_ai_config::provider::canonical_or_missing(&env.expand(dir)).ok()?
                } else {
                    hgl_ai_config::provider::state_path_hint(
                        &env.expand(profile.env_file.as_deref()?),
                    )?
                };
                Some((name, path))
            })
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for binding in cfg
            .seats
            .iter()
            .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback))
        {
            let Some(profile_name) = &binding.profile else {
                continue;
            };
            if !seen.insert(profile_name.clone()) {
                continue;
            }
            let name = format!("profile {profile_name}");
            let profile = &cfg.profile[profile_name];
            let check = if let Some(file) = &profile.oauth_token_file {
                let path = env.expand(file);
                let writable = [env.expand(&cfg.paths.work_root)];
                match hgl_ai_config::provider::load_oauth_token(&path, &writable) {
                    Ok(_) => Check::ok(&name, "private OAuth token file present"),
                    Err(why) => Check::fail(
                        &name,
                        why,
                        "write the token to a mode 600 file owned by the bridge user, outside the work root",
                    ),
                }
            } else if let Some(file) = &profile.env_file {
                let path = env.expand(file);
                let writable = [env.expand(&cfg.paths.work_root)];
                match (
                    hgl_ai_config::provider::load(&path, &writable),
                    cfg.resolve(binding),
                ) {
                    (Err(why), _) => Check::fail(&name, why, "fix the profile env file"),
                    (_, Err(_)) => {
                        Check::fail(&name, "invalid profile binding", "fix the profile binding")
                    }
                    (Ok(values), Ok(resolved)) => {
                        let selected = std::path::Path::new(values.config_dir());
                        if profile_dirs.iter().any(|(other, dir)| {
                            *other != profile_name
                                && (dir.starts_with(selected) || selected.starts_with(dir))
                        }) {
                            Check::fail(
                                &name,
                                "profile directories must be separate",
                                "fix the profile directory",
                            )
                        } else if provider_probe(&values, &resolved.model).await {
                            Check::ok(&name, "private env file and one-token probe passed")
                        } else {
                            Check::fail(
                                &name,
                                "one-token provider probe failed",
                                "check provider connectivity and credentials",
                            )
                        }
                    }
                }
            } else if let Some(dir) = &profile.config_dir {
                let path = env.expand(dir);
                let others = profile_dirs
                    .iter()
                    .filter_map(|(n, path)| (*n != profile_name).then_some(path.clone()))
                    .collect::<Vec<_>>();
                let runtime = profile.runtime;
                let credentials =
                    hgl_ai_usage::auth::ProbeCredentials::new(None, |_| None).login(runtime, &path);
                if env.os != crate::Os::Linux {
                    Check::fail(
                        &name,
                        "login profiles require Linux",
                        "use this login on a Linux host",
                    )
                } else if let Err(why) = hgl_ai_config::provider::login_dir(runtime, &path, &others)
                {
                    Check::fail(&name, why, "fix the login directory")
                } else if !credentials.present(runtime) {
                    let quoted = format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
                    let fix = hgl_ai_config::login::sign_in(runtime, &quoted).map_or_else(
                        || "use a claude or codex login profile".to_string(),
                        |(login, status)| format!("run {login}; then {status}"),
                    );
                    Check::fail(&name, "not signed in", fix)
                } else {
                    if runtime == Runtime::Codex {
                        codex_logins.push((profile_name.clone(), path.clone()));
                    }
                    Check::ok(
                        &name,
                        "private login directory and saved credentials present",
                    )
                }
            } else {
                Check::fail(&name, "invalid profile", "fix the profile configuration")
            };
            out.push(check);
        }
        // A login profile's CLI reads its skills from the profile's directory
        // (hgl-ai#2453). A warning: a seat still runs, without the fleet skill.
        for (profile, rt, file) in skill::profile_skill_paths(env, cfg) {
            // A refused or missing directory fails its profile check above.
            let Ok(file) = file else {
                continue;
            };
            let name = format!("skill {rt} (profile {profile})");
            let shown = env.contract(&file);
            out.push(match skill::status_at(sys, &file) {
                Status::Current => Check::ok(name, shown),
                Status::Stale => {
                    Check::warn(name, format!("{shown} is outdated"), reinstall.clone())
                }
                Status::Missing => Check::warn(name, format!("no {shown}"), reinstall.clone()),
            });
        }
    }

    if let Some(c) = &cfg {
        if let Some(config) = &c.slack {
            out.push(match &config.status_channel {
                Some(id) => Check::ok("Slack status channel", format!("[slack] status_channel = {id}")),
                None => Check::warn(
                    "Slack status channel",
                    "[slack] status_channel is unset; hourly digests are disabled",
                    "to enable digests, invite the bot to a separate private channel and set [slack] status_channel to its ID",
                ),
            });
        }
        let system_units = c
            .server
            .as_ref()
            .is_some_and(|s| s.units == hgl_ai_config::Units::System);
        let slack =
            (system_units && c.slack.is_some()) || su.as_ref().is_some_and(|user| user.slack);
        // The server user (a system install) has no client of its own, nor has an
        // installer whose client is another user.
        let mut svcs = Vec::new();
        if !system_units && client_user.is_none() {
            if !no_seats {
                svcs.push((Service::Bridge, reinstall.clone()));
            }
            svcs.push((Service::Builder, reinstall.clone()));
        }
        if c.server.is_some() || su.is_some() {
            svcs.push((Service::Hub, "`hgl-ai server install`".into()));
            svcs.push((Service::Scheduler, "`hgl-ai server install`".into()));
            svcs.push((Service::Coord, "`hgl-ai server install`".into()));
            svcs.push((
                Service::Console,
                "`hgl-ai server install --console-url https://<stable name>`".into(),
            ));
        }
        if slack {
            svcs.push((Service::Slack, "`hgl-ai server install --slack`".into()));
        }
        // The client's own services (bridge, builder) are never the server user's.
        let client = |s: Service| matches!(s, Service::Bridge | Service::Builder);
        let system = |s: Service| system_units || (!client(s) && su.is_some());
        // This user's builder service, where it has one (BUILD-16's role check below).
        let mut builder_state = None;
        for (s, install) in svcs {
            let name = format!("service {}", s.short());
            // launchctl print only knows loaded jobs. A daemon plist can still
            // be installed when bootstrap failed, and leftover GUI plists can
            // outlive migration.
            if env.os == crate::Os::MacOs && client(s) {
                let state = service::system_state(sys, s);
                if s == Service::Builder {
                    builder_state = Some(state);
                }
                let account = service::system_account(sys, s);
                // The builder's selected daemon of its two (hgl-ai#1122).
                let plist = service::daemon_plist(sys, s);
                if state != State::NotInstalled || account.is_some() || sys.exists(&plist) {
                    let user = account.as_ref().map(|(user, _)| user.as_str());
                    let expected = match s {
                        Service::Builder => c.builder.user.as_deref(),
                        _ => None,
                    };
                    out.push(if expected.is_some() && expected != user {
                        Check::fail(
                            name,
                            "system service user differs from the configured account",
                            "correct the LaunchDaemon UserName",
                        )
                    } else {
                        let mut detail =
                            user.map_or_else(|| "system".into(), |u| format!("system, user {u}"));
                        if let Some(daemons) = service::daemon_pair::detail(sys, s) {
                            detail.push_str(&format!("; {daemons}"));
                        }
                        match state {
                            State::Running => Check::ok(name, format!("running ({detail})")),
                            State::Stopped => Check::fail(
                                name,
                                format!("installed, not running ({detail})"),
                                service::system_log_hint(env.os, s),
                            ),
                            State::Unloaded | State::NotInstalled => Check::fail(
                                name,
                                format!("installed, not loaded ({detail})"),
                                format!(
                                    "run `sudo launchctl bootstrap system {}`",
                                    plist.display()
                                ),
                            ),
                        }
                    });
                    if service::system_log_unsafe(sys, s).is_some() {
                        out.push(Check::fail(
                            format!("service {} log", s.short()),
                            "daemon log is outside the root-owned log directory",
                            "rerun the macOS client installer as the owner",
                        ));
                    }
                    continue;
                }
            }
            if s == Service::Builder
                && let Some(user) = c.builder.user.as_deref()
            {
                // Query the system manager once, including its configured service user.
                let result = match env.os {
                    crate::Os::Linux => sys
                        .query(
                            &Cmd::new("systemctl")
                                .args([
                                    "--no-ask-password",
                                    "show",
                                    "-p",
                                    "LoadState,ActiveState,User",
                                    &s.unit(),
                                ])
                                .timeout(PROBE),
                        )
                        .ok()
                        .filter(|o| o.ok()),
                    crate::Os::MacOs => None,
                };
                if let Some(o) = &result
                    && o.stdout.lines().any(|l| l.trim() == "LoadState=loaded")
                {
                    let matches_user = o.stdout.lines().any(|l| l.trim() == format!("User={user}"));
                    let active = o.stdout.lines().any(|l| l.trim() == "ActiveState=active");
                    out.push(if !matches_user {
                        Check::fail(
                            name,
                            format!("system service user does not match {user}"),
                            "correct the system service User",
                        )
                    } else if active {
                        Check::ok(name, format!("running (system, user {user})"))
                    } else {
                        Check::fail(
                            name,
                            format!("not running (system, user {user})"),
                            format!("check the builder service as {user}"),
                        )
                    });
                    if active
                        && matches_user
                        && let Some(pid) = systemd_main_pid(sys, &s.unit())
                        && let Some(check) = nofile_check(sys, s, pid)
                    {
                        out.push(check);
                    }
                    continue;
                }
                if Some(user) != me.as_deref() {
                    let uid = sys
                        .query(&Cmd::new("id").args(["-u", user]).timeout(PROBE))
                        .ok()
                        .filter(|o| o.ok())
                        .map(|o| o.stdout.trim().to_string());
                    let result = uid.and_then(|uid| {
                        let cmd = match env.os {
                            // Either unit of the pair may be the selected one (hgl-ai#1122).
                            crate::Os::Linux => Cmd::new("systemctl").args([
                                "--user",
                                "--machine",
                                &format!("{user}@"),
                                "--no-ask-password",
                                "show",
                                "-p",
                                "Id,LoadState,ActiveState,MainPID",
                                &s.unit(),
                                "hgl-ai-builder-next.service",
                            ]),
                            crate::Os::MacOs => Cmd::new("launchctl").args([
                                "print",
                                &format!("gui/{uid}/{}", service::launchd_label(sys, s, false)),
                            ]),
                        };
                        sys.query(&cmd.timeout(PROBE)).ok().filter(|o| o.ok())
                    });
                    let pids = result
                        .as_ref()
                        .map(|o| active_pids(&o.stdout))
                        .unwrap_or_default();
                    out.push(match result {
                        Some(o)
                            if o.stdout.lines().any(|l| {
                                matches!(l.trim(), "ActiveState=active" | "state = running")
                            }) =>
                        {
                            let units = active_units(&o.stdout);
                            Check::ok(
                                name,
                                if units.is_empty() {
                                    format!("running (user {user})")
                                } else {
                                    format!("running (user {user}, {})", units.join("; "))
                                },
                            )
                        }
                        Some(_) => Check::fail(
                            name,
                            format!("not running (user {user})"),
                            format!("check the builder service as {user}"),
                        ),
                        None => Check::new(
                            name,
                            Level::Warn,
                            format!("cannot check user {user}'s builder service"),
                            None,
                        ),
                    });
                    for pid in pids {
                        if let Some(check) = nofile_check(sys, s, pid) {
                            out.push(check);
                        }
                    }
                    continue;
                }
            }
            let local = if system(s) {
                State::NotInstalled
            } else {
                service::state(sys, s)
            };
            let use_system = system(s)
                || (s == Service::Builder
                    && c.builder.user.is_none()
                    && env.os == crate::Os::Linux
                    && local == State::NotInstalled
                    && service::system_state(sys, s) != State::NotInstalled);
            let st = if use_system {
                service::system_state(sys, s)
            } else {
                local
            };
            if s == Service::Builder {
                builder_state = Some(st);
            }
            let hint = if use_system {
                let start = match env.os {
                    crate::Os::Linux => format!("`sudo systemctl start {}`", s.unit()),
                    crate::Os::MacOs => format!(
                        "`sudo launchctl kickstart system/{}`",
                        service::daemon_label(sys, s)
                    ),
                };
                format!("{start}; logs: {}", service::system_log_hint(env.os, s))
            } else {
                format!("`{}`", service::start_hint(sys, s))
            };
            // hgl-ai#1195: the other unit of the pair serves; the fix adopts it, never
            // starts the selected one beside it.
            let mismatch = (!use_system && st == State::Stopped)
                .then(|| service::slot_mismatch(sys, s))
                .flatten();
            out.push(match st {
                State::Stopped if mismatch.is_some() => {
                    let m = mismatch.as_ref().expect("checked");
                    Check::warn(
                        name,
                        format!(
                            "running ({}); the selection names {}, which is not running",
                            m.running, m.selected
                        ),
                        "`hgl-ai client start` selects the running unit and starts no second one",
                    )
                }
                State::Running => Check::ok(
                    name,
                    if use_system {
                        match (s, service::system_account(sys, s)) {
                            (Service::Builder, Some((user, _))) => {
                                format!("running (system, user {user})")
                            }
                            _ => "running (system)".to_string(),
                        }
                    } else if s == Service::Bridge {
                        bridge_running_detail(
                            sys,
                            live_hosts.as_deref().unwrap_or_default(),
                            &c.host,
                        )
                    } else if let Some(unit) = (s == Service::Builder)
                        .then(|| service::service_detail(sys, s))
                        .flatten()
                    {
                        format!("running ({unit})")
                    } else {
                        "running".to_string()
                    },
                ),
                State::Stopped => Check::fail(name, "installed, not running", hint),
                State::Unloaded => Check::fail(
                    name,
                    "installed, not loaded",
                    format!(
                        "`sudo launchctl bootstrap system {}`",
                        service::system_unit_path(sys, s).display()
                    ),
                ),
                State::NotInstalled if s == Service::Coord => {
                    Check::new(name, Level::Warn, "not installed on this hub host", None)
                }
                State::NotInstalled if s == Service::Scheduler => {
                    Check::warn(name, "not installed on this hub host", install)
                }
                State::NotInstalled if s == Service::Console => Check::warn(
                    name,
                    "not installed on this hub host; the owner has no console",
                    install,
                ),
                State::NotInstalled if s == Service::Builder => Check::new(
                    name,
                    Level::Warn,
                    "not installed (`client install --no-builder`?)",
                    None,
                ),
                State::NotInstalled => Check::fail(name, "not installed", install),
            });
            if use_system
                && st != State::NotInstalled
                && let Some(why) = service::system_log_unsafe(sys, s)
            {
                out.push(Check::fail(
                    format!("service {} log", s.short()),
                    format!("{why}: root opens it in the server user's home (hgl-ai#63)"),
                    crate::system::LOG_UPGRADE,
                ));
            }
            if (st == State::Running || mismatch.is_some())
                && matches!(s, Service::Bridge | Service::Builder)
            {
                let pid = if let Some(m) = &mismatch {
                    m.running_pid
                } else if use_system {
                    systemd_main_pid(sys, &s.unit())
                } else {
                    service::running_pid(sys, s)
                };
                if let Some(check) = pid.and_then(|pid| nofile_check(sys, s, pid)) {
                    out.push(check);
                }
            }
        }
        // Another account's builder is checked by that account's doctor.
        if check_builder_role
            && builder_state.is_some_and(|st| st != State::NotInstalled)
            && c.builder
                .user
                .as_deref()
                .is_none_or(|u| Some(u) == me.as_deref())
        {
            out.push(builder_role_check(sys, hub, c).await);
        }
        if let Some(con) = &c.console {
            out.extend(console_checks(sys, con));
        }
        if c.builder.worktree && !c.seats.is_empty() && client_user.is_none() {
            out.extend(worktree_builder_checks(sys, c, me.as_deref()));
        }
        out.extend(separation_checks(
            sys,
            c,
            su.as_ref(),
            client_user.is_none(),
        ));
        if !server_side && client_user.is_none() {
            out.extend(train::train_checks(sys, hub, c).await);
        }
        // Lingering keeps the client's user services up: none here on the server side,
        // nor for an installer whose client is another user.
        if !server_side
            && client_user.is_none()
            && let Ok(Some(on)) = service::linger(sys, false)
        {
            out.push(if on {
                Check::ok("lingering", "on")
            } else {
                Check::warn(
                    "lingering",
                    "off; services stop at logout",
                    "`loginctl enable-linger`",
                )
            });
        }

        let wr = env.expand(&c.paths.work_root);
        let shown = &c.paths.work_root;
        out.push(if server_side {
            Check::ok("work_root", "none on the server side")
        } else if let Some(u) = &client_user {
            Check::ok("work_root", format!("none here: the client runs as {u}"))
        } else if !sys.exists(&wr) {
            Check::fail(
                "work_root",
                format!("no {shown}"),
                format!("`mkdir -p {shown}`"),
            )
        } else {
            match free_gb(sys, &wr) {
                Some(g) if g < c.limits.min_free_gb => Check::fail(
                    "work_root",
                    format!(
                        "{shown}: {g} GB free, below min_free_gb {}",
                        c.limits.min_free_gb
                    ),
                    "free space, or `hgl-ai tree list --stale`",
                ),
                Some(g) => Check::ok("work_root", format!("{shown}: {g} GB free")),
                None => Check::new(
                    "work_root",
                    Level::Warn,
                    format!("{shown}: free space unknown"),
                    None,
                ),
            }
        });
        if sys.env().os != crate::Os::MacOs
            && sys.exists(&wr)
            && let Some(bin) = &signed_in_codex
            && sys.env().probe_credentials.present(Runtime::Codex)
        {
            out.extend(codex_checks(sys, bin, &wr, None));
        }
        if sys.env().os != crate::Os::MacOs
            && sys.exists(&wr)
            && let Some(bin) = &codex_bin
        {
            for (name, dir) in &codex_logins {
                let login = codex::CodexLogin { name, dir };
                out.extend(codex_checks(sys, bin, &wr, Some(&login)));
            }
        }
    }

    let tool = |name: &str| sys.which(name);
    if !no_client {
        out.push(match tool("tmux") {
            Some(p) => Check::ok("tmux", p.display().to_string()),
            None => Check::warn(
                "tmux",
                "not on PATH; `hgl-ai agent start` needs it",
                "install tmux",
            ),
        });
    }
    if builder_only
        && let Some(credential) = cfg.as_ref().and_then(|c| c.builder.credential.as_deref())
    {
        let path = env.expand(credential);
        let uid = sys
            .query(&Cmd::new("id").arg("-u"))
            .ok()
            .filter(|o| o.ok())
            .and_then(|o| o.stdout.trim().parse::<u32>().ok());
        let meta = std::fs::symlink_metadata(&path)
            .ok()
            .map(|meta| CredentialMeta {
                is_file: meta.is_file(),
                mode: meta.mode(),
                uid: meta.uid(),
            });
        out.push(builder_credential_check(credential, meta, uid));
    }
    if let Some(c) = cfg.as_ref()
        && let Some(check) = deps::dependency_cache(sys, c)
    {
        out.push(check);
    }
    // `gh` with the token the coordinator uses (`[github] token_file`), when there is one.
    let token_file = cfg.as_ref().and_then(|c| c.github.token_file.clone());
    let mut gh_token = None;
    if let Some(tf) = &token_file {
        let p = env.expand(tf);
        out.push(match sys.mode(&p) {
            Err(_) => Check::fail(
                "github token",
                format!("no {tf}"),
                "write the coordinator's bot token there, mode 0600 (see docs/install.md#credentials)",
            ),
            Ok(m) if !token::mode_ok(m) => Check::fail(
                "github token",
                format!("{tf} has mode {m:o}"),
                format!("`chmod 600 {tf}`"),
            ),
            Ok(_) => match sys.read_to_string(&p) {
                Ok(t) if !t.trim().is_empty() => {
                    gh_token = Some(t.trim().to_string());
                    Check::ok("github token", format!("{tf} (mode 600)"))
                }
                _ => Check::fail(
                    "github token",
                    format!("{tf} is empty"),
                    "write the token there",
                ),
            },
        });
    }
    // Each forge serving a repository posts the fleet's comments as its token's account,
    // which must be a note author for its Ready to be read (hgl-ai#1905).
    if !local
        && let Some(c) = cfg.as_ref()
        && let Ok(http) = hgl_ai_forge::http::Http::without_idle_pool()
    {
        out.extend(note_authors::checks(sys, c, std::sync::Arc::new(http)).await);
    }
    out.push(git_check(sys, cfg.is_some() && !no_client));
    if !builder_only && let Some(check) = cfg.as_ref().and_then(forge_table_check) {
        out.push(check);
    }
    // `gh` is the client's (and, with a token, the coordinator's).
    if builder_only || (client_user.is_some() && token_file.is_none()) {
        return out;
    }
    // A fleet whose every repository another forge serves asks GitHub nothing, so `gh`
    // needs no credential (hgl-ai#1262).
    let gh = github_host(cfg.as_ref()).and_then(|host| {
        // The legacy token file is issued by the public host. A named destination
        // without that file uses the login saved for its own CLI hostname.
        let public = hgl_ai_forge::exec::GITHUB_HOST;
        let host = if token_file.is_some() { public } else { &host };
        authenticated_gh(
            sys,
            tool("gh"),
            token_file.is_some(),
            gh_token.as_deref(),
            env.probe_credentials.github(host, public),
            host,
            &mut out,
        )
    });
    // Each recipe source is read through the forge port, wherever it resolves (#839).
    if let (Some(cfg), Some(files)) = (&cfg, files) {
        out.extend(recipe_checks(hub, cfg, files).await);
    }
    if !local
        && let (Some(gh), Some(cfg), Some(token)) = (&gh, &cfg, gh_token)
        && cfg
            .github
            .repos
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case("hgl-ai"))
    {
        match cfg.resolve_forge_repo("hgl-ai") {
            Ok(resolved) if resolved.provider.is_github() => {
                out.push(github_tier_labels(sys, gh, &resolved.owner, token));
            }
            // A repository another forge serves has no GitHub tier labels to probe
            // (hgl-ai#1738), whatever else makes `gh` available.
            Ok(_) => {}
            Err(_) => out.push(Check::fail(
                "github tier labels",
                "could not resolve the hgl-ai forge owner",
                "configure hgl-ai in github.repos and its forge profile",
            )),
        }
    }
    out
}

/// With no `[forge]` table every repository resolves to GitHub by default, so its commands
/// ask `gh`. That is a valid GitHub setup, so the row informs and asks for nothing; it says
/// what their sign-in refusal says (hgl-ai#1894).
fn forge_table_check(cfg: &Config) -> Option<Check> {
    if cfg.forge.is_some() || cfg.github.repos.is_empty() {
        return None;
    }
    Some(Check::ok(
        "forge profile",
        format!(
            "no `[forge]` table: {} resolve to GitHub by default (if another forge serves \
             them, a `[forge]` default profile routes them there)",
            cfg.github.repos.join(", ")
        ),
    ))
}

/// One configured GitHub CLI host to probe, or the legacy host for an empty inventory.
fn github_host(cfg: Option<&Config>) -> Option<String> {
    let Some(cfg) = cfg.filter(|cfg| !cfg.github.repos.is_empty()) else {
        return Some(hgl_ai_forge::exec::GITHUB_HOST.into());
    };
    cfg.github
        .repos
        .iter()
        .find_map(|repo| github_serves(cfg, repo))
        // A configured release target reaches GitHub through `gh` whatever serves the
        // repositories (hgl-ai#1738).
        .or_else(|| {
            cfg.release
                .is_some()
                .then(|| hgl_ai_forge::exec::GITHUB_HOST.to_owned())
        })
}

/// The host `gh` asks for `repo` when GitHub serves it; `None` for another forge's.
fn github_serves(cfg: &Config, repo: &str) -> Option<String> {
    let resolved =
        hgl_ai_forge::forge::ResolvedRepo::from_config(cfg.resolve_forge_repo(repo).ok()?);
    if !resolved.provider.is_github() {
        return None;
    }
    hgl_ai_forge::exec::host_for_resolved(&resolved)
        .ok()
        .map(str::to_owned)
}

/// Checks `gh` on PATH and its authentication; the path when it is ready for unattended use.
fn authenticated_gh(
    sys: &dyn System,
    gh: Option<PathBuf>,
    token_file: bool,
    gh_token: Option<&str>,
    keyring_allowed: bool,
    host: &str,
    out: &mut Vec<Check>,
) -> Option<PathBuf> {
    let Some(gh) = gh else {
        out.push(Check::fail("gh", "not on PATH", "install gh"));
        return None;
    };
    if gh_token.is_none() && (token_file || !keyring_allowed) {
        out.push(Check::fail(
            "gh",
            "no GitHub credential for unattended gh (GH_TOKEN, `[github] token_file` or gh's own sign-in; operator commands can use the keyring)",
            "give each forge-served repository a `[forge]` profile; else configure the fleet bot's GitHub credential",
        ));
        return None;
    }
    let auth = Cmd::unattended(gh.display().to_string())
        .env("GH_PROMPT_DISABLED", "1")
        .args(["auth", "status", "--hostname", host])
        .timeout(PROBE);
    let auth = match gh_token {
        Some(t) => auth.env("GH_TOKEN", t),
        None => auth,
    };
    let check = match sys.query(&auth) {
        Ok(o) if o.ok() => Check::ok("gh", format!("{} (authenticated)", gh.display())),
        Ok(o) if o.timed_out => Check::new("gh", Level::Warn, "`gh auth status` timed out", None),
        _ if token_file => Check::fail(
            "gh",
            "`gh auth status` failed with the token in [github] token_file",
            "renew the token",
        ),
        _ => Check::fail("gh", "`gh auth status` failed", "`gh auth login`"),
    };
    let authenticated = check.level == Level::Ok;
    out.push(check);
    authenticated.then_some(gh)
}

#[derive(Debug, Clone, Copy)]
struct CredentialMeta {
    is_file: bool,
    mode: u32,
    uid: u32,
}

fn seat_credential_role_check(role: Option<&str>) -> Check {
    if role == Some("builder") {
        Check::fail(
            "seat credential separation",
            "the seat's hub credential has the builder role",
            "give the seat a seat-role credential; keep the builder credential private",
        )
    } else {
        Check::ok(
            "seat credential separation",
            "the seat's hub credential does not have the builder role",
        )
    }
}

fn credential_unreadable_check(path: &Path, readable: bool) -> Check {
    if readable {
        Check::fail(
            "builder credential separation",
            format!("{} is readable by the seat user", path.display()),
            "make the builder home private and its credential mode 0600",
        )
    } else {
        Check::ok(
            "builder credential separation",
            format!("{} is unreadable by the seat user", path.display()),
        )
    }
}

fn worktree_builder_checks(sys: &dyn System, cfg: &Config, me: Option<&str>) -> Vec<Check> {
    let fix = "install this host's builder as a separate user with a private credential";
    let user = cfg.builder.user.as_deref();
    let uid = |user: Option<&str>| {
        let cmd = match user {
            Some(user) => Cmd::new("id").args(["-u", user]),
            None => Cmd::new("id").arg("-u"),
        };
        sys.query(&cmd.timeout(PROBE))
            .ok()
            .filter(|o| o.ok())
            .and_then(|o| o.stdout.trim().parse::<u32>().ok())
    };
    let me_uid = uid(None);
    let builder_uid = user.and_then(|user| uid(Some(user)));
    let separated = match (user, me, me_uid, builder_uid) {
        (Some(user), Some(me), Some(me_uid), Some(builder_uid))
            if user != me && me_uid != builder_uid =>
        {
            Check::ok(
                "builder user separation",
                format!(
                    "seats run as {me} (uid {me_uid}); the builder as {user} (uid {builder_uid})"
                ),
            )
        }
        _ => Check::fail(
            "builder user separation",
            "worktree routing needs a running builder user distinct from the seat user",
            fix,
        ),
    };
    let own_role = token::read_credential(sys, &sys.env().expand(&cfg.hub.token_file))
        .ok()
        .flatten()
        .and_then(|credential| credential.role().map(str::to_string));
    let credential_path = match cfg.builder.credential.as_deref() {
        Some(path) => Some(sys.env().expand(path)),
        None => user.and_then(|user| {
            crate::system::home_of(sys, user)
                .map(|home| crate::system::Layout::new(sys, home).client_cred())
        }),
    };
    let credential_check = match credential_path {
        Some(path) => credential_unreadable_check(&path, sys.can_read(&path)),
        None => Check::fail(
            "builder credential separation",
            "cannot find the builder's home to check its credential is unreadable by seats",
            fix,
        ),
    };
    vec![
        separated,
        seat_credential_role_check(own_role.as_deref()),
        credential_check,
        snapshot_reach_check(sys, cfg, builder_uid, user),
    ]
}

/// hgl-ai#1926: the builder user reads and removes the bundles seats stage, so it must
/// reach the snapshot directory without the seat's home being opened to it.
fn snapshot_reach_check(
    sys: &dyn System,
    cfg: &Config,
    builder_uid: Option<u32>,
    user: Option<&str>,
) -> Check {
    let name = "builder snapshot dir";
    let dir = match &cfg.builder.snapshot_dir {
        Some(dir) => PathBuf::from(dir),
        None => sys.env().expand(&cfg.paths.work_root).join("snapshots"),
    };
    let fix = "set [builder] snapshot_dir in the seat and builder configurations to a directory \
               outside the seat home that the builder user can search and write";
    let (Some(uid), Some(user)) = (builder_uid, user) else {
        return Check::fail(
            name,
            format!(
                "cannot resolve the builder user to check it reaches {}",
                dir.display()
            ),
            fix,
        );
    };
    let gids = sys
        .query(&Cmd::new("id").args(["-G", user]).timeout(PROBE))
        .ok()
        .filter(|o| o.ok())
        .map(|o| {
            o.stdout
                .split_whitespace()
                .filter_map(|g| g.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let who = hgl_ai_config::builder::Account { uid, gids };
    match hgl_ai_config::builder::snapshot_dir_unreachable(&dir, &who, |p| sys.entry(p)) {
        None => Check::ok(name, format!("{user} reaches {}", dir.display())),
        Some(why) => Check::fail(name, format!("builder {user}: {why}"), fix),
    }
}

/// Evaluates the `builder credential` check from `symlink_metadata` fields and the current UID.
fn builder_credential_check(
    credential: &str,
    meta: Option<CredentialMeta>,
    uid: Option<u32>,
) -> Check {
    match (meta, uid) {
        (Some(meta), Some(me)) if meta.is_file && meta.mode & 0o7777 == 0o600 && meta.uid == me => {
            Check::ok(
                "builder credential",
                format!("{credential} (mode 600, own)"),
            )
        }
        _ => Check::fail(
            "builder credential",
            format!("{credential} must be owned by this user with mode 600"),
            format!("check ownership and `chmod 600 {credential}`"),
        ),
    }
}

/// BUILD-16: the builder serves only as a hub user that may write `HGL_VERDICTS` (the
/// probe of BUILD-15), with the credential `builder run` connects with. A hub with one
/// shared token passes.
async fn builder_role_check(sys: &dyn System, hub: &impl Hub, c: &Config) -> Check {
    let name = "builder role";
    let shown = c.builder.credential.as_ref().unwrap_or(&c.hub.token_file);
    let path = sys.env().expand(shown);
    let credential = match token::read_credential(sys, &path) {
        Ok(Some(credential)) => credential,
        _ => {
            return Check::fail(
                name,
                format!("cannot read {shown}"),
                "install the builder's hub credential there, mode 600",
            );
        }
    };
    if credential.is_token() {
        return Check::ok(name, "shared token: any client may write verdicts");
    }
    let mut probe = c.clone();
    probe.hub.token_file = path.display().to_string();
    match hub.builder_role(&probe, credential).await {
        Ok(None) => Check::ok(name, format!("{shown} may write HGL_VERDICTS")),
        Ok(Some(reason)) => Check::fail(
            name,
            format!("{shown}: the builder starts no lane (docs/build.md BUILD-16): {reason}"),
            "give the builder a `builder` hub user in [builder] credential, then restart it",
        ),
        Err(e) => Check::warn(
            name,
            format!("cannot probe {shown}: {e}"),
            "check the link to the hub and the credential",
        ),
    }
}

// The lander's private config is readable by the installed helper.
fn landing_train_check(sys: &dyn System, repo: &str) -> Check {
    let name = format!("landing train {repo}");
    let cmd = Cmd::new("/usr/bin/sudo")
        .args([
            "-n",
            "-u",
            &sys.env().install.lander_user,
            "--",
            crate::LANDING_HELPER,
            "--check-train",
            repo,
        ])
        .timeout(PROBE)
        .bounded_output(1024);
    match sys.query(&cmd) {
        Ok(out) if out.ok() => Check::ok(name, "enabled in the landing configuration"),
        Ok(out) if out.code == Some(3) => Check::fail(
            name,
            "repository is not enabled for train landing",
            format!(
                "in landing.toml, list {repo} in github.repos and set train = true in [github.gate.\"{repo}\"]"
            ),
        ),
        _ => Check::fail(
            name,
            "could not check the landing configuration",
            "verify the installed landing helper, binary, configuration and sudo access",
        ),
    }
}

// Inspect presence, not values: an explicitly configured empty map disables defaults.
fn github_defaults_check(text: &str, cfg: &Config) -> Check {
    let parsed = text.parse::<toml::Value>().ok();
    let github = parsed.as_ref().and_then(|v| v.get("github"));
    let forge_supplies_owner = cfg
        .forge
        .as_ref()
        .is_some_and(|forge| forge.default_profile.is_some() || !cfg.github.repos.is_empty())
        && cfg.resolve_forge_repos().is_ok();
    let mut missing: Vec<&str> = ["owner", "repos", "wrapper", "gate"]
        .into_iter()
        .filter(|key| {
            github.and_then(|g| g.get(key)).is_none() && (*key != "owner" || !forge_supplies_owner)
        })
        .collect();
    if (cfg.github.repos.iter().any(|r| r == "hgl-ai") || cfg.github.gate.contains_key("hgl-ai"))
        && github
            .and_then(|g| g.get("gate"))
            .and_then(|g| g.get("hgl-ai"))
            .and_then(|g| g.get("tier3_paths"))
            .is_none()
    {
        missing.push("gate.hgl-ai.tier3_paths");
    }
    if missing.is_empty() {
        Check::ok("github defaults", "migration settings are explicit")
    } else {
        Check::warn(
            "github defaults",
            format!("compiled defaults in use: {}", missing.join(", ")),
            "set these [github] keys explicitly, or owner in the selected forge profiles; see examples/hgl-github.toml for the HGL fleet",
        )
    }
}

// Task trees use `git show-ref --exists` (2.43.0) to distinguish missing refs
// from lookup failures. `merge-tree --write-tree` (2.38.0) and
// `merge --no-overwrite-ignore` (1.7.9) already work at this floor.
const MIN_TASK_GIT: (u32, u32, u32) = (2, 43, 0);

fn git_check(sys: &dyn System, seat_host: bool) -> Check {
    let git = if seat_host && let Some(path) = service::recorded_path(sys, Service::Bridge) {
        sys.which_on(&path, "git")
    } else {
        sys.which("git")
    };
    let Some(git) = git else {
        return Check::fail("git", "not on PATH", "install git");
    };
    if !seat_host {
        return Check::ok("git", git.display().to_string());
    }

    let (major, minor, patch) = MIN_TASK_GIT;
    let fix = format!("install Git {major}.{minor}.{patch} or newer on the bridge's PATH");
    let cmd = Cmd::new(git.display().to_string())
        .arg("--version")
        .timeout(PROBE);
    let output = match sys.query(&cmd) {
        Ok(o) if o.ok() => o,
        Ok(o) if o.timed_out => return Check::fail("git", "`git --version` timed out", fix),
        _ => return Check::fail("git", "`git --version` failed", fix),
    };
    let Some((major, minor, patch)) = git_version(&output.stdout) else {
        return Check::fail(
            "git",
            "could not read the version from `git --version`",
            fix,
        );
    };
    let installed = format!("Git {major}.{minor}.{patch}");
    if (major, minor, patch) < MIN_TASK_GIT {
        Check::fail("git", format!("{installed} is too old for task trees"), fix)
    } else {
        Check::ok("git", installed)
    }
}

fn git_version(stdout: &str) -> Option<(u32, u32, u32)> {
    // Use only the numeric version. Git distributions can append vendor text.
    let version = stdout
        .strip_prefix("git version ")?
        .split_whitespace()
        .next()?;
    let mut parts = version.split(['-', '+']).next()?.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

fn github_tier_labels(sys: &dyn System, gh: &Path, owner: &str, token: String) -> Check {
    const NAME: &str = "github tier labels";
    if owner.is_empty()
        || !owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Check::fail(NAME, "invalid GitHub owner", "correct [github] owner");
    }
    let repo = format!("repos/{owner}/hgl-ai");
    let api = Cmd::unattended(gh.display().to_string())
        .args(["api", "--hostname", "github.com"])
        .env("GH_TOKEN", token)
        .env("GH_DEBUG", "")
        .env("GH_PROMPT_DISABLED", "1")
        .timeout(PROBE);
    let list = api.clone().args([
        format!("{repo}/pulls?state=all&per_page=1"),
        "--jq".into(),
        ".[0].number // empty".into(),
    ]);
    let number = match sys.query(&list) {
        Ok(out) if out.ok() => match out.stdout.trim().parse::<u64>() {
            Ok(number) if number > 0 => number,
            _ => {
                return Check::warn(
                    NAME,
                    "no pull request available for the probe",
                    "rerun doctor when a pull request exists",
                );
            }
        },
        _ => {
            return Check::warn(
                NAME,
                "could not read a pull request for the probe",
                "check GitHub reachability and the coordinator's Pull requests: read access",
            );
        }
    };
    // The label write route checks access before looking up the label. A blank label
    // cannot exist, so the specific missing-label response exercises it without a change.
    let probe = api
        .args(["-X", "DELETE"])
        .arg(format!("{repo}/issues/{number}/labels/%20"));
    match sys.query(&probe) {
        Ok(out)
            if out.stderr.contains("(HTTP 404)")
                && serde_json::from_str::<serde_json::Value>(&out.stdout)
                    .is_ok_and(|body| body["message"].as_str() == Some("Label does not exist")) =>
        {
            Check::ok(NAME, "coordinator can write hgl-ai PR labels")
        }
        Ok(out) if out.timed_out => {
            Check::warn(NAME, "label write probe timed out", "retry doctor")
        }
        _ => Check::fail(
            NAME,
            "label write probe failed with the coordinator token",
            "ensure the token in [github] token_file has Issues: write on hgl-ai, then rerun doctor",
        ),
    }
}

/// The active units in `systemctl show -p Id,ActiveState,MainPID` output for several
/// units (blocks separated by blank lines): `<unit>, PID <pid>` each. During a builder
/// handover both units run: the outgoing one drains.
fn active_units(show: &str) -> Vec<String> {
    show.split("\n\n")
        .filter(|block| block.lines().any(|l| l.trim() == "ActiveState=active"))
        .filter_map(|block| {
            let field = |k: &str| block.lines().find_map(|l| l.trim().strip_prefix(k));
            let id = field("Id=")?;
            Some(match field("MainPID=").filter(|p| *p != "0") {
                Some(pid) => format!("{id}, PID {pid}"),
                None => id.to_string(),
            })
        })
        .collect()
}

/// The main PIDs in `systemctl show` output blocks whose state is active.
fn active_pids(show: &str) -> Vec<u32> {
    show.split("\n\n")
        .filter(|block| block.lines().any(|l| l.trim() == "ActiveState=active"))
        .filter_map(|block| {
            block
                .lines()
                .find_map(|l| l.trim().strip_prefix("MainPID="))
                .and_then(|p| p.parse().ok())
                .filter(|p| *p > 0)
        })
        .collect()
}

/// The main PID systemd reports for `unit` under the system manager (Linux).
fn systemd_main_pid(sys: &dyn System, unit: &str) -> Option<u32> {
    if sys.env().os != crate::Os::Linux {
        return None;
    }
    sys.query(
        &Cmd::new("systemctl")
            .args(["show", "--property=MainPID", "--value", unit])
            .timeout(PROBE),
    )
    .ok()
    .filter(|o| o.ok())
    .and_then(|o| o.stdout.trim().parse::<u32>().ok())
    .filter(|pid| *pid > 0)
}

fn bridge_running_detail(
    sys: &dyn System,
    hosts: &[hgl_ai_proto::HostRecord],
    local_host: &str,
) -> String {
    let mut detail = "running".to_string();
    if let Some(unit) = service::service_detail(sys, Service::Bridge) {
        detail.push_str(&format!(" ({unit})"));
    }
    for record in hosts.iter().filter(|h| h.host == local_host) {
        let Some(bridge) = &record.bridge else {
            continue;
        };
        let seats = record
            .seats
            .iter()
            .map(|s| s.seat.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let turns = record.seats.iter().filter(|s| s.turn.is_some()).count();
        detail.push_str(&format!(". Bridge PID {}", bridge.pid));
        if bridge.upgrading {
            detail.push_str(&format!(" upgrading, {turns} turns left"));
        }
        if !seats.is_empty() {
            detail.push_str(&format!(" serves {seats}"));
        }
    }
    detail
}

/// `hub version`: landings fence their records only on nats-server 2.11.7 or later
/// ([`hgl_ai_bus::FENCE_MIN_SERVER`]); below it a landing does not start, and the hub must
/// never be taken below it while landings run (docs/protocol.md §8).
fn hub_version_check(version: &str) -> Check {
    let shown: String = version.chars().take(40).collect();
    let (a, b, c) = hgl_ai_bus::FENCE_MIN_SERVER;
    if hgl_ai_bus::fence_supported(version) {
        Check::ok("hub version", format!("nats-server {shown}"))
    } else {
        Check::fail(
            "hub version",
            format!(
                "nats-server {shown} is below {a}.{b}.{c}: landings cannot fence their records"
            ),
            format!("upgrade nats-server to {a}.{b}.{c} or later, with no landing running"),
        )
    }
}

/// Evaluate scheduler heartbeat and schedule overdue status at `now` (hgl-ai#1018).
pub fn scheduler_check_at(
    health: &crate::hub::SchedulerHealth,
    now: hgl_ai_proto::timer::Secs,
) -> Check {
    use hgl_ai_proto::timer::HB_STALE;
    let total = health.schedules.len();
    let Some(hb) = &health.hb else {
        return Check::warn(
            "scheduler",
            format!("no scheduler heartbeat recorded ({total} schedules)"),
            "start the scheduler service (`hgl-ai scheduler run` or `hgl-ai server install`)",
        );
    };
    let age = (now - hb.at).max(0);
    if age > HB_STALE {
        return Check::fail(
            "scheduler",
            format!(
                "heartbeat stale ({age}s old, last on {}, lease {})",
                hb.instance, hb.lease
            ),
            "check the scheduler service (`hgl-ai server status`)",
        );
    }
    let armed = health.schedules.iter().filter(|s| s.is_armed(now)).count();
    let overdue: Vec<&str> = health
        .schedules
        .iter()
        .filter(|s| s.is_overdue(now))
        .map(|s| s.name.as_str())
        .collect();
    if !overdue.is_empty() {
        return Check::warn(
            "scheduler",
            format!(
                "running on {} ({total} schedules, {} overdue: {})",
                hb.instance,
                overdue.len(),
                overdue.join(", ")
            ),
            "inspect overdue schedules with `hgl-ai schedule list`",
        );
    }
    Check::ok(
        "scheduler",
        format!(
            "running on {} (lease {}, {total} schedules, {armed} armed)",
            hb.instance, hb.lease
        ),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn scheduler_check_reports_missing_stale_overdue_and_healthy() {
        use super::*;
        use crate::hub::SchedulerHealth;
        use hgl_ai_proto::timer::{
            DesiredSchedule, HB_STALE, Hb, Schedule, ScheduleSource, ScheduleSpec, TimerName,
            reconcile_schedule,
        };

        let missing = scheduler_check_at(&SchedulerHealth::default(), 1000);
        assert_eq!(missing.level, Level::Warn);
        assert!(missing.detail.contains("no scheduler heartbeat"));

        let desired = DesiredSchedule {
            name: TimerName::new("watch").unwrap(),
            source: ScheduleSource::Config,
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 300,
                    offset: 0,
                },
                not_after: 60,
                grace: 60,
            },
            registered_at: None,
        };
        let (st, _) = reconcile_schedule(None, &desired, 1, 100);
        let hb = Hb {
            instance: "hub-1:7".into(),
            lease: 3,
            at: 200,
            created: 1,
            schedules: 1,
            armed: 1,
            overdue: 0,
        };

        let ok = scheduler_check_at(
            &SchedulerHealth {
                hb: Some(hb.clone()),
                schedules: vec![st.clone()],
            },
            250,
        );
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.detail.contains("1 schedules, 1 armed"));

        let overdue = scheduler_check_at(
            &SchedulerHealth {
                hb: Some(Hb {
                    at: 305,
                    ..hb.clone()
                }),
                schedules: vec![st.clone()],
            },
            310,
        );
        assert_eq!(overdue.level, Level::Warn);
        assert!(overdue.detail.contains("1 overdue: watch"));

        let stale = scheduler_check_at(
            &SchedulerHealth {
                hb: Some(hb),
                schedules: vec![st],
            },
            200 + HB_STALE + 1,
        );
        assert_eq!(stale.level, Level::Fail);
        assert!(stale.detail.contains("heartbeat stale"));
    }

    #[test]
    fn github_defaults_warns_for_omissions_and_accepts_explicit_settings() {
        use super::*;
        let minimal = "host = \"example\"\n";
        let cfg: Config = toml::from_str(minimal).unwrap();
        let check = github_defaults_check(minimal, &cfg);
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("owner") && !check.detail.contains("pins"));

        let example = format!(
            "{minimal}{}",
            include_str!("../../../examples/hgl-github.toml")
        );
        let cfg: Config = toml::from_str(&example).unwrap();
        assert_eq!(github_defaults_check(&example, &cfg).level, Level::Ok);

        let no_default = example.replace("default_profile = \"github\"\n", "");
        let cfg: Config = toml::from_str(&no_default).unwrap();
        let check = github_defaults_check(&no_default, &cfg);
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("owner"));

        let mut per_repo = example.replace("default_profile = \"github\"\n", "");
        for repo in &cfg.github.repos {
            per_repo.push_str(&format!("[forge.repos.{repo}]\nprofile = \"github\"\n"));
        }
        let cfg: Config = toml::from_str(&per_repo).unwrap();
        assert_eq!(github_defaults_check(&per_repo, &cfg).level, Level::Ok);

        let cfg: Config = toml::from_str(&example).unwrap();
        let missing_tier = example.replace("tier3_paths = [", "other_paths = [");
        let check = github_defaults_check(&missing_tier, &cfg);
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("gate.hgl-ai.tier3_paths"));
    }
    use std::path::PathBuf;

    use super::*;
    use crate::hub::fake::FakeHub;
    use crate::sys::fake::Fake;
    use crate::{Os, Output};

    /// Synthetic tier models for fixtures; never live deployment names (hgl-ai#850).
    pub(super) fn models()
    -> std::collections::BTreeMap<hgl_ai_proto::Family, hgl_ai_config::TierModels> {
        let m = |f: &str, b: &str, s: &str| hgl_ai_config::TierModels {
            frontier: f.into(),
            balanced: b.into(),
            fast: s.into(),
        };
        std::collections::BTreeMap::from([
            (
                hgl_ai_proto::Family::Claude,
                m(
                    "claude-test-frontier",
                    "claude-test-balanced",
                    "claude-test-fast",
                ),
            ),
            (
                hgl_ai_proto::Family::Gpt,
                m("gpt-test-frontier", "gpt-test-balanced", "gpt-test-fast"),
            ),
            (
                hgl_ai_proto::Family::Gemini,
                m(
                    "gemini-test-frontier",
                    "gemini-test-balanced",
                    "gemini-test-fast",
                ),
            ),
            (
                hgl_ai_proto::Family::Kimi,
                m("kimi-test/frontier", "kimi-test/balanced", "kimi-test/fast"),
            ),
        ])
    }

    const DF: &str = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 976762584 100 524288000 47% /home\n";

    #[test]
    fn df_parsing() {
        // 524288000 KiB is 536.9 GB: the bridge's unit, so the two agree at the threshold.
        assert_eq!(parse_df(DF), Some(536));
        assert_eq!(
            parse_df("Filesystem\nmy disk 10 1 2097152 1% /a b\n"),
            Some(2)
        );
        // 200.0 to 214.7 GB free: both say at least 200 (Carbon's finding 18).
        assert_eq!(
            parse_df("Filesystem\n/dev/x 1 1 195312500 1% /w\n"),
            Some(200)
        );
        assert_eq!(parse_df("garbage"), None);
    }

    #[test]
    fn parses_proc_nofile_limits() {
        let text = "\
Limit                     Soft Limit           Hard Limit           Units
Max open files            1024                 524288               files
Max locked memory         8388608              8388608              bytes
";
        assert_eq!(parse_nofile_limits(text), Some((1024, 524288)));
        assert_eq!(
            parse_nofile_limits("Max open files unlimited unlimited files"),
            Some((u64::MAX, u64::MAX))
        );
        assert_eq!(parse_nofile_limits("nothing to see"), None);
    }

    /// hgl-ai#1157: the daemons raise their own soft limit at startup; doctor reports a
    /// running one that still has a soft limit below its hard limit.
    #[tokio::test]
    async fn doctor_reports_a_low_soft_file_descriptor_limit() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let path = PathBuf::from("/proc/42/limits");
        let set = |limits: &str| {
            f.system_files
                .borrow_mut()
                .insert(path.clone(), limits.into());
            f.on(|c: &Cmd| {
                let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
                match (c.program.as_str(), a.as_slice()) {
                    ("systemctl", [_, "is-active", _]) => Output::success("active\n"),
                    ("systemctl", args) if args.contains(&"--property=MainPID") => {
                        Output::success("42\n")
                    }
                    _ => Output::success(""),
                }
            });
        };
        set("Max open files            1024                 524288               files\n");
        let cs = run(&f, &FakeHub::up()).await;
        for name in ["bridge file descriptors", "builder file descriptors"] {
            let c = check(&cs, name).unwrap_or_else(|| panic!("no check {name}"));
            assert_eq!(c.level, Level::Warn, "{c:?}");
            assert!(c.detail.contains("soft 1024, hard 524288"), "{c:?}");
            assert!(c.fix.as_deref().unwrap().contains("restart"), "{c:?}");
        }
        // The daemon raised the limit at startup: every descriptor the host allows.
        set("Max open files            524288               524288               files\n");
        let cs = run(&f, &FakeHub::up()).await;
        for name in ["bridge file descriptors", "builder file descriptors"] {
            let c = check(&cs, name).unwrap_or_else(|| panic!("no check {name}"));
            assert_eq!(c.level, Level::Ok, "{c:?}");
        }
    }

    #[test]
    fn lines() {
        assert_eq!(
            Check::ok("git", "/usr/bin/git").line(),
            "ok   git: /usr/bin/git"
        );
        assert_eq!(
            Check::fail("gh", "not on PATH", "install gh").line(),
            "FAIL gh: not on PATH; fix: install gh"
        );
    }

    #[tokio::test]
    async fn doctor_checks_only_delegated_train_repositories() {
        let dir = tempfile::tempdir().unwrap();
        let f = healthy(dir.path());
        let mut cfg = Config::load(&f.env.config_path).unwrap();
        cfg.github.repos = vec!["alpha".into(), "beta".into()];
        cfg.github.gate.entry("alpha".into()).or_default().train = true;
        let hub = FakeHub::up();
        for (sudo, code, expected) in [
            (false, 0, None),
            (true, 0, Some(Level::Ok)),
            (true, 3, Some(Level::Fail)),
            (true, 1, Some(Level::Fail)),
        ] {
            cfg.github.landing_via_sudo = sudo;
            crate::save_config(&f, &f.env, &cfg).unwrap();
            f.on(move |cmd| {
                if cmd.args.iter().any(|arg| arg == "--check-train") {
                    assert!(sudo);
                    assert_eq!(cmd.program, "/usr/bin/sudo");
                    assert_eq!(
                        cmd.args,
                        [
                            "-n",
                            "-u",
                            hgl_ai_config::install::InstallProfile::legacy()
                                .lander_user
                                .as_str(),
                            "--",
                            crate::LANDING_HELPER,
                            "--check-train",
                            "alpha"
                        ]
                    );
                    return Output::failure(code, "private marker");
                }
                Output::success("")
            });
            let checks = run(&f, &hub).await;
            let train = check(&checks, "landing train alpha");
            assert_eq!(train.map(|c| c.level), expected);
            if let Some(train) = train {
                assert!(!train.line().contains("private marker"));
                assert_eq!(train.line().contains("train = true"), code == 3);
            }
            assert!(check(&checks, "landing train beta").is_none());
        }
    }

    #[tokio::test]
    async fn seat_git_checks_version_on_bridge_path() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        f.env.path_var = "/usr/bin:/bin".into();
        let dir = d.path().join("git-bin");
        let git = f.tool_at("git", &dir);
        std::fs::write(
            service::unit_path(&f, Service::Bridge),
            format!(
                "[Service]\nEnvironment=\"PATH={dir}:/usr/bin:/bin\"\n",
                dir = dir.display()
            ),
        )
        .unwrap();
        let hub = FakeHub::up();
        for (output, level, detail) in [
            (
                Output::success("git version 2.42.10\n"),
                Level::Fail,
                "2.42.10",
            ),
            (Output::success("git version 2.43.0\n"), Level::Ok, "2.43.0"),
            (
                Output::success("git version 2.50.1 (Apple Git-155)\n"),
                Level::Ok,
                "2.50.1",
            ),
            (
                Output::success("git version 2.43.0.windows.1\n"),
                Level::Ok,
                "2.43.0",
            ),
            (
                Output::success("git version 2.43.0-unexpected-secret\n"),
                Level::Ok,
                "2.43.0",
            ),
            (
                Output::success("unexpected-secret\n"),
                Level::Fail,
                "could not read",
            ),
            (
                Output::failure(1, "unexpected-secret"),
                Level::Fail,
                "failed",
            ),
            (
                Output {
                    timed_out: true,
                    ..Output::default()
                },
                Level::Fail,
                "timed out",
            ),
        ] {
            let git = git.clone();
            f.on(move |c| {
                if c.program == git.to_str().unwrap() {
                    assert_eq!(c.args, ["--version"]);
                    assert!(c.cwd.is_none());
                    assert!(c.timeout.is_some());
                    return output.clone();
                }
                Output::success("")
            });
            let checks = run(&f, &hub).await;
            let check = check(&checks, "git").unwrap();
            assert_eq!(check.level, level, "{check:?}");
            assert!(check.detail.contains(detail), "{check:?}");
            assert!(!check.line().contains("unexpected-secret"), "{check:?}");
            if level == Level::Fail {
                assert!(check.fix.as_deref().unwrap().contains("Git 2.43.0"));
            }
        }
        f.tools.borrow_mut().remove("git");
        let checks = run(&f, &hub).await;
        assert_eq!(
            check(&checks, "git").unwrap(),
            &Check::fail("git", "not on PATH", "install git")
        );
    }

    /// A host where everything is in order, then broken one piece at a time.
    pub(super) fn healthy(d: &Path) -> Fake {
        let f = Fake::new(d, Os::Linux);
        for t in ["claude", "codex", "tmux", "git", "gh"] {
            f.tool(t);
        }
        let home = f.env.home.clone();
        f.write(
            &home.join(".codex/auth.json"),
            br#"{"tokens":{"access_token":"fixture"}}"#,
            0o600,
        )
        .unwrap();
        f.write(
            &home.join(".claude/.credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
            0o600,
        )
        .unwrap();
        f.write(
            &home.join(".config/gh/hosts.yml"),
            b"github.com:\n    oauth_token: fixture\n",
            0o600,
        )
        .unwrap();
        let mut cfg = Config::new("build-1");
        cfg.models = models();
        cfg.github.gate.get_mut("hgl-ai").unwrap().tier3_paths =
            Some(hgl_ai_config::github::default_tier3_paths("hgl-ai"));
        cfg.seats = toml::from_str::<Config>(
            "host = \"x\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"codex\"\ntier = \"frontier\"\nfallback = [{runtime=\"claude\", tier=\"frontier\"}]\n",
        )
        .unwrap()
        .seats;
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cred = hgl_ai_bus::Credential::render_nkey(
            "build-1",
            "seat",
            &nkeys::KeyPair::new_user().seed().unwrap(),
        );
        crate::sys::write_atomic(
            &home.join(".config/hgl-ai/hub.token"),
            cred.as_bytes(),
            0o600,
        )
        .unwrap();
        std::fs::create_dir_all(home.join("hgl-ai/work")).unwrap();
        for rt in [Runtime::Claude, Runtime::Codex] {
            skill::install(&f, rt).unwrap();
        }
        std::fs::create_dir_all(home.join(".config/systemd/user")).unwrap();
        std::fs::write(home.join(".config/systemd/user/hgl-ai-bridge.service"), "").unwrap();
        std::fs::write(home.join(".config/systemd/user/hgl-ai-builder.service"), "").unwrap();
        f.on(|c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("yes\n"),
                ("systemctl", [_, "is-active", _]) => Output::success("active\n"),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        f
    }

    #[tokio::test]
    async fn profile_doctor_checks_auth_and_preserves_native_fallback() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.profile.insert(
            "demo".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: Some("vendor".parse().unwrap()),
                env_file: Some(d.path().join("missing.env").display().to_string()),
                config_dir: None,
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        let binding = hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("demo".into()),
            family: None,
            tier: None,
            model: Some("model".into()),
            effort: None,
        };
        cfg.seats[0].binding = binding.clone();
        cfg.seats[0].fallback.clear();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        assert!(checks.iter().any(|c| c.name == "profile demo"
            && c.level == Level::Fail
            && c.detail.contains("cannot open")));
        assert!(checks.iter().any(|c| c.name == "cli claude"
            && c.level == Level::Ok
            && c.detail.contains("checked separately")));
        cfg.seats[0].fallback.push(hgl_ai_config::Binding {
            profile: None,
            family: None,
            ..binding
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        assert!(checks.iter().any(|c| c.name == "cli claude"
            && c.level == Level::Ok
            && c.detail.contains("signed in")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oauth_token_profile_doctor_checks_the_file_without_printing_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        let secret = "sk-fixture-oauth-0123456789";
        let token = f.env.home.join(".config/hgl-ai/seat.token");
        cfg.profile.insert(
            "tok".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: None,
                oauth_token_file: Some(token.display().to_string()),
                rotation_limit: None,
            },
        );
        cfg.seats[0].binding = hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("tok".into()),
            family: None,
            tier: None,
            model: Some("model".into()),
            effort: None,
        };
        cfg.seats[0].fallback.clear();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        for (mode, level) in [
            (None, Level::Fail),
            (Some(0o644), Level::Fail),
            (Some(0o600), Level::Ok),
        ] {
            if let Some(mode) = mode {
                f.write(&token, secret.as_bytes(), mode).unwrap();
                std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            let checks = run(&f, &FakeHub::up()).await;
            let c = check(&checks, "profile tok").unwrap();
            assert_eq!(c.level, level, "{c:?}");
            assert!(!c.line().contains("fixture"), "{c:?}");
            assert!(!format!("{c:?}").contains("fixture"), "{c:?}");
        }
    }

    #[tokio::test]
    async fn login_doctor_gives_sign_in_commands() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let dir = d.path().join("login");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.profile.insert(
            "login".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        cfg.seats[0].binding = hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("login".into()),
            family: None,
            tier: Some(hgl_ai_proto::Tier::Frontier),
            model: None,
            effort: None,
        };
        cfg.seats[0].fallback.clear();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        let c = checks.iter().find(|c| c.name == "profile login").unwrap();
        assert_eq!(c.level, Level::Fail);
        assert!(c.fix.as_deref().unwrap().contains("claude auth login"));
        assert!(c.fix.as_deref().unwrap().contains("claude auth status"));
    }

    #[tokio::test]
    async fn profile_doctor_matches_bridge_directory_isolation() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        let dir = d.path().join("private");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = d.path().join("provider.env");
        std::fs::write(&file, format!("ANTHROPIC_BASE_URL=http://127.0.0.1:1\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n", dir.display())).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.profile.insert(
            "endpoint".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: Some("vendor".parse().unwrap()),
                env_file: Some(file.display().to_string()),
                config_dir: None,
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        cfg.profile.insert(
            "login".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        let endpoint = hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("endpoint".into()),
            family: None,
            tier: None,
            model: Some("demo".into()),
            effort: None,
        };
        let login = hgl_ai_config::Binding {
            profile: Some("login".into()),
            tier: Some(hgl_ai_proto::Tier::Frontier),
            model: None,
            ..endpoint.clone()
        };
        cfg.seats[0].binding = endpoint;
        cfg.seats[0].fallback = vec![login];
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        for name in ["profile endpoint", "profile login"] {
            let c = checks.iter().find(|c| c.name == name).unwrap();
            assert_eq!(c.level, Level::Fail);
            assert!(c.detail.contains("separate"), "{c:?}");
        }
        cfg.profile.remove("endpoint");
        cfg.profile.insert(
            "bad".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: None,
                env_file: None,
                config_dir: Some("relative".into()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        cfg.seats[0].binding = cfg.seats[0].fallback.remove(0);
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        let c = checks.iter().find(|c| c.name == "profile login").unwrap();
        assert_eq!(c.detail, "not signed in");
        // A codex login names codex's own remote sign-in (hgl-ai#2453).
        cfg.profile.get_mut("login").unwrap().runtime = Runtime::Codex;
        cfg.seats[0].binding.runtime = Runtime::Codex;
        crate::save_config(&f, &f.env, &cfg).unwrap();
        // Every codex binding uses the profile: no native codex login is needed.
        std::fs::remove_file(f.env.home.join(".codex/auth.json")).unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        let cli = checks.iter().find(|c| c.name == "cli codex").unwrap();
        assert_eq!(cli.level, Level::Ok, "{cli:?}");
        assert_eq!(
            cli.detail,
            "installed; profile authentication checked separately"
        );
        let c = checks.iter().find(|c| c.name == "profile login").unwrap();
        assert_eq!(c.detail, "not signed in");
        let fix = c.fix.as_deref().unwrap_or_default();
        assert!(fix.contains("CODEX_HOME="), "{c:?}");
        assert!(fix.contains("codex login --device-auth"), "{c:?}");
        f.env.os = crate::Os::MacOs;
        let checks = run(&f, &FakeHub::up()).await;
        let c = checks.iter().find(|c| c.name == "profile login").unwrap();
        assert_eq!(c.detail, "login profiles require Linux");
    }

    /// hgl-ai#2453: with every codex seat on a login profile, the permission and
    /// strict-config probes run under the profile's `CODEX_HOME` without inherited
    /// keys, and the skill is checked under the profile's directory.
    #[tokio::test]
    async fn codex_login_profile_doctor_probes_and_skill_use_its_home() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let dir = d.path().join("codex-b");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"tokens":{"refresh_token":"fixture"}}"#,
        )
        .unwrap();
        std::fs::remove_file(f.env.home.join(".codex/auth.json")).unwrap();
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.profile.insert(
            "codex-b".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Codex,
                family: None,
                env_file: None,
                config_dir: Some(dir.display().to_string()),
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        cfg.seats[0].binding.profile = Some("codex-b".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        f.on(|c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                // `/usr/bin/env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX ARGS...`
                ("/usr/bin/env", _) if a.len() > 5 => codex_ok(&a[5..]),
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("yes\n"),
                ("systemctl", [_, "is-active", _]) => Output::success("active\n"),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        let checks = run(&f, &FakeHub::up()).await;
        let check = |name: &str| checks.iter().find(|c| c.name == name);
        for name in [
            "codex profile (profile codex-b)",
            "codex config (profile codex-b)",
        ] {
            let c = check(name).unwrap_or_else(|| panic!("no {name}: {checks:?}"));
            assert_eq!(c.level, Level::Ok, "{c:?}");
        }
        // No native codex login: its probes do not run.
        assert!(check("codex profile").is_none());
        let probes: Vec<_> = f
            .cmds
            .borrow()
            .iter()
            .filter(|(_, c)| c.program == "/usr/bin/env")
            .map(|(_, c)| c.clone())
            .collect();
        assert_eq!(probes.len(), 2, "{probes:?}");
        for c in &probes {
            assert_eq!(c.args[..4], ["-u", "OPENAI_API_KEY", "-u", "CODEX_API_KEY"]);
            assert!(
                c.env
                    .contains(&("CODEX_HOME".into(), dir.display().to_string())),
                "{c:?}"
            );
        }
        let skill = check("skill codex (profile codex-b)");
        if !cfg!(target_os = "linux") {
            // The bridge's directory check refuses login profiles off Linux (it reads
            // the build target, not the fake host), so doctor checks no profile skill.
            assert!(skill.is_none(), "{skill:?}");
            return;
        }
        let skill = skill.unwrap();
        assert_eq!(skill.level, Level::Warn, "{skill:?}");
        skill::install_profiles(&f, &cfg).unwrap();
        assert!(dir.join("skills/hgl-ai/SKILL.md").is_file());
        let checks = run(&f, &FakeHub::up()).await;
        let skill = checks
            .iter()
            .find(|c| c.name == "skill codex (profile codex-b)")
            .unwrap();
        assert_eq!(skill.level, Level::Ok, "{skill:?}");
    }

    /// codex 0.172.0 for the two probes: `exec resume` with no prompt, and `sandbox`.
    fn codex_ok(a: &[&str]) -> Output {
        if a[0] == "exec" {
            return Output::failure(1, "No prompt provided via stdin.");
        }
        codex_sandbox(a)
    }

    /// `codex sandbox` (0.172.0): applies `-P` from the overrides; the probe writes its
    /// last argument when the profile makes its directory writable.
    fn codex_sandbox(a: &[&str]) -> Output {
        let dir = a[a.iter().position(|x| *x == "-C").unwrap() + 1];
        let profile = codex_profile(&[PathBuf::from(dir)]);
        let applied = profile.iter().all(|p| a.contains(&p.as_str()))
            && a.windows(2).any(|w| w == ["-P", CODEX_PROFILE]);
        if !applied {
            return Output::failure(
                1,
                "Error: default_permissions requires a `[permissions]` table",
            );
        }
        let probe = a.last().unwrap();
        assert!(probe.starts_with(dir), "{probe} outside {dir}");
        std::fs::write(probe, "").unwrap();
        Output::success("")
    }

    fn levels(cs: &[Check]) -> Vec<(String, Level)> {
        cs.iter().map(|c| (c.name.clone(), c.level)).collect()
    }

    #[tokio::test]
    async fn builder_only_skips_agent_checks() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = Config::new("build-1");
        cfg.builder.credential = Some("~/builder.cred".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let uid = std::fs::metadata(&f.env.home).unwrap().uid();
        f.on(
            move |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", Some("-u")) => Output::success(format!("{uid}\n")),
                ("systemctl", _) => Output::success("active\n"),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            },
        );
        std::fs::write(f.env.home.join("builder.cred"), "credential").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            f.env.home.join("builder.cred"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let hub = FakeHub::up();
        let cs = run(&f, &hub).await;
        assert!(!any_fail(&cs), "{cs:?}");
        assert_eq!(
            hub.creds.borrow()[0],
            f.env.home.join("builder.cred").display().to_string()
        );
        for name in ["service bridge", "cli codex", "skill codex", "tmux", "gh"] {
            assert!(!cs.iter().any(|c| c.name == name), "unexpected {name}");
        }
        assert!(
            cs.iter()
                .any(|c| c.name == "builder credential" && c.level == Level::Ok)
        );
        assert!(
            cs.iter()
                .any(|c| c.name == "service builder" && c.level == Level::Ok)
        );
    }

    /// BUILD-16 (hgl-ai#775): doctor fails a builder whose hub user may not write
    /// `HGL_VERDICTS`, probing with the credential `builder run` uses; a `builder` user
    /// and a shared token pass, and another account's builder is that account's check.
    #[tokio::test]
    async fn the_builder_role_is_probed_with_the_builders_credential() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = Config::new("build-1");
        cfg.builder.credential = Some("~/builder.cred".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let uid = std::fs::metadata(&f.env.home).unwrap().uid();
        f.on(
            move |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", Some("-u")) => Output::success(format!("{uid}\n")),
                ("systemctl", _) => Output::success("active\n"),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            },
        );
        let cred = f.env.home.join("builder.cred");
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        crate::sys::write_atomic(&cred, seed.as_bytes(), 0o600).unwrap();
        let role = |cs: &[Check]| cs.iter().find(|c| c.name == "builder role").cloned();

        // A seat's user: the hub refuses the probe.
        let denied = FakeHub {
            builder_denial: Some(
                "verdict write probe denied: missing publish permission for $KV.HGL_VERDICTS.>"
                    .into(),
            ),
            ..FakeHub::up()
        };
        let cs = run(&f, &denied).await;
        let c = role(&cs).expect("a builder role check");
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(
            c.detail.contains("~/builder.cred")
                && c.detail.contains("BUILD-16")
                && c.detail.contains("$KV.HGL_VERDICTS.>"),
            "{c:?}"
        );
        let at = denied
            .calls
            .borrow()
            .iter()
            .position(|c| *c == "builder_role")
            .unwrap();
        assert_eq!(denied.creds.borrow()[at], cred.display().to_string());

        // A `builder` user.
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(role(&cs).unwrap().level, Level::Ok);
        assert!(!any_fail(&cs), "{cs:?}");

        // A hub with one shared token passes without a probe.
        std::fs::write(&cred, "token").unwrap();
        let hub = FakeHub {
            builder_denial: Some("refused".into()),
            ..FakeHub::up()
        };
        let cs = run(&f, &hub).await;
        assert_eq!(role(&cs).unwrap().level, Level::Ok);
        assert!(!hub.calls.borrow().contains(&"builder_role"));

        // The builder of another account: that account's doctor probes it.
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        crate::sys::write_atomic(&cred, seed.as_bytes(), 0o600).unwrap();
        let cs = run(&f, &denied).await;
        assert!(role(&cs).is_none(), "{cs:?}");
    }

    #[tokio::test]
    async fn builder_classification_uses_config_and_checks_regular_credential() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = Config::new("build-1");
        crate::save_config(&f, &f.env, &cfg).unwrap();
        assert!(
            !std::fs::read_to_string(&f.env.config_path)
                .unwrap()
                .contains("[builder]")
        );
        let cs = run(&f, &FakeHub::up()).await;
        assert!(!cs.iter().any(|c| c.name == "gh"));
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        assert!(cs.iter().any(|c| c.name == "gh"));
        cfg.server = None;
        cfg.builder.credential = Some("~/builder.cred".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let target = f.env.home.join("real.cred");
        let credential = f.env.home.join("builder.cred");
        // Portable modes: every sandbox retains 0o777 permission bits.
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(std::fs::metadata(path).unwrap().mode() & 0o7777, mode);
        };
        std::fs::write(&target, "token").unwrap();
        chmod(&target, 0o600);
        let owner = std::fs::metadata(&target).unwrap().uid();
        let user_is = |uid: u32| {
            f.on(move |c| {
                if c.program == "id" {
                    Output::success(format!("{uid}\n"))
                } else {
                    Output::success("")
                }
            })
        };
        let level = async || {
            let cs = run(&f, &FakeHub::up()).await;
            cs.iter()
                .find(|c| c.name == "builder credential")
                .map(|c| c.level)
        };
        user_is(owner);
        symlink(&target, &credential).unwrap();
        assert_eq!(level().await, Some(Level::Fail), "symlink");
        std::fs::remove_file(&credential).unwrap();
        std::fs::rename(&target, &credential).unwrap();
        assert_eq!(level().await, Some(Level::Ok), "own regular 600 file");
        user_is(owner + 1);
        assert_eq!(level().await, Some(Level::Fail), "another user's file");
        user_is(owner);
        for (mode, label) in [
            (0o640, "group-readable 0640"),
            (0o644, "world-readable 0644"),
        ] {
            chmod(&credential, mode);
            assert_eq!(level().await, Some(Level::Fail), "{label}");
        }
        // macOS Seatbelt profiles drop some or all special bits without returning an error.
        // Deterministic special-bit coverage lives in
        // `builder_credential_check_rejects_special_bits_and_non_regular_files`.
        for (mode, label) in [
            (0o4600, "setuid 04600"),
            (0o2600, "setgid 02600"),
            (0o1600, "sticky 01600"),
        ] {
            chmod(&credential, 0o600);
            match std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(mode)) {
                Ok(()) => {
                    let actual = std::fs::metadata(&credential).unwrap().mode() & 0o7777;
                    if actual == mode {
                        assert_eq!(level().await, Some(Level::Fail), "{label}");
                    } else {
                        eprintln!(
                            "skipped filesystem {label} check: sandbox changed mode {mode:#o} to {actual:#o}"
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    eprintln!("skipped filesystem {label} check: {e}");
                }
                Err(e) => panic!("set_permissions({mode:#o}) failed: {e}"),
            }
        }
    }

    #[test]
    fn builder_credential_check_rejects_special_bits_and_non_regular_files() {
        const ME: u32 = 1000;
        let check = |meta: Option<CredentialMeta>, uid: Option<u32>| {
            builder_credential_check("~/builder.cred", meta, uid)
        };

        let ok = check(
            Some(CredentialMeta {
                is_file: true,
                mode: 0o100600,
                uid: ME,
            }),
            Some(ME),
        );
        assert_eq!(ok.name, "builder credential");
        assert_eq!(ok.level, Level::Ok);

        for (case, meta, uid) in [
            (
                "setuid 04600",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o104600,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "setgid 02600",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o102600,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "sticky 01600",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o101600,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "group-readable 0640",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o100640,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "world-readable 0644",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o100644,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "symlink",
                Some(CredentialMeta {
                    is_file: false,
                    mode: 0o120600,
                    uid: ME,
                }),
                Some(ME),
            ),
            (
                "another uid",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o100600,
                    uid: ME + 1,
                }),
                Some(ME),
            ),
            ("missing file", None, Some(ME)),
            (
                "unknown current uid",
                Some(CredentialMeta {
                    is_file: true,
                    mode: 0o100600,
                    uid: ME,
                }),
                None,
            ),
        ] {
            let res = check(meta, uid);
            assert_eq!(res.name, "builder credential", "{case}");
            assert_eq!(res.level, Level::Fail, "{case}: {res:?}");
        }
    }

    #[test]
    fn worktree_doctor_checks_seat_readability_and_credential_roles() {
        let credential = Path::new("builder-home/.config/hgl-ai/hub.token");
        assert_eq!(
            credential_unreadable_check(credential, false).level,
            Level::Ok
        );
        assert_eq!(
            credential_unreadable_check(credential, true).level,
            Level::Fail
        );
        assert_eq!(seat_credential_role_check(Some("seat")).level, Level::Ok);
        assert_eq!(
            seat_credential_role_check(Some("builder")).level,
            Level::Fail
        );
        // The builder-side regular-file, ownership and mode cases remain covered above.
    }

    #[test]
    fn standard_separate_builder_config_passes_without_seat_lstat() {
        let dir = tempfile::tempdir().unwrap();
        let f = healthy(dir.path());
        // Never the uid running the test: the fixture's directories are its own.
        // SAFETY: getuid has no preconditions.
        let builder_uid = match unsafe { libc::getuid() } {
            997 => 998,
            _ => 997,
        };
        f.on(move |c| {
            let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), args.as_slice()) {
                ("id", ["-u"]) => Output::success("1002\n"),
                ("id", ["-u", "builder"]) => Output::success(format!("{builder_uid}\n")),
                ("getent", ["passwd", "builder"]) => {
                    Output::success("builder:x:997:997::/home/builder:/sbin/nologin\n")
                }
                _ => Output::success(""),
            }
        });
        let mut cfg = Config::new("lab1");
        cfg.builder.user = Some("builder".into());
        cfg.builder.credential = None;
        let mode = |p: &Path, m| {
            std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap()
        };
        let shared = dir.path().join("srv/snapshots");
        std::fs::create_dir_all(&shared).unwrap();
        mode(dir.path(), 0o755);
        mode(&dir.path().join("srv"), 0o755);
        mode(&shared, 0o777);
        cfg.builder.snapshot_dir = Some(shared.display().to_string());
        let checks = worktree_builder_checks(&f, &cfg, Some("seat"));
        assert_eq!(checks.len(), 4);
        assert!(
            checks.iter().all(|check| check.level == Level::Ok),
            "{checks:?}"
        );

        // hgl-ai#1926: the default snapshot dir under a private seat home is refused.
        cfg.builder.snapshot_dir = None;
        cfg.paths.work_root = f.env.home.join("hgl-ai/work").display().to_string();
        std::fs::create_dir_all(f.env.home.join("hgl-ai/work")).unwrap();
        mode(&f.env.home, 0o700);
        let checks = worktree_builder_checks(&f, &cfg, Some("seat"));
        let reach = checks
            .iter()
            .find(|c| c.name == "builder snapshot dir")
            .unwrap();
        assert_eq!(reach.level, Level::Fail, "{reach:?}");
        assert!(reach.detail.contains("cannot search"), "{reach:?}");

        // A link from the shared directory into the private home does not open it.
        let link = dir.path().join("srv/link");
        std::os::unix::fs::symlink(f.env.home.join("hgl-ai/work"), &link).unwrap();
        cfg.builder.snapshot_dir = Some(link.join("snapshots").display().to_string());
        let checks = worktree_builder_checks(&f, &cfg, Some("seat"));
        let reach = checks
            .iter()
            .find(|c| c.name == "builder snapshot dir")
            .unwrap();
        assert_eq!(reach.level, Level::Fail, "{reach:?}");
        assert!(
            reach
                .detail
                .contains(&format!("search {} ", f.env.home.display())),
            "{reach:?}"
        );
    }

    #[tokio::test]
    async fn doctor_reports_status_channel_from_config_even_offline() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.slack = Some(hgl_ai_config::slack::Slack {
            team: "TQA".into(),
            channel: "CQA".into(),
            design_channel: None,
            status_channel: None,
            user: "UQA".into(),
            handle: "Owner".into(),
            api_base: Some("https://api.example.test".into()),
            permalink_origins: vec![".example.test".into()],
        });
        for (channel, level, detail) in [
            (None, Level::Warn, "unset"),
            (Some("CSTATUS"), Level::Ok, "CSTATUS"),
        ] {
            cfg.slack.as_mut().unwrap().status_channel = channel.map(String::from);
            crate::save_config(&f, &f.env, &cfg).unwrap();
            let checks = run(&f, &FakeHub::down()).await;
            let check = checks
                .iter()
                .find(|c| c.name == "Slack status channel")
                .unwrap();
            assert_eq!(check.level, level);
            assert!(check.detail.contains(detail));
        }
    }

    #[tokio::test]
    async fn builder_only_on_hub_uses_builder_credential_for_all_probes() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = Config::new("build-1");
        cfg.builder.credential = Some("~/builder.cred".into());
        cfg.server_user = Some(ServerUser {
            name: "server".into(),
            home: f.env.home.join("server").display().to_string(),
            console_url: None,
            slack: true,
            client_user: None,
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        crate::sys::write_atomic(&f.env.home.join("builder.cred"), b"token", 0o600).unwrap();
        std::fs::remove_file(f.env.home.join(".config/hgl-ai/hub.token")).unwrap();
        let hub = FakeHub {
            shared_inbox: Some(true),
            ..FakeHub::up()
        };
        let cs = run(&f, &hub).await;
        assert!(
            cs.iter()
                .any(|c| c.name == "hub inboxes" && c.level == Level::Warn)
        );
        assert!(
            cs.iter()
                .any(|c| c.name == "telemetry consumers" && c.level == Level::Ok)
        );
        assert!(
            cs.iter()
                .any(|c| c.name == "Slack startup" && c.level == Level::Ok)
        );
        assert_eq!(
            *hub.calls.borrow(),
            [
                "health",
                "slack_startup",
                "shared_inbox",
                "controller_inbox",
                "boundary",
                "hosts",
                "durables"
            ]
        );
        assert_eq!(
            *hub.creds.borrow(),
            vec![f.env.home.join("builder.cred").display().to_string(); 7]
        );
    }

    #[tokio::test]
    async fn seatless_user_builder_checks_lingering() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        crate::save_config(&f, &f.env, &Config::new("build-1")).unwrap();
        for (answer, level) in [("yes", Level::Ok), ("no", Level::Warn)] {
            f.on(move |c| match c.program.as_str() {
                "id" => Output::success("1000\n"),
                "loginctl" => Output::success(answer),
                "systemctl" => Output::success("active\n"),
                "df" => Output::success(DF),
                _ => Output::success(""),
            });
            let cs = run(&f, &FakeHub::up()).await;
            assert!(
                cs.iter().any(|c| c.name == "lingering" && c.level == level),
                "{cs:?}"
            );
        }
    }

    #[tokio::test]
    async fn macos_bridge_reports_running_or_unloaded_daemon_over_old_login_plist() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        f.env.os = Os::MacOs;
        let svc = Service::Bridge;
        f.write(&service::unit_path(&f, svc), b"old agent", 0o644)
            .unwrap();
        for (loaded, level, detail) in [
            (true, Level::Ok, "running (system, user agents)"),
            (
                false,
                Level::Fail,
                "installed, not loaded (system, user agents)",
            ),
        ] {
            let home = d.path().join("owner");
            f.on(move |cmd| {
                let args: Vec<_> = cmd.args.iter().map(String::as_str).collect();
                match (cmd.program.as_str(), args.as_slice()) {
                    ("stat", ["-f", "%u", "/dev/console"]) => Output::success("501"),
                    ("id", ["-un", "501"]) => Output::success("owner"),
                    ("id", ["-u", "owner"]) => Output::success("501"),
                    ("dscl", [".", "-read", record, "NFSHomeDirectory"])
                        if *record == crate::sys::fake::dscl_user("owner") =>
                    {
                        Output::success(format!("NFSHomeDirectory: {}", home.display()))
                    }
                    ("stat", ["-f", "%Lp", path]) if Path::new(path) == home => {
                        Output::success("755")
                    }
                    ("id", ["-un"]) => Output::success("agents"),
                    ("plutil", ["-extract", "UserName", .., p])
                        if p.ends_with("hgl-ai.bridge.plist") =>
                    {
                        Output::success("agents")
                    }
                    ("launchctl", ["print", t])
                        if *t == format!("system/{}", svc.label()) && loaded =>
                    {
                        Output::success("state = running")
                    }
                    _ => Output::failure(113, ""),
                }
            });
            let checks = run(&f, &FakeHub::up()).await;
            let bridge = check(&checks, "service bridge").unwrap();
            assert_eq!(bridge.level, level);
            assert_eq!(bridge.detail, detail);
            let home = check(&checks, "home permissions").unwrap();
            assert!(home.detail.contains("755"));
            assert!(home.fix.as_deref().unwrap().contains("chmod 700"));
        }
    }

    /// An unloaded server daemon needs `bootstrap`; `kickstart` fails on it (hgl-ai#450).
    #[tokio::test]
    async fn macos_unloaded_server_daemon_is_installed_not_missing() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        f.env.os = Os::MacOs;
        let mut cfg = Config::new("hub");
        cfg.server_user = Some(hgl_ai_config::ServerUser {
            name: "_hgl-ai".into(),
            home: "/Library/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let plist = service::system_unit_path(&f, Service::Hub);
        f.present.borrow_mut().insert(plist.clone());
        f.on(|cmd| match cmd.program.as_str() {
            "id" => Output::success("501\n"),
            "df" => Output::success(DF),
            _ => Output::failure(113, ""),
        });
        let checks = run(&f, &FakeHub::up()).await;
        let hub = check(&checks, "service hub").unwrap();
        assert_eq!(hub.level, Level::Fail);
        assert_eq!(hub.detail, "installed, not loaded");
        let fix = format!("`sudo launchctl bootstrap system {}`", plist.display());
        assert_eq!(hub.fix.as_deref(), Some(fix.as_str()));
    }

    #[tokio::test]
    async fn macos_configured_builder_checks_system_daemon_and_user() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let mut cfg = Config::new("build-1");
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        for (state, user, expected) in [
            ("running", "builder", Level::Ok),
            ("waiting", "builder", Level::Fail),
            ("running", "other", Level::Fail),
        ] {
            f.on(move |c| {
                let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
                match (c.program.as_str(), a.as_slice()) {
                    ("id", ["-un"]) => Output::success("agents\n"),
                    ("launchctl", ["print", target])
                        if target.starts_with("system/") && target.contains("builder") =>
                    {
                        Output::success(format!("state = {state}\n"))
                    }
                    ("launchctl", ["print", target]) if target.starts_with("gui/") => {
                        Output::failure(113, "no login job")
                    }
                    ("plutil", ["-extract", "UserName", ..]) => Output::success(user),
                    _ => Output::failure(1, "not found"),
                }
            });
            let cs = run(&f, &FakeHub::up()).await;
            assert!(
                cs.iter()
                    .any(|c| c.name == "service builder" && c.level == expected),
                "{cs:?}"
            );
        }
    }

    /// hgl-ai#1122: of the builder's two daemons, doctor checks the journal's, and names
    /// the outgoing one while it drains.
    #[tokio::test]
    async fn macos_builder_reports_the_selected_daemon_and_a_handover() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let mut cfg = Config::new("build-1");
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        f.system_files.borrow_mut().insert(
            service::daemon_pair::journal_path(Service::Builder),
            "b\n".into(),
        );
        let next = "/Library/LaunchDaemons/io.github.hhenson.hgl-ai.builder-next.plist";
        f.on(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                ("id", ["-un"]) => Output::success("agents\n"),
                ("launchctl", ["print", "system/io.github.hhenson.hgl-ai.builder-next"]) => {
                    Output::success("\tstate = running\n\tpid = 41\n")
                }
                ("launchctl", ["print", "system/io.github.hhenson.hgl-ai.builder"]) => {
                    Output::success("\tstate = running\n\tpid = 40\n")
                }
                ("launchctl", _) => Output::failure(113, "no such job"),
                ("plutil", ["-extract", "UserName", "raw", "-o", "-", p]) if *p == next => {
                    Output::success("builder")
                }
                _ => Output::failure(1, "not found"),
            }
        });
        let cs = run(&f, &FakeHub::up()).await;
        let c = cs.iter().find(|c| c.name == "service builder").unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        assert!(
            c.detail.contains(
                "user builder; io.github.hhenson.hgl-ai.builder-next, PID 41; \
                 outgoing io.github.hhenson.hgl-ai.builder, PID 40"
            ),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn builder_other_user_service_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        f.system_files.borrow_mut().insert(
            PathBuf::from("/proc/42/limits"),
            "Max open files            1024                 524288               files\n".into(),
        );
        f.on(
            |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                ("id", Some("-un")) => Output::success("agents\n"),
                ("id", _) => Output::success("1001\n"),
                ("systemctl", Some("--user")) => Output::success(
                    "Id=hgl-ai-builder.service\nLoadState=loaded\nActiveState=active\nMainPID=42\n",
                ),
                ("systemctl", _) => Output::success("LoadState=not-found\nActiveState=inactive\n"),
                _ => Output::success(""),
            },
        );
        let cs = run(&f, &FakeHub::up()).await;
        assert!(cs.iter().any(|c| c.name == "service builder"
            && c.level == Level::Ok
            && c.detail.contains("user builder")));
        // The check reads the other user's process through /proc, not this process's limit.
        let c = check(&cs, "builder file descriptors").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.detail.contains("soft 1024, hard 524288"), "{c:?}");
    }

    #[tokio::test]
    async fn configured_builder_prefers_system_and_checks_user() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        for (state, user, expected) in [
            ("active", "builder", Level::Ok),
            ("active", "other", Level::Fail),
            ("inactive", "builder", Level::Fail),
        ] {
            let output = format!("LoadState=loaded\nActiveState={state}\nUser={user}\n");
            f.on(move |c| {
                if c.program == "systemctl"
                    && c.args.iter().any(|a| a == "LoadState,ActiveState,User")
                {
                    assert!(c.args.iter().any(|a| a == "--no-ask-password"));
                    assert_eq!(c.timeout, Some(PROBE));
                    Output::success(&output)
                } else {
                    Output::success("")
                }
            });
            let cs = run(&f, &FakeHub::up()).await;
            assert!(
                cs.iter()
                    .any(|c| c.name == "service builder" && c.level == expected),
                "{cs:?}"
            );
        }
    }

    #[tokio::test]
    async fn unreachable_other_user_manager_warns_and_stopped_fails() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.builder.user = Some("builder".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        for (reachable, expected) in [(false, Level::Warn), (true, Level::Fail)] {
            f.on(
                move |c| match (c.program.as_str(), c.args.first().map(String::as_str)) {
                    ("id", Some("-un")) => Output::success("agents\n"),
                    ("id", _) => Output::success("1001\n"),
                    ("systemctl", Some("--user")) if reachable => {
                        Output::success("LoadState=loaded\nActiveState=inactive\n")
                    }
                    ("systemctl", Some("--user")) => Output::failure(1, "unreachable"),
                    ("systemctl", _) => Output::success("LoadState=not-found\n"),
                    _ => Output::success(""),
                },
            );
            let cs = run(&f, &FakeHub::up()).await;
            assert!(
                cs.iter()
                    .any(|c| c.name == "service builder" && c.level == expected),
                "{cs:?}"
            );
        }
    }

    /// hgl-ai#1122: a separate builder account's units, both shown in one query; during
    /// a handover both run.
    #[test]
    fn the_running_builder_units_are_named() {
        let one = "Id=hgl-ai-builder.service\nLoadState=loaded\nActiveState=inactive\nMainPID=0\n\n\
                   Id=hgl-ai-builder-next.service\nLoadState=loaded\nActiveState=active\nMainPID=42\n";
        assert_eq!(active_units(one), ["hgl-ai-builder-next.service, PID 42"]);
        let both = one.replace(
            "ActiveState=inactive\nMainPID=0",
            "ActiveState=active\nMainPID=7",
        );
        assert_eq!(
            active_units(&both),
            [
                "hgl-ai-builder.service, PID 7",
                "hgl-ai-builder-next.service, PID 42"
            ]
        );
        assert_eq!(active_pids(&both), [7, 42]);
        assert!(active_units("LoadState=loaded\nActiveState=active\n").is_empty());
        assert!(active_pids("LoadState=loaded\nActiveState=active\n").is_empty());
    }

    #[tokio::test]
    async fn builder_system_service_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        std::fs::remove_file(
            f.env
                .home
                .join(".config/systemd/user/hgl-ai-builder.service"),
        )
        .unwrap();
        f.on(|c| {
            if c.program == "systemctl" && c.args.iter().any(|a| a == "LoadState,ActiveState") {
                Output::success("LoadState=loaded\nActiveState=active\n")
            } else {
                Output::success("")
            }
        });
        let cs = run(&f, &FakeHub::up()).await;
        assert!(cs.iter().any(|c| c.name == "service builder"
            && c.level == Level::Ok
            && c.detail.contains("system")));
    }

    #[tokio::test]
    async fn doctor_skips_unassigned_runtimes_and_never_starts_a_cli_without_a_credential() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        // agy is installed but unassigned. The other runtimes have stale
        // metadata from an earlier sign-in, including an inactive gh account.
        f.tool("agy");
        f.write(
            &f.env.home.join(".codex/auth.json"),
            br#"{"tokens":{"account_id":"old"}}"#,
            0o600,
        )
        .unwrap();
        f.write(&f.env.home.join(".claude/.credentials.json"), b"{}", 0o600)
            .unwrap();
        f.write(
            &f.env.home.join(".config/gh/hosts.yml"),
            b"github.com:\n  user: fleet\n  users:\n    other:\n      oauth_token: old\n",
            0o600,
        )
        .unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        for name in ["cli claude", "cli codex"] {
            let check = check(&checks, name).unwrap();
            assert_eq!(check.level, Level::Fail);
            assert!(check.detail.contains("not signed in"));
        }
        let gh = check(&checks, "gh").unwrap();
        assert_eq!(gh.level, Level::Fail);
        assert!(gh.detail.contains("unattended") && gh.detail.contains("keyring"));
        // hgl-ai#1262: it names the credential it needs and the forge route around it.
        assert!(gh.detail.contains("GitHub credential"), "{}", gh.detail);
        assert!(gh.fix.as_deref().unwrap().contains("[forge]"), "{gh:?}");
        assert!(check(&checks, "cli agy").is_none());
        assert!(!f.cmds.borrow().iter().any(|(_, c)| matches!(
            c.program.as_str(),
            "/usr/bin/agy" | "/usr/bin/claude" | "/usr/bin/codex" | "/usr/bin/gh"
        )));
    }

    #[tokio::test]
    async fn macos_doctor_fails_keychain_only_agy_login_and_forces_file_token_storage() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        f.env.os = Os::MacOs;
        f.tool("agy");
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.seats[0].binding = hgl_ai_config::Binding {
            profile: None,
            runtime: Runtime::Agy,
            family: Some(hgl_ai_proto::Family::Gemini),
            tier: Some(hgl_ai_proto::Tier::Frontier),
            model: None,
            effort: None,
        };
        cfg.seats[0].fallback.clear();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        skill::install(&f, Runtime::Agy).unwrap();

        // Keychain-only login: no antigravity-oauth-token file on disk, even if
        // agy's directory exists and `agy models` would succeed via the Keychain.
        std::fs::create_dir_all(f.env.home.join(".gemini/antigravity-cli")).unwrap();
        f.write(
            &f.env.home.join(".gemini/antigravity-cli/settings.json"),
            br#"{"modelProvider":"antigravity"}"#,
            0o600,
        )
        .unwrap();
        f.on(|c| match (c.program.as_str(), c.args.as_slice()) {
            ("/usr/bin/agy", [arg]) if arg == "models" => {
                if c.env
                    .iter()
                    .any(|(k, v)| k == "AGY_CLI_FORCE_FILE_TOKEN_STORAGE" && v == "1")
                {
                    Output::failure(1, "not signed in")
                } else {
                    Output::success("gemini-test-frontier\n")
                }
            }
            _ => Output::success(""),
        });

        let checks = run(&f, &FakeHub::up()).await;
        let agy = check(&checks, "cli agy").unwrap();
        assert_eq!(agy.level, Level::Fail, "{agy:?}");
        assert!(agy.detail.contains("not signed in"), "{agy:?}");
        assert!(
            agy.fix
                .as_deref()
                .unwrap()
                .contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy"),
            "{agy:?}"
        );
        assert!(
            !f.cmds
                .borrow()
                .iter()
                .any(|(_, c)| c.program == "/usr/bin/agy"),
            "must not invoke agy without a file or env credential"
        );

        // With the file token present, doctor probes `agy models` with
        // AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1.
        f.write(
            &f.env
                .home
                .join(".gemini/antigravity-cli/antigravity-oauth-token"),
            b"fixture-oauth-token",
            0o600,
        )
        .unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        let agy = check(&checks, "cli agy").unwrap();
        assert_eq!(agy.level, Level::Fail, "{agy:?}");

        f.on(|c| match (c.program.as_str(), c.args.as_slice()) {
            ("/usr/bin/agy", [arg]) if arg == "models" => {
                if c.env
                    .iter()
                    .any(|(k, v)| k == "AGY_CLI_FORCE_FILE_TOKEN_STORAGE" && v == "1")
                {
                    Output::success("gemini-test-frontier\n")
                } else {
                    Output::failure(1, "missing env")
                }
            }
            _ => Output::success(""),
        });
        let checks = run(&f, &FakeHub::up()).await;
        let agy = check(&checks, "cli agy").unwrap();
        assert_eq!(agy.level, Level::Ok, "{agy:?}");
        // hgl-ai#2458: agy 1.6 saves its file login as `-unified`; the doctor probes it.
        let dir = f.env.home.join(".gemini/antigravity-cli");
        std::fs::remove_file(dir.join("antigravity-oauth-token")).unwrap();
        let probes = |f: &Fake| {
            f.cmds
                .borrow()
                .iter()
                .filter(|(_, c)| c.program == "/usr/bin/agy")
                .count()
        };
        let before = probes(&f);
        let checks = run(&f, &FakeHub::up()).await;
        let agy = check(&checks, "cli agy").unwrap();
        assert_eq!(agy.level, Level::Fail, "{agy:?}");
        assert_eq!(probes(&f), before, "no probe without a file login");
        f.write(
            &dir.join("antigravity-oauth-token-unified"),
            b"fixture-oauth-token",
            0o600,
        )
        .unwrap();
        let checks = run(&f, &FakeHub::up()).await;
        let agy = check(&checks, "cli agy").unwrap();
        assert_eq!(agy.level, Level::Ok, "{agy:?}");
        assert!(probes(&f) > before, "the unified login is probed");
    }

    #[tokio::test]
    async fn all_good() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let cs = run(&f, &FakeHub::up()).await;
        // A client host cannot audit the hub's nats.conf: `hub boundary` cannot say the
        // boundary holds there (r6 on #192).
        let b = check(&cs, "hub boundary").unwrap();
        assert!(
            b.level == Level::Warn && b.detail.starts_with("cannot test: no account audit here"),
            "{b:?}"
        );
        // The fixture has no `[forge]` table: its repositories go to GitHub by default
        // (hgl-ai#1894).
        let forge = check(&cs, "forge profile").unwrap();
        assert_eq!(forge.level, Level::Ok, "{forge:?}");
        assert!(forge.detail.contains("no `[forge]` table"), "{forge:?}");
        let bad: Vec<_> = cs
            .iter()
            .filter(|c| c.level != Level::Ok && c.name != "cli agy" && c.name != "hub boundary")
            .collect();
        assert!(bad.is_empty(), "{bad:?}");
        assert!(!any_fail(&cs));
        assert!(check(&cs, "cli agy").is_none());
        for (_, cmd) in f.cmds.borrow().iter().filter(|(_, c)| {
            matches!(
                c.program.as_str(),
                "/usr/bin/codex" | "/usr/bin/claude" | "/usr/bin/gh"
            )
        }) {
            for name in ["BROWSER", "GH_BROWSER"] {
                assert!(
                    cmd.env
                        .iter()
                        .any(|(k, v)| k == name && v == "/usr/bin/false")
                );
            }
        }
        assert!(
            cs.iter()
                .any(|c| c.name == "work_root" && c.detail.contains("536 GB free"))
        );
        assert!(f.runs().is_empty(), "doctor changes nothing");
        let work = f.env.home.join("hgl-ai/work");
        assert!(
            std::fs::read_dir(&work).unwrap().next().is_none(),
            "the codex probe directory is removed"
        );
        for n in ["codex profile", "codex config"] {
            assert!(cs.iter().any(|c| c.name == n), "no check {n}");
        }
        let auth = cs.iter().find(|c| c.name == "hub auth").unwrap();
        assert_eq!(auth.detail, "hub user");
        assert!(
            cs.iter()
                .any(|c| c.name == "token" && c.detail.contains("hub user build-1 (seat)"))
        );
    }

    /// A host whose seat runs Kimi: `[usage.kimi]` present or not, and the
    /// saved login present or not.
    fn kimi_host(d: &Path) -> Fake {
        let f = healthy(d);
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.seats = toml::from_str::<Config>(
            "host = \"x\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"kimi\"\ntier = \"frontier\"\n",
        )
        .unwrap()
        .seats;
        crate::save_config(&f, &f.env, &cfg).unwrap();
        f.tool("kimi");
        skill::install(&f, Runtime::Kimi).unwrap();
        f
    }

    fn kimi_login(home: &Path) {
        std::fs::create_dir_all(home.join(".kimi-code/credentials")).unwrap();
        std::fs::write(
            home.join(".kimi-code/config.toml"),
            "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".kimi-code/credentials/kimi-code.json"),
            r#"{"refresh_token":"fixture"}"#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn doctor_fails_a_kimi_seat_without_usage_kimi() {
        let d = tempfile::tempdir().unwrap();
        let f = kimi_host(d.path());
        let cs = run(&f, &FakeHub::up()).await;
        let missing = check(&cs, "usage.kimi").unwrap();
        assert_eq!(missing.level, Level::Fail);
        assert!(missing.detail.contains("[usage.kimi]"));
        assert!(missing.detail.contains("not signed in"));
        assert!(missing.fix.as_deref().unwrap().contains("[usage.kimi]"));
        // No sign-in check beside it: there is no login to evaluate.
        assert!(check(&cs, "cli kimi").is_none(), "{cs:?}");
    }

    #[tokio::test]
    async fn doctor_checks_the_kimi_login_through_usage_kimi() {
        let d = tempfile::tempdir().unwrap();
        let f = kimi_host(d.path());
        let home = f.env.home.clone();
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.usage.kimi = Some(
            toml::from_str(
                r#"
managed = "managed:kimi-code"
default_region = "mainland"
[[regions]]
name = "mainland"
base = "https://api.kimi.example.test/coding/v1"
"#,
            )
            .unwrap(),
        );
        crate::save_config(&f, &f.env, &cfg).unwrap();
        // Without the saved login: not signed in.
        let cs = run(&f, &FakeHub::up()).await;
        assert!(check(&cs, "usage.kimi").is_none(), "{cs:?}");
        let kimi = check(&cs, "cli kimi").unwrap();
        assert_eq!(kimi.level, Level::Fail, "{kimi:?}");
        assert!(kimi.detail.contains("not signed in"), "{kimi:?}");
        // With the saved login the same check reports signed in.
        kimi_login(&home);
        let cs = run(&f, &FakeHub::up()).await;
        let kimi = check(&cs, "cli kimi").unwrap();
        assert_eq!(kimi.level, Level::Ok, "{kimi:?}");
        assert!(kimi.detail.contains("signed in"), "{kimi:?}");
    }

    #[tokio::test]
    async fn doctor_reports_a_missing_slack_api_base() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.slack = Some(hgl_ai_config::slack::Slack {
            team: "TQA".into(),
            channel: "CQA".into(),
            status_channel: None,
            design_channel: None,
            user: "UOWNER".into(),
            handle: "Owner".into(),
            api_base: None,
            permalink_origins: vec![],
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let missing = check(&cs, "slack api_base").unwrap();
        assert_eq!(missing.level, Level::Fail);
        assert!(missing.detail.contains("api_base"));
        assert!(missing.fix.as_deref().unwrap().contains("api_base"));
        cfg.slack.as_mut().unwrap().api_base = Some("https://api.example.test".into());
        cfg.slack.as_mut().unwrap().permalink_origins = vec![".example.test".into()];
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        assert!(check(&cs, "slack api_base").is_none(), "{cs:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn console_configuration() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.owner.timezone = serde_json::from_str("\"Asia/Dubai\"").unwrap();
        let secret = f.env.home.join(".config/hgl-ai/console/github.secret");
        std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "s\n").unwrap();
        std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://hub.example.com".into(),
            github: Some(hgl_ai_config::GithubOAuth::new("Iv1.example")),
            ..hgl_ai_config::Console::default()
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let get = |n: &str| {
            cs.iter()
                .find(|c| c.name == n)
                .unwrap_or_else(|| panic!("{n}"))
        };
        assert_eq!(get("console users").level, Level::Warn, "nobody");
        assert_eq!(get("owner timezone").detail, "Asia/Dubai");
        let mut with_old = cfg.clone();
        with_old.console.as_mut().unwrap().users = vec![
            hgl_ai_config::User::Plain("hhenson".into()),
            hgl_ai_config::User::person("o@example.com", "This Dude"),
        ];
        crate::save_config(&f, &f.env, &with_old).unwrap();
        let cs2 = run(&f, &FakeHub::up()).await;
        let users = cs2.iter().find(|c| c.name == "console users").unwrap();
        assert_eq!(users.level, Level::Fail, "an earlier form: no email");
        assert!(
            users.detail.contains("no email for github:hhenson"),
            "{users:?}"
        );
        assert!(
            users
                .fix
                .as_deref()
                .unwrap()
                .contains("{ email = \"<email>\", handle = \"<name>\", github = \"hhenson\" }"),
            "{users:?}"
        );
        with_old.console.as_mut().unwrap().users =
            vec![hgl_ai_config::User::Person(hgl_ai_config::Person {
                email: "o@example.com".into(),
                handle: None,
                github: None,
                apple: None,
                google: None,
            })];
        crate::save_config(&f, &f.env, &with_old).unwrap();
        let cs3 = run(&f, &FakeHub::up()).await;
        let users = cs3.iter().find(|c| c.name == "console users").unwrap();
        assert_eq!(users.level, Level::Warn, "no handle");
        with_old.console.as_mut().unwrap().users = vec![hgl_ai_config::User::person(
            "o@example.com",
            "Somebody Rather Long",
        )];
        crate::save_config(&f, &f.env, &with_old).unwrap();
        let cs4 = run(&f, &FakeHub::up()).await;
        let users = cs4.iter().find(|c| c.name == "console users").unwrap();
        assert_eq!(users.level, Level::Ok, "a long handle is only noted");
        assert!(users.detail.contains("shorter handle reads better"));
        crate::save_config(&f, &f.env, &cfg).unwrap();
        assert_eq!(get("console github").level, Level::Fail);
        assert!(
            get("console github")
                .fix
                .as_deref()
                .unwrap()
                .contains("chmod 600")
        );
        assert_eq!(get("console tls").level, Level::Ok);
        assert_eq!(get("console notify").level, Level::Warn);
    }

    /// The client side of a hub host whose server side runs as `hgl-ai`.
    #[tokio::test]
    async fn server_user_and_the_console_credential() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server_user = Some(hgl_ai_config::ServerUser {
            name: "hgl-ai".into(),
            home: "/var/lib/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let stat = std::rc::Rc::new(std::cell::RefCell::new("hgl-ai 700".to_string()));
        let st = stat.clone();
        f.on(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("yes\n"),
                ("systemctl", [_, "is-active", _]) => Output::success("active\n"),
                (
                    "systemctl",
                    [
                        "show",
                        "-p",
                        "LoadState,User,Environment",
                        "hgl-ai-slack.service",
                    ],
                ) => Output::success("LoadState=loaded\nUser=hgl-ai\n"),
                ("systemctl", ["show", ..]) => {
                    Output::success("LoadState=loaded\nActiveState=active\n")
                }
                ("stat", _) => Output::success(format!("{}\n", st.borrow())),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        let cs = run(&f, &FakeHub::up()).await;
        let get = |cs: &[Check], n: &str| cs.iter().find(|c| c.name == n).cloned().unwrap();
        assert_eq!(get(&cs, "server user").level, Level::Ok);
        assert_eq!(get(&cs, "console credential").level, Level::Ok);
        assert_eq!(get(&cs, "service hub").detail, "running (system)");
        let startup = get(&cs, "Slack startup");
        assert_eq!(startup.level, Level::Ok);
        assert!(startup.fix.is_none());
        let offline_hub = FakeHub::down();
        let offline_checks = run(&f, &offline_hub).await;
        assert!(!offline_hub.calls.borrow().contains(&"slack_startup"));
        assert!(
            !offline_checks
                .iter()
                .any(|check| check.name == "Slack startup")
        );
        let mut hub = FakeHub::up();
        hub.slack_error = None;
        let unrecorded = get(&run(&f, &hub).await, "Slack startup");
        assert_eq!(unrecorded.level, Level::Warn);
        assert!(unrecorded.detail.contains("no startup status"));
        hub.slack_error =
            Some("checking [slack] design_channel: conversations.history: missing_scope".into());
        let checks = run(&f, &hub).await;
        let startup = get(&checks, "Slack startup");
        assert_eq!(startup.level, Level::Warn);
        assert!(
            startup.detail.contains("design_channel") && startup.detail.contains("missing_scope")
        );
        let hint = startup.fix.unwrap();
        for expected in [
            "groups:history",
            "channels:history",
            "im:history",
            "mpim:history",
            "chat:write",
            "app_mentions:read",
            "connections:write",
            "not_in_channel",
            "channel_not_found",
            "private",
        ] {
            assert!(hint.contains(expected), "missing {expected}");
        }
        for file in SLACK_FILES {
            assert_eq!(get(&cs, &format!("Slack {file}")).level, Level::Ok);
        }
        assert!(
            !any_fail(&cs),
            "{:?}",
            cs.iter()
                .filter(|c| c.level == Level::Fail)
                .collect::<Vec<_>>()
        );

        for file in SLACK_FILES {
            f.readable
                .borrow_mut()
                .insert(Path::new("/var/lib/hgl-ai/.config/hgl-ai").join(file));
        }
        let cs = run(&f, &FakeHub::up()).await;
        for file in SLACK_FILES {
            let check = get(&cs, &format!("Slack {file}"));
            assert_eq!(check.level, Level::Fail, "{check:?}");
            assert!(check.detail.contains("readable by the client user"));
        }
        assert!(!f.cmds.borrow().iter().any(|(_, cmd)| cmd.program == "sudo"));

        // A unit from before hgl-ai#63: root appends to a file in the server user's home.
        let st = stat.clone();
        f.on(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("yes\n"),
                ("systemctl", ["show", "-p", "StandardOutput,StandardError", u])
                    if *u == "hgl-ai-hub.service" =>
                {
                    Output::success("StandardOutput=append\nStandardError=append\n")
                }
                ("systemctl", ["show", ..]) => {
                    Output::success("LoadState=loaded\nActiveState=active\n")
                }
                ("stat", _) => Output::success(format!("{}\n", st.borrow())),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        let cs = run(&f, &FakeHub::up()).await;
        let log = get(&cs, "service hub log");
        assert_eq!(log.level, Level::Fail);
        assert!(log.detail.contains("StandardOutput=append"), "{log:?}");
        assert!(log.fix.unwrap().contains("rerun `hgl-ai server install`"));
        assert!(!cs.iter().any(|c| c.name == "service coord log"));

        // The console credential within the client user's reach, or a home open to others.
        f.readable
            .borrow_mut()
            .insert("/var/lib/hgl-ai/.config/hgl-ai/hub-users/console.cred".into());
        *stat.borrow_mut() = "hgl-ai 755".into();
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(get(&cs, "console credential").level, Level::Fail);
        let su = get(&cs, "server user");
        assert_eq!(su.level, Level::Fail);
        assert!(su.fix.unwrap().contains("sudo chmod 700 /var/lib/hgl-ai"));
    }

    #[test]
    fn slack_server_secrets_must_be_regular_private_files() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let dir = f.env.config_dir();
        let cred = dir.join(SLACK_CRED);
        crate::sys::write_atomic(&cred, b"test", 0o600).unwrap();
        std::os::unix::fs::symlink(&cred, dir.join(BOT_TOKEN_FILE)).unwrap();
        std::fs::create_dir(dir.join(APP_TOKEN_FILE)).unwrap();
        let uid = std::fs::metadata(&cred).unwrap().uid();
        f.on(move |cmd| {
            assert_eq!(cmd.program, "id");
            assert_eq!(cmd.args, ["-u"]);
            Output::success(format!("{uid}\n"))
        });
        let mut cfg = Config::new("hub");
        cfg.server = Some(hgl_ai_config::Server {
            units: hgl_ai_config::Units::System,
            ..Default::default()
        });
        cfg.slack = Some(hgl_ai_config::slack::Slack {
            team: "TTEST".into(),
            channel: "CTEST".into(),
            design_channel: None,
            status_channel: None,
            user: "UTEST".into(),
            handle: "Owner".into(),
            api_base: Some("https://api.example.test".into()),
            permalink_origins: vec![".example.test".into()],
        });
        let checks = separation_checks(&f, &cfg, None, false);
        let slack = |file| {
            checks
                .iter()
                .find(|c| c.name == format!("Slack {file}"))
                .unwrap()
        };
        assert_eq!(slack(SLACK_CRED).level, Level::Ok);
        for file in [BOT_TOKEN_FILE, APP_TOKEN_FILE] {
            assert_eq!(slack(file).level, Level::Fail);
            assert_eq!(slack(file).detail, "expected a regular file");
        }
        assert_eq!(checks.len(), 3, "Slack credentials get one check each");
    }

    /// The installer of a hub host whose client runs as `agents` (`--client-user`): no
    /// client checks against the installer's home, and a pointer to `agents`' doctor.
    #[tokio::test]
    async fn installer_with_a_separate_client_user() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.seats.clear();
        cfg.server_user = Some(hgl_ai_config::ServerUser {
            name: "hgl-ai".into(),
            home: "/var/lib/hgl-ai".into(),
            console_url: None,
            slack: true,
            client_user: Some("agents".into()),
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        // The installer has no client credential, skills or work_root of its own.
        std::fs::remove_file(f.env.home.join(".config/hgl-ai/hub.token")).unwrap();
        std::fs::remove_dir_all(f.env.home.join("hgl-ai")).unwrap();
        for rt in [Runtime::Claude, Runtime::Codex] {
            std::fs::remove_file(skill::skill_path(&f.env, rt)).unwrap();
        }
        let whoami = std::rc::Rc::new(std::cell::RefCell::new("owner".to_string()));
        let who = whoami.clone();
        f.on(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("id", ["-un"]) => Output::success(format!("{}\n", who.borrow())),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("no\n"),
                ("systemctl", [_, "is-active", _]) => Output::failure(3, "inactive"),
                ("systemctl", ["show", ..]) => {
                    Output::success("LoadState=loaded\nActiveState=active\nUser=hgl-ai\n")
                }
                ("getent", ["passwd", "agents"]) => {
                    Output::success("agents:x:1001:1001::/home/agents:/usr/sbin/nologin\n")
                }
                ("stat", _) => Output::success("hgl-ai 700\n"),
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        let offline_hub = FakeHub::down();
        let cs = run(&f, &offline_hub).await;
        assert!(!offline_hub.calls.borrow().contains(&"slack_startup"));
        let names: Vec<&str> = cs.iter().map(|c| c.name.as_str()).collect();
        let cu = cs.iter().find(|c| c.name == "client user").unwrap();
        assert_eq!(cu.level, Level::Ok);
        assert!(
            cu.detail
                .contains("`sudo -u agents env HOME=/home/agents hgl-ai doctor`"),
            "{cu:?}"
        );
        for n in [
            "token",
            "hub",
            "hub auth",
            "Slack startup",
            "cli claude",
            "cli codex",
            "skill claude",
            "service bridge",
            "service builder",
            "codex profile",
            "tmux",
            "lingering",
            "gh",
            "console credential",
        ] {
            assert!(
                !names.contains(&n),
                "{n} checked for the installer: {names:?}"
            );
        }
        assert!(
            !cs.iter().any(|c| c.line().contains("hub.token")),
            "no advice to copy the client credential here: {cs:?}"
        );
        let wr = cs.iter().find(|c| c.name == "work_root").unwrap();
        assert_eq!(
            (wr.level, wr.detail.as_str()),
            (Level::Ok, "none here: the client runs as agents")
        );
        assert_eq!(
            cs.iter().find(|c| c.name == "server user").unwrap().level,
            Level::Ok
        );
        let hub = cs.iter().find(|c| c.name == "service hub").unwrap();
        assert_eq!(hub.detail, "running (system)");
        assert!(!any_fail(&cs), "{cs:?}");

        // The same configuration, read as `agents` itself: the client is here.
        *whoami.borrow_mut() = "agents".into();
        let cs = run(&f, &FakeHub::down()).await;
        assert!(!cs.iter().any(|c| c.name == "client user"));
        assert_eq!(
            cs.iter().find(|c| c.name == "token").unwrap().level,
            Level::Fail
        );
        assert!(cs.iter().any(|c| c.name == "console credential"));
    }

    /// hgl-ai#1195: with the unselected unit serving and the selected one idle, doctor
    /// warns and its fix adopts the running unit; it never suggests starting a second one
    /// while one runs. Selected x running, for the bridge's pair.
    #[tokio::test]
    async fn doctor_never_fixes_a_slot_mismatch_by_starting_a_second_unit() {
        let (first, next) = ("hgl-ai-bridge.service", "hgl-ai-bridge-next.service");
        for selected in ["a", "b"] {
            // A unit stopping is not a unit to start beside the serving one.
            for (a_state, b_state) in [
                ("inactive", "inactive"),
                ("active", "inactive"),
                ("inactive", "active"),
                ("active", "active"),
                ("deactivating", "active"),
                ("active", "deactivating"),
                ("deactivating", "inactive"),
                ("deactivating", "deactivating"),
            ] {
                let (a_up, b_up) = (a_state == "active", b_state == "active");
                let d = tempfile::tempdir().unwrap();
                let f = healthy(d.path());
                let unit = service::unit_path(&f, Service::Bridge);
                f.write(&unit.with_file_name(next), b"", 0o644).unwrap();
                f.write(
                    &unit.with_file_name("hgl-ai-bridge.slot"),
                    format!("{selected}\n").as_bytes(),
                    0o600,
                )
                .unwrap();
                f.on(move |c| {
                    let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
                    match (c.program.as_str(), a.as_slice()) {
                        (_, ["auth", "status", "--json"]) => {
                            Output::success(r#"{"loggedIn": true}"#)
                        }
                        (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                        ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                        ("id", _) => Output::success("1000\n"),
                        ("loginctl", _) => Output::success("yes\n"),
                        ("systemctl", [_, "is-active", u]) => {
                            let state = if *u == first { a_state } else { b_state };
                            // systemctl prints the state, and exits 3 when not active.
                            Output {
                                code: Some(if state == "active" { 0 } else { 3 }),
                                stdout: format!("{state}\n"),
                                ..Output::default()
                            }
                        }
                        ("df", _) => Output::success(DF),
                        _ => Output::success(""),
                    }
                });
                let cs = run(&f, &FakeHub::up()).await;
                let c = cs
                    .iter()
                    .find(|c| c.name == "service bridge")
                    .unwrap_or_else(|| panic!("no service bridge: {cs:?}"));
                let (sel_unit, sel_up, other_unit, other_up) = if selected == "a" {
                    (first, a_up, next, b_up)
                } else {
                    (next, b_up, first, a_up)
                };
                let fix = c.fix.clone().unwrap_or_default();
                match (sel_up, other_up) {
                    (true, _) => assert_eq!(c.level, Level::Ok, "{c:?}"),
                    (false, true) => {
                        assert_eq!(c.level, Level::Warn, "{c:?}");
                        assert!(
                            c.detail.contains(&format!("running ({other_unit}")),
                            "{c:?}"
                        );
                        assert!(c.detail.contains(sel_unit), "{c:?}");
                        assert_eq!(
                            fix,
                            "`hgl-ai client start` selects the running unit and starts no second one"
                        );
                        assert!(!fix.contains("systemctl") && !fix.contains(".service"));
                    }
                    (false, false) => {
                        assert_eq!(c.level, Level::Fail, "{c:?}");
                        assert_eq!(fix, format!("`systemctl --user start {sel_unit}`"));
                    }
                }
            }
        }
    }

    /// The client user of a hub host: its configuration (`client install`) names no
    /// server user, so doctor finds it from the installed hub unit and checks the
    /// separation.
    #[tokio::test]
    async fn client_user_finds_the_server_user() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let respond = |f: &Fake, unit: &'static str| {
            f.on(move |c| {
                let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
                match (c.program.as_str(), a.as_slice()) {
                    (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                    (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                    ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                    ("id", ["-un"]) => Output::success("agents\n"),
                    ("id", _) => Output::success("1001\n"),
                    ("loginctl", _) => Output::success("yes\n"),
                    ("systemctl", [_, "is-active", _]) => Output::success("active\n"),
                    ("systemctl", ["show", "-p", "LoadState,User,Environment", u])
                        if *u == "hgl-ai-hub.service" =>
                    {
                        Output::success(unit)
                    }
                    ("systemctl", ["show", ..]) => {
                        Output::success("LoadState=loaded\nActiveState=active\n")
                    }
                    ("getent", ["passwd", "hgl-ai"]) => {
                        Output::success("hgl-ai:x:998:998::/var/lib/hgl-ai:/usr/sbin/nologin\n")
                    }
                    ("stat", [.., h]) if h.ends_with("/hgl-ai") => Output::success("hgl-ai 700\n"),
                    ("stat", _) => Output::success("root 755\n"),
                    ("df", _) => Output::success(DF),
                    _ => Output::success(""),
                }
            })
        };
        respond(&f, "LoadState=loaded\nUser=hgl-ai\n");
        let cs = run(&f, &FakeHub::up()).await;
        let get = |cs: &[Check], n: &str| {
            cs.iter()
                .find(|c| c.name == n)
                .cloned()
                .unwrap_or_else(|| panic!("no check {n}: {cs:?}"))
        };
        let su = get(&cs, "server user");
        assert_eq!(su.level, Level::Ok);
        assert_eq!(su.detail, "hgl-ai owns /var/lib/hgl-ai (mode 700)");
        assert_eq!(get(&cs, "console credential").level, Level::Ok);
        assert_eq!(get(&cs, "service hub").detail, "running (system)");
        assert_eq!(
            get(&cs, "service bridge").detail,
            "running (hgl-ai-bridge.service)"
        );
        assert!(!cs.iter().any(|c| c.name == "client user"));
        assert!(!any_fail(&cs), "{cs:?}");
        // The hub is this host's, though this user's configuration has no `[server]`
        // nor `server_user`: the telemetry consumers are checked.
        let cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        assert!(cfg.server.is_none() && cfg.server_user.is_none());
        assert_eq!(get(&cs, "telemetry consumers").level, Level::Ok);
        let hub = FakeHub {
            durables: vec!["KV_HGL_TREES/idle".into()],
            ..FakeHub::up()
        };
        let w = get(&run(&f, &hub).await, "telemetry consumers");
        assert_eq!(w.level, Level::Warn);
        assert!(w.detail.contains("KV_HGL_TREES/idle"), "{w:?}");

        f.readable
            .borrow_mut()
            .insert("/var/lib/hgl-ai/.config/hgl-ai/hub-users/console.cred".into());
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(get(&cs, "console credential").level, Level::Fail);

        // The unit's `HOME` (`--server-home`) wins over the account's home: an existing
        // server user whose passwd home is another directory.
        respond(
            &f,
            "LoadState=loaded\nEnvironment=HOME=/srv/hgl-ai PATH=/usr/bin\nUser=hgl-ai\n",
        );
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(
            get(&cs, "server user").detail,
            "hgl-ai owns /srv/hgl-ai (mode 700)"
        );
        assert_eq!(
            get(&cs, "console credential").level,
            Level::Ok,
            "the passwd home's credential is not the server's"
        );
        f.readable
            .borrow_mut()
            .insert("/srv/hgl-ai/.config/hgl-ai/hub-users/console.cred".into());
        let cs = run(&f, &FakeHub::up()).await;
        let cred = get(&cs, "console credential");
        assert_eq!(cred.level, Level::Fail);
        assert!(cred.detail.starts_with("/srv/hgl-ai/"), "{cred:?}");

        // No hub unit (a client-only host), or one that runs as this user: nothing to
        // separate.
        for unit in [
            "LoadState=not-found\nUser=\n",
            "LoadState=loaded\nUser=agents\n",
        ] {
            respond(&f, unit);
            let cs = run(&f, &FakeHub::up()).await;
            for n in [
                "server user",
                "console credential",
                "service hub",
                "telemetry consumers",
            ] {
                assert!(!cs.iter().any(|c| c.name == n), "{n} for {unit:?}");
            }
        }
    }

    /// The client user's doctor under a plain `sudo -u NAME env HOME=...`: no
    /// `XDG_RUNTIME_DIR` and a reset `PATH`. The bridge is still found running, and the
    /// CLIs on the bridge unit's `PATH` or in `~/.local/bin`.
    #[tokio::test]
    async fn under_a_plain_sudo() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        let home = f.env.home.clone();
        f.env.path_var = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into();
        let run_user = d.path().join("run/user");
        std::fs::create_dir_all(run_user.join("1000")).unwrap();
        f.env.runtime_root = Some(run_user);
        f.tool_at("claude", &home.join(".local/bin"));
        f.tool_at("codex", Path::new("/opt/codex/bin"));
        std::fs::write(
            home.join(".config/systemd/user/hgl-ai-bridge.service"),
            "[Service]\nEnvironment=\"PATH=/opt/codex/bin:/usr/bin:/bin\"\n",
        )
        .unwrap();
        f.on(|c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            let session = c.env.iter().any(|(k, _)| k == "XDG_RUNTIME_DIR");
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output::success(r#"{"loggedIn": true}"#),
                (_, ["sandbox", ..] | ["exec", "resume", ..]) => codex_ok(&a),
                ("/usr/bin/git", ["--version"]) => Output::success("git version 2.43.0\n"),
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("yes\n"),
                ("systemctl", ["--user", "is-active", _]) if session => Output::success("active\n"),
                ("systemctl", ["--user", ..]) => {
                    Output::failure(1, "Failed to connect to bus: No medium found")
                }
                ("df", _) => Output::success(DF),
                _ => Output::success(""),
            }
        });
        let cs = run(&f, &FakeHub::up()).await;
        let get = |n: &str| cs.iter().find(|c| c.name == n).unwrap();
        assert_eq!(
            get("service bridge").detail,
            "running (hgl-ai-bridge.service)"
        );
        let claude = get("cli claude");
        assert_eq!(claude.level, Level::Ok, "{claude:?}");
        assert!(claude.detail.contains(".local/bin/claude"), "{claude:?}");
        assert_eq!(get("cli codex").detail, "/opt/codex/bin/codex (signed in)");
        assert!(!any_fail(&cs), "{cs:?}");

        // Without the runtime directory, the bridge cannot be told from a stopped one.
        f.env.runtime_root = Some(d.path().join("elsewhere"));
        let cs = run(&f, &FakeHub::up()).await;
        let bridge = cs.iter().find(|c| c.name == "service bridge").unwrap();
        assert_eq!(bridge.level, Level::Fail);
    }

    /// The server user's own side: its secrets are mode 0600 and its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn server_side_secrets() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.seats.clear();
        cfg.server = Some(hgl_ai_config::Server {
            units: hgl_ai_config::Units::System,
            ..hgl_ai_config::Server::default()
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let dir = f.env.home.join(".config/hgl-ai/hub-users");
        std::fs::create_dir_all(&dir).unwrap();
        crate::sys::write_atomic(&dir.join("console.cred"), b"x", 0o644).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let bad = cs
            .iter()
            .find(|c| c.name.ends_with("hub-users/console.cred"))
            .unwrap();
        assert_eq!(bad.level, Level::Fail);
        assert!(bad.fix.as_deref().unwrap().contains("chmod 600"));
        assert!(
            !cs.iter().any(|c| c.name == "service bridge"),
            "the server user runs no bridge"
        );
        for n in ["skill claude", "cli codex", "tmux", "lingering"] {
            assert!(!cs.iter().any(|c| c.name == n), "{n} on the server side");
        }
        assert_eq!(
            cs.iter().find(|c| c.name == "work_root").unwrap().level,
            Level::Ok
        );

        // The coordinator's GitHub token: mode 0600, and passed to `gh auth status`.
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.github.token_file = Some("~/.config/hgl-ai/github.token".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let tok = f.env.home.join(".config/hgl-ai/github.token");
        let cs = run(&f, &FakeHub::up()).await;
        let missing = cs.iter().find(|c| c.name == "github token").unwrap();
        assert_eq!(missing.level, Level::Fail);
        assert_eq!(
            missing.fix.as_deref(),
            Some(
                "write the coordinator's bot token there, mode 0600 (see docs/install.md#credentials)"
            )
        );
        crate::sys::write_atomic(&tok, b"github_pat_example\n", 0o644).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(
            cs.iter().find(|c| c.name == "github token").unwrap().level,
            Level::Fail
        );
        crate::sys::write_atomic(&tok, b"github_pat_example\n", 0o600).unwrap();
        run(&f, &FakeHub::up()).await;
        let with_token = f.cmds.borrow().iter().any(|(_, c)| {
            c.args
                == [
                    "auth",
                    "status",
                    "--hostname",
                    hgl_ai_forge::exec::GITHUB_HOST,
                ]
                && c.env
                    .iter()
                    .any(|(k, v)| k == "GH_TOKEN" && v == "github_pat_example")
        });
        assert!(with_token, "gh auth status ran with the token");
        assert!(
            !cs.iter()
                .any(|c| c.name == "console credential" && c.level == Level::Warn)
        );
    }

    #[tokio::test]
    async fn doctor_probes_tier_label_access_with_the_coordinator_token() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.github.owner = hgl_ai_config::default_legacy_owner();
        cfg.github.legacy_presence = Default::default();
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("github".into()),
            profiles: std::collections::BTreeMap::from([(
                "github".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Github,
                    owner: "example".into(),
                    web_base: "https://github.com".into(),
                    api_base: "https://api.github.com".into(),
                    clone_url: hgl_ai_config::default_clone_url(),
                },
            )]),
            repos: std::collections::BTreeMap::new(),
            ..Default::default()
        });
        cfg.github.repos = vec!["hgl-ai".into()];
        cfg.github.token_file = Some("~/.config/hgl-ai/github.token".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let token = f.env.home.join(".config/hgl-ai/github.token");
        crate::sys::write_atomic(&token, b"github_pat_example\n", 0o600).unwrap();

        for allowed in [false, true] {
            f.on(move |cmd| {
                if cmd
                    .args
                    .iter()
                    .any(|s| s == "repos/example/hgl-ai/pulls?state=all&per_page=1")
                {
                    assert!(
                        cmd.env
                            .iter()
                            .any(|(k, v)| k == "GH_TOKEN" && v == "github_pat_example")
                    );
                    Output::success("7\n")
                } else if cmd
                    .args
                    .iter()
                    .any(|s| s == "repos/example/hgl-ai/issues/7/labels/%20")
                {
                    assert!(
                        cmd.env
                            .iter()
                            .any(|(k, v)| k == "GH_TOKEN" && v == "github_pat_example")
                    );
                    assert!(cmd.args.windows(2).any(|args| args == ["-X", "DELETE"]));
                    if allowed {
                        Output {
                            stdout: r#"{"message":"Label does not exist"}"#.into(),
                            ..Output::failure(1, "gh: Label does not exist (HTTP 404)")
                        }
                    } else {
                        Output::failure(1, "HTTP 403\ngithub_pat_example")
                    }
                } else {
                    Output::success("")
                }
            });
            let checks = run(&f, &FakeHub::up()).await;
            let result = check(&checks, "github tier labels")
                .unwrap_or_else(|| panic!("missing github tier labels check: {checks:?}"));
            if allowed {
                assert_eq!(result.level, Level::Ok);
            } else {
                assert_eq!(result.level, Level::Fail);
                assert!(result.line().contains("Issues: write"));
                assert!(!result.line().contains("github_pat_example"));
            }
        }
    }

    /// hgl-ai#1738: with `hgl-ai` on a forge and a `[release]` target keeping `gh` (and a
    /// GitHub token) available, the tier-label probe asks GitHub nothing about it.
    #[tokio::test]
    async fn a_forge_served_hgl_ai_has_no_github_tier_label_probe() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.github.owner = hgl_ai_config::default_legacy_owner();
        cfg.github.legacy_presence = Default::default();
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("mirror".into()),
            profiles: std::collections::BTreeMap::from([(
                "mirror".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Forgejo,
                    owner: "fixture-owner".into(),
                    web_base: "https://forge.example.test".into(),
                    api_base: "https://forge.example.test/api/v1".into(),
                    clone_url: "https://forge.example.test/{owner}/{repo}.git".into(),
                },
            )]),
            ..Default::default()
        });
        cfg.github.repos = vec!["hgl-ai".into()];
        cfg.release = Some(Default::default());
        cfg.github.token_file = Some("~/.config/hgl-ai/github.token".into());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let token = f.env.home.join(".config/hgl-ai/github.token");
        crate::sys::write_atomic(&token, b"github_pat_example\n", 0o600).unwrap();
        f.on(|cmd| {
            assert!(
                !cmd.args.iter().any(|a| a.starts_with("repos/")),
                "GitHub was asked about a forge repository: {:?}",
                cmd.args
            );
            Output::success("")
        });
        let checks = run(&f, &FakeHub::up()).await;
        // The release target keeps its `gh` check; the repository gets no GitHub probe.
        assert!(check(&checks, "gh").is_some(), "{checks:?}");
        assert!(check(&checks, "github tier labels").is_none(), "{checks:?}");
    }

    /// The recipe drift check reads through the forge port it is given, so a host whose
    /// recipe sources are on a Forgejo profile checks them with no `gh` at all (#839).
    #[tokio::test]
    async fn recipe_sources_are_read_through_the_port_without_gh() {
        struct Files;
        impl ForgeFiles for Files {
            fn main_file<'a>(
                &'a self,
                _: &'a Config,
                repo: &'a str,
                path: &'a str,
            ) -> MainFile<'a> {
                let out = (repo, path) == ("hgl-ai", "recipes/hgl-ai.toml");
                Box::pin(async move {
                    Ok(MainBlob {
                        head: "0123456789abcdef0123456789abcdef01234567".into(),
                        content: out.then(|| b"active\n".to_vec()),
                        forge: None,
                    })
                })
            }
        }
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        f.tools.borrow_mut().remove("gh");
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.github.owner = hgl_ai_config::default_legacy_owner();
        cfg.github.legacy_presence = Default::default();
        cfg.github.repos = vec!["hgl-ai".into()];
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("mirror".into()),
            profiles: std::collections::BTreeMap::from([(
                "mirror".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Forgejo,
                    owner: "fixture-owner".into(),
                    web_base: "https://forge.example.test".into(),
                    api_base: "https://forge.example.test/api/v1".into(),
                    clone_url: "https://forge.example.test/{owner}/{repo}.git".into(),
                },
            )]),
            repos: std::collections::BTreeMap::new(),
            ..Default::default()
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let hub = FakeHub {
            active_recipes: vec![crate::hub::ActiveRecipe {
                repo: "hgl-ai".into(),
                content: b"active\n".to_vec(),
                revision: 3,
            }],
            ..FakeHub::up()
        };

        let checks = run_with(&f, &hub, Some(&Files)).await;
        // Every repository is forge-served: GitHub is asked nothing, so `gh` is not
        // required, absent from PATH or without a credential (hgl-ai#1262).
        assert!(check(&checks, "gh").is_none(), "{checks:?}");
        let recipe = check(&checks, "recipe hgl-ai").unwrap();
        assert_eq!(recipe.level, Level::Ok, "{}", recipe.line());
        assert!(recipe.detail.contains("revision 3 matches hgl-ai main"));
        hub.calls.borrow_mut().clear();
        let local = run_local(&f, &hub).await;
        assert!(check(&local, "recipe hgl-ai").is_none());
        assert!(!hub.calls.borrow().contains(&"active_recipes"));
        // Without a port the check is not made.
        let checks = run(&f, &hub).await;
        assert!(check(&checks, "recipe hgl-ai").is_none());
    }

    /// hgl-ai#1262: `gh` needs a GitHub credential only where GitHub serves a repository.
    #[test]
    fn github_is_served_only_where_a_repository_says_so() {
        use hgl_ai_config::{ForgeProfile, ForgeProvider, ForgeRepoOverride};
        let profile = |provider, host: &str| ForgeProfile {
            provider,
            owner: "o".into(),
            web_base: format!("https://{host}"),
            api_base: format!("https://{host}/api"),
            clone_url: format!("https://{host}/{{owner}}/{{repo}}.git"),
        };
        let mut cfg = Config::new("h");
        assert!(github_host(None).is_some(), "no configuration says nothing");
        assert!(
            github_host(Some(&cfg)).is_some(),
            "no repository says nothing"
        );
        let mut none = cfg.clone();
        none.github.repos.clear();
        assert!(
            forge_table_check(&none).is_none(),
            "no repository to resolve"
        );
        cfg.github.repos = vec!["hgl-ai".into(), "tap".into()];
        assert!(
            github_host(Some(&cfg)).is_some(),
            "no `[forge]` table is GitHub"
        );
        // hgl-ai#1894: one row names the missing table and the repositories it sends there.
        let row = forge_table_check(&cfg).unwrap();
        assert_eq!(
            row.level,
            Level::Ok,
            "a valid GitHub setup asks for nothing"
        );
        assert!(row.fix.is_none());
        assert!(
            row.detail.contains("no `[forge]` table: hgl-ai, tap"),
            "{row:?}"
        );
        assert!(row.detail.contains("`[forge]` default profile"), "{row:?}");
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("forge".into()),
            profiles: std::collections::BTreeMap::from([
                (
                    "forge".into(),
                    profile(ForgeProvider::Forgejo, "forge.test"),
                ),
                ("gh".into(), profile(ForgeProvider::Github, "github.com")),
            ]),
            ..Default::default()
        });
        assert!(
            github_host(Some(&cfg)).is_none(),
            "every repository on the forge"
        );
        assert!(forge_table_check(&cfg).is_none(), "the table resolves them");
        cfg.forge.as_mut().unwrap().repos.insert(
            "tap".into(),
            ForgeRepoOverride {
                profile: Some("gh".into()),
                owner: None,
            },
        );
        assert!(
            github_host(Some(&cfg)).is_some(),
            "one repository on GitHub"
        );
        // Every repository on the forge, but a release target configured (hgl-ai#1738).
        cfg.forge.as_mut().unwrap().repos.clear();
        assert!(github_host(Some(&cfg)).is_none());
        cfg.release = Some(Default::default());
        assert_eq!(
            github_host(Some(&cfg)).as_deref(),
            Some(hgl_ai_forge::exec::GITHUB_HOST),
            "the release commands keep `gh`"
        );
    }

    /// A hub whose `nats.conf` still lets every user subscribe to `_INBOX.>` (hgl-ai#111).
    #[tokio::test]
    async fn warns_on_a_shared_inbox() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let conf = f.env.expand(&cfg.paths.data_dir).join("nats.conf");
        std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
        let mut reg = crate::users::Registry::default();
        reg.issue("build-1", crate::users::Role::Seat, false)
            .unwrap();
        let users = crate::nats::Auth::Users(&reg);
        let new = crate::nats::render_conf("127.0.0.1", 4222, Path::new("/s"), &users);
        std::fs::write(&conf, &new).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        assert!(!cs.iter().any(|c| c.name == "hub inboxes"), "{cs:?}");
        let nkey = &reg.get("build-1").unwrap().nkey;
        std::fs::write(&conf, new.replace(&format!("_INBOX.{nkey}.>"), "_INBOX.>")).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let c = cs.iter().find(|c| c.name == "hub inboxes").unwrap();
        assert_eq!(c.level, Level::Warn);
        assert!(
            c.fix.as_deref().unwrap().contains("server install"),
            "{c:?}"
        );
    }

    fn check<'a>(cs: &'a [Check], name: &str) -> Option<&'a Check> {
        cs.iter().find(|c| c.name == name)
    }

    /// Any host: `hub boundary` passes when the canary stays empty, fails when a write
    /// reached it, warns when it cannot tell, and is not tried as the admin (hgl-ai#146).
    #[tokio::test]
    async fn hub_boundary() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let with = |b| FakeHub {
            boundary: b,
            ..FakeHub::up()
        };
        // A client host: no breach seen is no proof, and it cannot audit nats.conf.
        let cs = run(&f, &FakeHub::up()).await;
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.detail.contains("no account audit here"), "{c:?}");
        // One account, no write seen: the ruled warning, no breach claimed.
        let cs = run(
            &f,
            &with(Ok(Some(crate::hub::Boundary {
                accounts: false,
                wrote: Vec::new(),
            }))),
        )
        .await;
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(
            c.detail.starts_with("single account") && !c.detail.contains("arrived"),
            "{c:?}"
        );
        // A plain client host has no hub-side checks.
        assert!(check(&cs, "hub accounts").is_none() && check(&cs, "hub clients").is_none());
        let cs = run(
            &f,
            &with(Ok(Some(crate::hub::Boundary {
                accounts: false,
                wrote: vec!["by the reply route"],
            }))),
        )
        .await;
        // One account: the accepted risk until the cutover, a warning (hgl-ai#141).
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(
            c.detail.starts_with("single account: replies not isolated")
                && c.detail.contains("by the reply route"),
            "{c:?}"
        );
        assert!(!any_fail(&cs), "{cs:?}");
        // Role accounts and still a write: a failure.
        let cs = run(
            &f,
            &with(Ok(Some(crate::hub::Boundary {
                accounts: true,
                wrote: vec!["directly"],
            }))),
        )
        .await;
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(
            c.detail.contains("HGL_CANARY") && c.detail.contains("directly"),
            "{c:?}"
        );
        assert!(any_fail(&cs));
        let cs = run(&f, &with(Err("no bucket HGL_CANARY".into()))).await;
        assert_eq!(check(&cs, "hub boundary").unwrap().level, Level::Warn);
        let cs = run(&f, &with(Ok(None))).await;
        assert!(check(&cs, "hub boundary").is_none(), "{cs:?}");
        // Unreachable: the probe cannot run, "cannot test" (seq 2068, r6 on #192).
        let cs = run(&f, &FakeHub::down()).await;
        let c = check(&cs, "hub boundary").unwrap();
        assert!(
            c.level == Level::Warn && c.detail == "cannot test: the hub is unreachable",
            "{c:?}"
        );
        // The client warning claims no more than it saw.
        let cs = run(&f, &FakeHub::up()).await;
        let c = check(&cs, "hub boundary").unwrap();
        assert!(c.detail.ends_with("the live probe saw no breach"), "{c:?}");
    }

    fn host(name: &str, accounts_capable: bool) -> hgl_ai_proto::HostRecord {
        hgl_ai_proto::HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: name.into(),
            seats: Vec::new(),
            memcap_gb: 0,
            work_root_free_gb: 0,
            min_free_gb: None,
            free_measured: false,
            updated_at: "20261128T000000Z".into(),
            bridge: None,
            accounts_capable,
            seat_builds: None,
        }
    }

    #[tokio::test]
    async fn local_power_check_only_reports_this_host() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut remote = host("remote", true);
        remote.policy.main_node = true;
        remote.policy.can_sleep = true;
        let mut hub = FakeHub {
            hosts: vec![remote],
            ..FakeHub::up()
        };
        let power = |checks: &[Check]| {
            checks
                .iter()
                .any(|c| c.name == "main node power" && c.level == Level::Fail)
        };
        assert!(power(&run(&f, &hub).await));
        assert!(!power(&run_local(&f, &hub).await));
        hub.hosts[0].host = crate::load_config(&f, &f.env).unwrap().unwrap().host;
        assert!(power(&run_local(&f, &hub).await));
    }

    #[tokio::test]
    async fn local_doctor_uses_override_role_instead_of_installed_seat() {
        let d = tempfile::tempdir().unwrap();
        let mut f = healthy(d.path());
        let cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        let cred = hgl_ai_bus::Credential::render_nkey(
            &format!("{}-host", cfg.host),
            "host",
            &nkeys::KeyPair::new_user().seed().unwrap(),
        );
        let path = f.env.home.join("agent.cred");
        f.write(&path, cred.as_bytes(), 0o600).unwrap();
        f.env.credential_override = Some("~/agent.cred".into());
        let hub = FakeHub::up();
        let checks = run_local(&f, &hub).await;
        let token = check(&checks, "token").unwrap();
        assert_eq!(token.level, Level::Ok);
        assert!(token.detail.contains("(host)"));
        assert_eq!(hub.creds.borrow()[0], path.display().to_string());
        assert!(!hub.calls.borrow().contains(&"hosts"));
        assert!(!hub.calls.borrow().contains(&"builder_role"));
    }

    #[tokio::test]
    async fn local_host_agent_checks_the_boundary_without_reading_fleet_buckets() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let cfg = Config::new("alpha");
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let cred = hgl_ai_bus::Credential::render_nkey(
            "alpha-host",
            "host",
            &nkeys::KeyPair::new_user().seed().unwrap(),
        );
        f.write(&f.env.expand(&cfg.hub.token_file), cred.as_bytes(), 0o600)
            .unwrap();
        let hub = FakeHub::up();
        run_local(&f, &hub).await;
        assert_eq!(*hub.calls.borrow(), ["health", "boundary"]);
    }

    #[test]
    fn bridge_doctor_identifies_the_selected_unit_and_outgoing_seats() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), crate::Os::Linux);
        let unit = service::unit_path(&f, Service::Bridge);
        f.write(&unit.with_file_name("hgl-ai-bridge.slot"), b"b\n", 0o600)
            .unwrap();
        f.on(|cmd| {
            assert!(cmd.line().ends_with("hgl-ai-bridge-next.service"));
            Output::success("34\n")
        });
        let mut old = host("example", true);
        old.bridge = Some(hgl_ai_proto::BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: "old".into(),
            pid: 12,
            upgrading: true,
            draining_since: None,
        });
        old.seats.push(hgl_ai_proto::SeatRecord {
            profile: None,
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            role: hgl_ai_proto::Role::Implementor,
            runtime: hgl_ai_proto::Runtime::Codex,
            family: hgl_ai_proto::Family::Gpt,
            model: String::new(),
            effort: None,
            turn: Some(hgl_ai_proto::SeatTurn {
                handoff_seq: None,
                notes_stream: None,
                through: None,
                task: None,
                review: false,
                started_at: String::new(),
                runbook: None,
            }),
            held: None,
            activity: None,
        });
        let detail = bridge_running_detail(&f, &[old], "example");
        assert!(
            detail.contains("hgl-ai-bridge-next.service, PID 34"),
            "{detail}"
        );
        assert!(
            detail.contains("Bridge PID 12 upgrading, 1 turns left serves w1"),
            "{detail}"
        );
    }

    /// hgl-ai#713: the slots' drop-ins must agree, and a seat's CLI must be on the PATH
    /// the selected unit gives the bridge, whatever the caller's own PATH finds.
    #[test]
    fn bridge_service_checks_compare_slots_and_the_service_path() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Fake::new(d.path(), crate::Os::Linux);
        f.env.path_var = "/opt/claude/bin:/usr/bin".into();
        f.tool_at("claude", Path::new("/opt/claude/bin"));
        f.tool_at("codex", Path::new("/usr/bin"));
        let used = [Runtime::Claude, Runtime::Codex];
        let unit = service::unit_path(&f, Service::Bridge);
        let next = unit.with_file_name("hgl-ai-bridge-next.service");
        let slot = unit.with_file_name("hgl-ai-bridge.slot");
        let base = "[Service]\nEnvironment=\"PATH=/usr/bin\"\n";
        let toolchain = b"[Service]\nEnvironment=PATH=/opt/claude/bin:/usr/bin\n";
        f.write(&unit, base.as_bytes(), 0o644).unwrap();
        f.write(&slot, b"a\n", 0o600).unwrap();
        f.write(
            &unit.with_file_name("hgl-ai-bridge.service.d/toolchain.conf"),
            toolchain,
            0o644,
        )
        .unwrap();
        let at = |cs: &[Check], name: &str| {
            let c = check(cs, name).unwrap_or_else(|| panic!("{name}: {cs:?}"));
            (c.level, c.detail.clone())
        };
        // One unit: nothing to compare yet; the drop-in's PATH has both CLIs.
        let cs = bridge_service_checks(&f, &used);
        assert!(check(&cs, "bridge slots").is_none());
        assert_eq!(at(&cs, "bridge PATH").0, Level::Ok);

        // The standby unit lacks the drop-in: a warning naming the variable.
        f.write(&next, base.as_bytes(), 0o644).unwrap();
        let cs = bridge_service_checks(&f, &used);
        let (level, detail) = at(&cs, "bridge slots");
        assert_eq!(level, Level::Warn);
        assert!(detail.contains("set PATH differently"), "{detail}");
        assert_eq!(at(&cs, "bridge PATH").0, Level::Ok);

        // After a handover onto it, the bridge's PATH lacks claude, though the
        // caller's PATH has it.
        f.write(&slot, b"b\n", 0o600).unwrap();
        let cs = bridge_service_checks(&f, &used);
        let (level, detail) = at(&cs, "bridge PATH");
        assert_eq!(level, Level::Warn);
        assert!(detail.contains(": claude;"), "{detail}");
        assert!(!detail.contains("codex"), "{detail}");

        // With the drop-in on both, both checks pass.
        f.write(
            &next.with_file_name("hgl-ai-bridge-next.service.d/toolchain.conf"),
            toolchain,
            0o644,
        )
        .unwrap();
        let cs = bridge_service_checks(&f, &used);
        assert_eq!(at(&cs, "bridge slots").0, Level::Ok);
        assert_eq!(at(&cs, "bridge PATH").0, Level::Ok);
    }

    /// On the hub's host: `hub accounts` reads `nats.conf` against the registry, and
    /// `hub clients` lists the live hosts too old for role accounts (hgl-ai#146).
    #[tokio::test]
    async fn hub_accounts_and_clients() {
        use crate::users::{Registry, Role};
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let dir = f.env.expand(&cfg.paths.data_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut reg = Registry::default();
        for (n, r) in [
            ("build-1", Role::Seat),
            ("hub-admin", Role::Admin),
            ("console", Role::Console),
        ] {
            reg.issue(n, r, false).unwrap();
        }
        reg.save(&f, &dir).unwrap();
        let conf = |auth: &crate::nats::Auth| {
            std::fs::write(
                dir.join("nats.conf"),
                crate::nats::render_conf("127.0.0.1", 4222, Path::new("/s"), auth),
            )
            .unwrap();
        };
        conf(&crate::nats::Auth::Users(&reg));
        let cs = run(&f, &FakeHub::up()).await;
        let c = check(&cs, "hub accounts").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(
            c.detail
                .contains("3 hub users in one account: role boundaries are not enforced"),
            "{c:?}"
        );
        let c = check(&cs, "hub clients").unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        // The hub serves role accounts (the probe's prefix), nats.conf says one account.
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.detail.contains("not the account layout"), "{c:?}");

        // `hub boundary` is `ok` only from the audit: role accounts served, nats.conf
        // audited clean, no breach seen.
        conf(&crate::nats::Auth::Accounts(&reg));
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(check(&cs, "hub accounts").unwrap().level, Level::Ok);
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        assert!(c.detail.contains("passes the account audit"), "{c:?}");
        // The same nats.conf, but a write seen: the breach wins.
        let breached = FakeHub {
            boundary: Ok(Some(crate::hub::Boundary {
                accounts: true,
                wrote: vec!["by the reply route"],
            })),
            ..FakeHub::up()
        };
        let cs = run(&f, &breached).await;
        assert_eq!(check(&cs, "hub boundary").unwrap().level, Level::Fail);
        // A user moved into `HUB`: the admin is not alone there.
        let text = std::fs::read_to_string(dir.join("nats.conf")).unwrap();
        let seat = reg.get("build-1").unwrap().nkey.clone();
        let line = text
            .lines()
            .find(|l| l.contains(&seat))
            .unwrap()
            .to_string();
        let moved = text.replacen(&line, "", 1).replacen(
            "    users: [\n",
            &format!("    users: [\n{line}\n"),
            1,
        );
        std::fs::write(dir.join("nats.conf"), moved).unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let c = check(&cs, "hub accounts").unwrap();
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("build-1 (seat) is in HUB"), "{c:?}");
        let c = check(&cs, "hub boundary").unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.detail.contains("fails the account audit"), "{c:?}");
        std::fs::write(dir.join("nats.conf"), "accounts {").unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        assert_eq!(check(&cs, "hub accounts").unwrap().level, Level::Warn);
        let c = check(&cs, "hub boundary").unwrap();
        assert!(
            c.level == Level::Warn && c.detail.contains("cannot read nats.conf"),
            "{c:?}"
        );

        let hub = FakeHub {
            hosts: vec![
                host("hub", true),
                host("build-2", false),
                host("build-2", false),
                host("lab1", false),
            ],
            ..FakeHub::up()
        };
        let c = run(&f, &hub)
            .await
            .into_iter()
            .find(|c| c.name == "hub clients")
            .unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(c.detail.ends_with(": build-2, lab1"), "{c:?}");
        let hub = FakeHub {
            hosts: vec![host("hub", true), host("hub", true)],
            ..FakeHub::up()
        };
        let cs = run(&f, &hub).await;
        assert!(
            check(&cs, "hub clients")
                .unwrap()
                .detail
                .ends_with("(1 live)")
        );

        // A shared token: `hub auth` warns; no account verdict.
        conf(&crate::nats::Auth::Token("t"));
        let cs = run(&f, &FakeHub::up()).await;
        assert!(check(&cs, "hub accounts").is_none(), "{cs:?}");
    }

    /// A system-installed hub, whose `nats.conf` this user cannot read: `hub accounts`
    /// says what the hub showed this host's user.
    #[tokio::test]
    async fn hub_accounts_from_the_hub() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server_user = Some(hgl_ai_config::ServerUser {
            name: "hgl-ai".into(),
            home: "/var/lib/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let c = run(&f, &FakeHub::up())
            .await
            .into_iter()
            .find(|c| c.name == "hub accounts")
            .unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        let one = FakeHub {
            boundary: Ok(Some(crate::hub::Boundary {
                accounts: false,
                wrote: vec!["by the reply route"],
            })),
            ..FakeHub::up()
        };
        let c = run(&f, &one)
            .await
            .into_iter()
            .find(|c| c.name == "hub accounts")
            .unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
    }

    /// A system-installed hub (no `server` section; `nats.conf` is the server user's):
    /// doctor asks the live hub whether `_INBOX.>` is open (r1 on #119, finding 1).
    #[tokio::test]
    async fn probes_the_hub_for_a_shared_inbox() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let shared = |v| FakeHub {
            shared_inbox: v,
            ..FakeHub::up()
        };
        // A plain client host does not ask.
        let cs = run(&f, &shared(Some(true))).await;
        assert!(!cs.iter().any(|c| c.name == "hub inboxes"), "{cs:?}");
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        assert!(cfg.server.is_none());
        cfg.server_user = Some(hgl_ai_config::ServerUser {
            name: "hgl-ai".into(),
            home: "/var/lib/hgl-ai".into(),
            console_url: None,
            slack: false,
            client_user: None,
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let c = run(&f, &shared(Some(true)))
            .await
            .into_iter()
            .find(|c| c.name == "hub inboxes")
            .unwrap();
        assert_eq!(c.level, Level::Warn);
        assert!(c.detail.contains("the hub lets"), "{c:?}");
        for v in [Some(false), None] {
            let cs = run(&f, &shared(v)).await;
            assert!(!cs.iter().any(|c| c.name == "hub inboxes"), "{v:?}: {cs:?}");
        }
        // Unreachable: the `hub` check says so; no inbox verdict.
        let cs = run(
            &f,
            &FakeHub {
                shared_inbox: Some(true),
                ..FakeHub::down()
            },
        )
        .await;
        assert!(!cs.iter().any(|c| c.name == "hub inboxes"), "{cs:?}");
    }

    #[tokio::test]
    async fn doctor_shows_the_latest_controller_inbox_result() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let mut hub = FakeHub::up();
        let row = |checks: Vec<Check>| {
            checks
                .into_iter()
                .find(|c| c.name == "controller inbox watchdog")
                .unwrap()
        };
        assert_eq!(row(run(&f, &hub).await).detail, "no result recorded");
        let published_at = hgl_ai_proto::parse_stamp("20261129T000000Z").unwrap();
        let checked_at = hgl_ai_proto::parse_stamp("20261129T003000Z").unwrap();
        hub.controller_inbox = Some(InboxCheck {
            checked_at,
            result: InboxCheckResult::Overdue(hgl_ai_bus::InboxNote {
                seq: 42,
                published_at,
                known: true,
            }),
        });
        let overdue = row(run(&f, &hub).await);
        assert_eq!(overdue.level, Level::Warn);
        assert!(
            overdue
                .detail
                .contains("Oldest unread note #42 queued at 20261129T000000Z")
        );
        hub.controller_inbox = Some(InboxCheck {
            checked_at: hgl_ai_proto::parse_stamp("20261129T003100Z").unwrap(),
            result: InboxCheckResult::Clear,
        });
        let clear = row(run(&f, &hub).await);
        assert_eq!(clear.level, Level::Ok);
        assert_eq!(clear.detail, "clear at 20261129T003100Z");
    }

    /// On the hub's host only: consumers on the telemetry streams that outlive a page.
    #[tokio::test]
    async fn lasting_telemetry_consumers() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let cs = run(&f, &FakeHub::up()).await;
        assert!(
            !cs.iter().any(|c| c.name == "telemetry consumers"),
            "not the hub's host"
        );
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server = Some(hgl_ai_config::Server::default());
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let get = |cs: &[Check]| cs.iter().find(|c| c.name == "telemetry consumers").cloned();
        let ok = get(&run(&f, &FakeHub::up()).await).unwrap();
        assert_eq!(ok.level, Level::Ok);
        let hub = FakeHub {
            durables: vec!["KV_HGL_HOSTS/kept".into()],
            ..FakeHub::up()
        };
        let w = get(&run(&f, &hub).await).unwrap();
        assert_eq!(w.level, Level::Warn);
        assert!(w.detail.contains("KV_HGL_HOSTS/kept"), "{}", w.detail);
        assert!(
            w.fix.as_deref().unwrap().contains("nats consumer rm"),
            "{w:?}"
        );
        // Unreachable: the hub check says so; no second warning.
        assert!(get(&run(&f, &FakeHub::down()).await).is_none());
    }

    #[tokio::test]
    async fn warns_on_a_shared_token() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        crate::sys::write_atomic(
            &f.env.home.join(".config/hgl-ai/hub.token"),
            b"c0ffee\n",
            0o600,
        )
        .unwrap();
        let cs = run(&f, &FakeHub::up()).await;
        let auth = cs.iter().find(|c| c.name == "hub auth").unwrap();
        assert_eq!(auth.level, Level::Warn);
        assert!(auth.detail.contains("publish as the owner"), "{auth:?}");
        assert!(!any_fail(&cs));
    }

    /// hgl-ai#1623: on the hub host, a removal the hub has not confirmed is a warning.
    #[tokio::test]
    async fn warns_on_an_unconfirmed_hub_user_removal() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.server = Some(hgl_ai_config::Server {
            auth: hgl_ai_config::HubAuth::Users,
            ..Default::default()
        });
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let auth = |cs: &[Check]| cs.iter().find(|c| c.name == "hub auth").cloned().unwrap();
        assert_eq!(auth(&run(&f, &FakeHub::up()).await).level, Level::Ok);
        let data = f.env.expand(&cfg.paths.data_dir);
        let mut reg = crate::users::Registry::default();
        let key = nkeys::KeyPair::new_user().public_key();
        reg.revoke("gone", &key);
        reg.save(&f, &data).unwrap();
        let w = auth(&run(&f, &FakeHub::up()).await);
        assert_eq!(w.level, Level::Warn);
        assert!(
            w.detail.contains("not confirmed by the hub: gone ("),
            "{w:?}"
        );
        assert!(
            w.fix.as_deref().unwrap().contains("server user apply"),
            "{w:?}"
        );
        // A registry that cannot be read is not an empty one.
        std::fs::write(crate::users::registry_path(&data), "user = 1\n").unwrap();
        let w = auth(&run(&f, &FakeHub::up()).await);
        assert_eq!(w.level, Level::Warn);
        assert!(w.detail.contains("pending removals are unchecked"), "{w:?}");
    }

    #[tokio::test]
    async fn missing_hosts_bucket_has_the_startup_provisioning_fix() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut hub = FakeHub::up();
        hub.missing = vec![KV_HOSTS.into()];
        let cs = run(&f, &hub).await;
        let check = cs.iter().find(|c| c.name == "hub").unwrap();
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("missing HGL_HOSTS"));
        let fix = check.fix.as_deref().unwrap();
        assert!(fix.contains("startup provisioning"), "{fix}");
        assert!(fix.contains("restart the hub service"), "{fix}");
        assert!(fix.contains("`hgl-ai init`"), "{fix}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_each_problem() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let home = f.env.home.clone();
        std::fs::set_permissions(
            home.join(".config/hgl-ai/hub.token"),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap();
        std::fs::write(skill::skill_path(&f.env, Runtime::Claude), "old").unwrap();
        std::fs::remove_file(skill::skill_path(&f.env, Runtime::Codex)).unwrap();
        f.tools.borrow_mut().remove("gh");
        f.on(|c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                (_, ["auth", "status", "--json"]) => Output {
                    code: Some(1),
                    stdout: r#"{"loggedIn": false}"#.into(),
                    ..Output::default()
                },
                (_, ["login", "status"]) => Output::failure(1, "Not logged in"),
                // A CLI without permission profiles or `--strict-config`.
                (_, ["sandbox", ..]) => Output::failure(2, "error: unexpected argument '-P' found"),
                (_, ["exec", "resume", ..]) => {
                    Output::failure(2, "error: unexpected argument '--strict-config' found")
                }
                ("id", _) => Output::success("1000\n"),
                ("loginctl", _) => Output::success("no\n"),
                ("systemctl", [_, "is-active", _]) => Output::failure(3, "inactive"),
                ("df", _) => Output::success(DF.replace("524288000", "10485760")),
                _ => Output::success(""),
            }
        });
        let mut hub = FakeHub::up();
        hub.missing = vec!["HGL_TREES".into()];
        let cs = run(&f, &hub).await;
        let get = |n: &str| {
            cs.iter()
                .find(|c| c.name == n)
                .unwrap_or_else(|| panic!("no check {n}"))
        };
        assert_eq!(get("token").level, Level::Fail);
        assert!(get("token").fix.as_deref().unwrap().contains("chmod 600"));
        assert_eq!(get("hub").level, Level::Fail);
        assert_eq!(get("hub").fix.as_deref(), Some("`hgl-ai init`"));
        assert_eq!(
            get("cli claude").level,
            Level::Fail,
            "not signed in, a fallback uses it"
        );
        assert_eq!(
            get("cli codex").level,
            Level::Fail,
            "not signed in, seat w1 uses it"
        );
        assert_eq!(get("skill claude").level, Level::Warn);
        assert_eq!(get("skill codex").level, Level::Fail);
        assert!(
            get("skill codex")
                .fix
                .as_deref()
                .unwrap()
                .contains("--host build-1")
        );
        assert_eq!(get("service bridge").level, Level::Fail);
        assert_eq!(get("lingering").level, Level::Warn);
        assert_eq!(get("work_root").level, Level::Fail, "10 GB is below 200");
        assert_eq!(get("gh").level, Level::Fail);
        assert!(check(&cs, "codex profile").is_none());
        assert!(check(&cs, "codex config").is_none());
        assert!(any_fail(&cs));
    }

    /// The CLI runs the sandbox but ignores the profile (read-only), and `config.toml`
    /// has a field this CLI does not know: both fail for a seat's runtime.
    #[test]
    fn codex_profile_ignored_or_config_rejected() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let work = f.env.home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        f.on(|c| match c.args.first().map(String::as_str) {
            Some("sandbox") => Output::success(""),
            _ => Output::failure(
                1,
                "Error loading config.toml:\n/h/.codex/config.toml:2:1: unknown configuration \
                 field `not_a_field`\n  |\n2 | not_a_field = 1",
            ),
        });
        let cs = codex_checks(&f, Path::new("/usr/bin/codex"), &work, None);
        assert_eq!(
            levels(&cs),
            [
                ("codex profile".to_string(), Level::Fail),
                ("codex config".to_string(), Level::Fail)
            ]
        );
        assert!(
            cs[0].detail.contains("did not write (exit 0"),
            "{}",
            cs[0].detail
        );
        assert!(cs[1].detail.contains("`not_a_field`"), "{}", cs[1].detail);
        assert!(std::fs::read_dir(&work).unwrap().next().is_none());
        let q = f.cmds.borrow();
        let strict = &q.iter().find(|(_, c)| c.args[0] == "exec").unwrap().1.args;
        assert!(
            strict.contains(&"--strict-config".to_string()),
            "{strict:?}"
        );
        assert_eq!(strict.last().map(String::as_str), Some("-"));
    }

    #[tokio::test]
    async fn no_config_still_checks_tools() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        f.tool("git");
        let cs = run(&f, &FakeHub::down()).await;
        assert_eq!(cs[0].name, "config");
        assert_eq!(cs[0].level, Level::Fail);
        assert!(cs.iter().all(|c| c.name != "hub" && c.name != "token"));
        assert!(cs.iter().any(|c| c.name == "git" && c.level == Level::Ok));
        let j = serde_json::to_value(&cs).unwrap();
        assert_eq!(j[0]["level"], "fail");
    }

    #[tokio::test]
    async fn unreachable_hub() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let cs = run(&f, &FakeHub::down()).await;
        let h = cs.iter().find(|c| c.name == "hub").unwrap();
        assert_eq!(h.level, Level::Fail);
        assert!(h.detail.contains("unreachable"));
        assert!(cs.iter().all(|c| c.name != "hub version"));
    }

    /// The controller's ruling on #254 (r6 at a29ab713): doctor reports a hub below the
    /// fence's floor, nats-server 2.11.7.
    #[tokio::test]
    async fn a_hub_below_the_fence_floor_fails() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        for (version, level) in [
            ("2.15.3", Level::Ok),
            ("2.11.8-RC.1", Level::Ok),
            ("2.11.7+build-1", Level::Ok),
            ("2.11.7", Level::Ok),
            ("2.11.7-RC.1", Level::Fail),
            ("2.11.6", Level::Fail),
            ("2.10.29", Level::Fail),
        ] {
            let hub = FakeHub {
                version: version.into(),
                ..FakeHub::up()
            };
            let cs = run(&f, &hub).await;
            let v = cs.iter().find(|c| c.name == "hub version").unwrap();
            assert_eq!(v.level, level, "{version}: {v:?}");
            assert!(v.detail.contains(version), "{v:?}");
        }
    }
}

#[cfg(all(test, feature = "integration-tests", unix))]
mod provider_probe_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn refused_provider_probe_does_not_echo_credentials_in_doctor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = stream.read(&mut buffer).await.unwrap();
            let body = "fake-token-123456789";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let f = super::tests::healthy(dir.path());
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join("fake.env");
        std::fs::write(&file, format!("ANTHROPIC_BASE_URL=http://{address}\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n", state.display())).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut cfg = crate::load_config(&f, &f.env).unwrap().unwrap();
        cfg.profile.insert(
            "demo".into(),
            hgl_ai_config::Profile {
                runtime: Runtime::Claude,
                family: Some("vendor".parse().unwrap()),
                env_file: Some(file.display().to_string()),
                config_dir: None,
                oauth_token_file: None,
                rotation_limit: None,
            },
        );
        cfg.seats[0].binding = hgl_ai_config::Binding {
            runtime: Runtime::Claude,
            profile: Some("demo".into()),
            family: None,
            tier: None,
            model: Some("demo-model".into()),
            effort: None,
        };
        cfg.seats[0].fallback.clear();
        crate::save_config(&f, &f.env, &cfg).unwrap();
        let checks = run(&f, &crate::hub::fake::FakeHub::up()).await;
        server.await.unwrap();
        assert!(checks.iter().any(|c| c.name == "profile demo"
            && c.level == Level::Fail
            && c.detail.contains("probe failed")));
        assert!(
            checks
                .iter()
                .all(|c| !c.line().contains("fake-token-123456789"))
        );
    }

    #[tokio::test]
    async fn one_token_probe_sends_the_fake_provider_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 2048];
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&bytes);
                if text.contains("\r\n\r\n") && text.contains("\"max_tokens\":1") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            bytes
        });
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("fake.env");
        std::fs::write(&path, format!("ANTHROPIC_BASE_URL=http://{address}\nANTHROPIC_AUTH_TOKEN=fake-token-123456789\nCLAUDE_CONFIG_DIR={}\n", state.display())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let env = hgl_ai_config::provider::load(&path, &[]).ok().unwrap();
        assert!(provider_probe(&env, "fake-model").await);
        let request = String::from_utf8(server.await.unwrap()).unwrap();
        assert!(request.contains("POST /v1/messages"));
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer fake-token-123456789")
        );
        assert!(request.contains("\"max_tokens\":1"));
    }
}
