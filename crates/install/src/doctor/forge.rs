//! `doctor` on the forge (FORGE-3, FORGE-4): the service answers, it is not behind the LTS
//! line's latest, `main` protection matches its configuration (or the lander-only default), and
//! each token has its row's rights and no others. Checks are read-only; `--fix` restores only
//! differences owned by forge provisioning.

use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hgl_ai_bus::{Bus, TickClock, TickSource, TickSubscriber, UtcClock};
use hgl_ai_config::{
    Config, Forge, ForgeInstall, ForgeProtection, ForgeRepository, ForgeRole, parse_version,
};
use hgl_ai_proto::timer::SCHEDULE_FORGE_DOCTOR;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::Check;
use crate::forge::api::{Client, Req};
use crate::forge::probe::{self, Outcome};
use crate::forge::rights::row;
use crate::forge::verify::{short, verify_token};
use crate::forge::{admin_token, latest_of_line, read_token, token_path, version_text};
use crate::hub::Hub;
use crate::sys::{Cmd, System};
use crate::{Env, RealSystem, other};
use hgl_ai_config::SeatAccess;

const FIX: &str = "`hgl-ai doctor --fix`";

#[derive(Clone, Copy)]
pub(super) enum FixSource {
    Manual,
    Scheduled { seq: u64 },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Difference {
    check: String,
    detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FixRecord {
    id: String,
    at: String,
    trigger: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tick: Option<u64>,
    found: Vec<Difference>,
    put_back: String,
}

impl FixRecord {
    fn new(run: &str, source: FixSource, found: Vec<Difference>, change: String) -> Self {
        let (trigger, schedule, tick) = match source {
            FixSource::Manual => ("manual", None, None),
            FixSource::Scheduled { seq } => ("scheduled", Some(SCHEDULE_FORGE_DOCTOR), Some(seq)),
        };
        let put_back = hgl_ai_proto::redact::single_line(&change, 4096);
        let id = hex::encode(Sha256::digest(format!("{run}\n{put_back}").as_bytes()));
        Self {
            id,
            at: hgl_ai_proto::utc_now_stamp(),
            trigger: trigger.to_string(),
            schedule: schedule.map(str::to_string),
            tick,
            found,
            put_back,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum IntentState {
    Intended,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingFix {
    run: String,
    state: IntentState,
    postcondition: crate::forge::provision::Postcondition,
    record: FixRecord,
}

fn new_fix_run() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = hgl_ai_proto::utc_now_stamp();
    let mut hash = Sha256::new();
    hash.update(stamp.as_bytes());
    hash.update(std::process::id().to_be_bytes());
    hash.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    hash.update(format!("{:?}", std::thread::current().id()).as_bytes());
    format!("{}-{}", stamp, &hex::encode(hash.finalize())[..12])
}

fn server_token_identity(user: &str) -> String {
    format!("server-token:{user}")
}

fn postcondition_name(postcondition: &crate::forge::provision::Postcondition) -> String {
    use crate::forge::provision::Postcondition;
    match postcondition {
        Postcondition::Repository { repo } => format!("forge repository {repo}"),
        Postcondition::Teams => "forge teams".into(),
        Postcondition::RepositoryTeams { repo } => format!("forge teams {repo}"),
        Postcondition::Labels { repo } => format!("forge labels {repo}"),
        Postcondition::User { user } => format!("forge user {user}"),
        Postcondition::Token { user } => format!("forge token {user}"),
        Postcondition::CodeOwner { repo } => format!("forge code owner {repo}"),
        Postcondition::Protection { repo } => format!("forge protection {repo}"),
    }
}

struct FixJournal<'a> {
    sys: &'a dyn System,
    path: &'a Path,
    source: FixSource,
    found: &'a [Difference],
    run: &'a str,
    records: &'a mut Vec<PendingFix>,
}

impl FixJournal<'_> {
    fn index(&self, change: &str) -> Option<usize> {
        let put_back = hgl_ai_proto::redact::single_line(change, 4096);
        self.records
            .iter()
            .position(|pending| pending.run == self.run && pending.record.put_back == put_back)
    }
}

impl crate::forge::provision::ChangeObserver for FixJournal<'_> {
    fn intend(
        &mut self,
        change: &str,
        postcondition: &crate::forge::provision::Postcondition,
    ) -> crate::Result<()> {
        let postcondition = postcondition.clone();
        if let Some(index) = self.index(change) {
            self.records[index].postcondition = postcondition;
        } else {
            self.records.push(PendingFix {
                run: self.run.to_string(),
                state: IntentState::Intended,
                postcondition,
                record: FixRecord::new(
                    self.run,
                    self.source,
                    self.found.to_vec(),
                    change.to_string(),
                ),
            });
            if let Err(e) = save_pending(self.sys, self.path, self.records) {
                self.records.pop();
                return Err(other(e));
            }
            return Ok(());
        }
        save_pending(self.sys, self.path, self.records).map_err(other)
    }

    fn complete(&mut self, change: &str) -> crate::Result<()> {
        let index = self
            .index(change)
            .ok_or_else(|| other("forge fix completion has no durable intent"))?;
        self.records[index].state = IntentState::Completed;
        save_pending(self.sys, self.path, self.records).map_err(other)
    }
}

fn fixable(check: &Check) -> bool {
    check.level == super::Level::Fail && check.fix.as_deref() == Some(FIX)
}

fn pending_path(sys: &dyn System, f: &ForgeInstall) -> std::path::PathBuf {
    f.server
        .as_ref()
        .map(|server| sys.env().expand(&server.data_dir))
        .unwrap_or_else(|| sys.env().config_dir())
        .join("forge-fixes.pending.json")
}

fn load_pending(sys: &dyn System, path: &Path) -> Result<Vec<PendingFix>, String> {
    let text = match sys.read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))
}

fn save_pending(sys: &dyn System, path: &Path, records: &[PendingFix]) -> Result<(), String> {
    if records.is_empty() {
        return sys
            .remove_file(path)
            .map_err(|e| format!("cannot remove {}: {e}", path.display()));
    }
    let json = serde_json::to_vec(records).expect("pending forge fix records serialize");
    sys.write(path, &json, 0o600)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

async fn publish_pending(
    sys: &dyn System,
    hub: &impl Hub,
    cfg: &Config,
    path: &Path,
    mut records: Vec<PendingFix>,
) -> (Vec<Check>, bool) {
    let mut out = Vec::new();
    while let Some(pending) = records.first() {
        if pending.state == IntentState::Intended {
            out.push(Check::fail(
                "forge fix record",
                format!(
                    "put back is not confirmed by {}: pending intent retained",
                    postcondition_name(&pending.postcondition)
                ),
                "rerun `hgl-ai doctor --fix` when the forge and its doctor checks are available",
            ));
            return (out, false);
        }
        let record = &pending.record;
        let json = serde_json::to_string(record).expect("forge fix record serializes");
        let change = record.put_back.clone();
        if let Err(e) = hub.record_forge_fix(cfg, &json).await {
            out.push(Check::fail(
                "forge fix record",
                format!("put back: {change}; cannot record it: {e}"),
                "restore hub access, then rerun `hgl-ai doctor --fix` to publish the pending record",
            ));
            return (out, false);
        }
        records.remove(0);
        if let Err(e) = save_pending(sys, path, &records) {
            out.push(Check::fail(
                "forge fix record",
                format!("put back: {change}; recorded, but cannot clear the pending record: {e}"),
                "restore local state write access, then rerun `hgl-ai doctor --fix`",
            ));
            return (out, false);
        }
        out.push(Check::ok(
            "forge fix",
            format!(
                "put back: {change}; recorded in HGL_STATE/{}",
                hgl_ai_proto::KEY_FORGE_FIXES
            ),
        ));
    }
    (out, true)
}

fn postcondition_met(
    postcondition: &crate::forge::provision::Postcondition,
    after: &[Check],
) -> bool {
    if let crate::forge::provision::Postcondition::Token { user } = postcondition {
        let identity = server_token_identity(user);
        return after.iter().any(|check| {
            check.identity.as_deref() == Some(identity.as_str()) && check.level == super::Level::Ok
        });
    }
    let name = postcondition_name(postcondition);
    after
        .iter()
        .any(|check| check.name == name && check.level == super::Level::Ok)
}

fn confirm_intents(records: &mut [PendingFix], run: &str, after: &[Check]) {
    for pending in records
        .iter_mut()
        .filter(|pending| pending.run == run && pending.state == IntentState::Intended)
    {
        if postcondition_met(&pending.postcondition, after) {
            pending.state = IntentState::Completed;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fix(
    sys: &dyn System,
    hub: &impl Hub,
    cfg: &Config,
    f: &ForgeInstall,
    inventory: Option<&Forge>,
    http: &Client,
    configured_hub_store: Option<&Path>,
    before: Vec<Check>,
    source: FixSource,
) -> Vec<Check> {
    let found: Vec<Difference> = before
        .iter()
        .filter(|check| fixable(check))
        .map(|check| Difference {
            check: hgl_ai_proto::redact::single_line(&check.name, 160),
            detail: hgl_ai_proto::redact::single_line(&check.detail, 4096),
        })
        .collect();
    let path = pending_path(sys, f);
    let mut out: Vec<Check> = before
        .iter()
        .filter(|check| fixable(check))
        .map(|check| Check {
            name: check.name.clone(),
            level: super::Level::Warn,
            detail: format!("before repair: {}", check.detail),
            fix: None,
            identity: None,
        })
        .collect();
    let pending = match load_pending(sys, &path) {
        Ok(pending) => pending,
        Err(e) => {
            out.push(Check::fail(
                "forge fix record",
                e,
                "repair the pending record file, then rerun `hgl-ai doctor --fix`",
            ));
            if found.is_empty() {
                let mut all = before;
                all.extend(out);
                return all;
            }
            out.extend(
                checks_inner(
                    sys,
                    f,
                    http,
                    configured_hub_store,
                    chrono::Utc::now(),
                    inventory,
                )
                .await,
            );
            return out;
        }
    };
    let uncertain_run = pending
        .iter()
        .find(|pending| pending.state == IntentState::Intended)
        .map(|pending| pending.run.clone());
    let had_uncertain = uncertain_run.is_some();
    let mut records;
    let run;
    if let Some(active_run) = uncertain_run {
        records = pending;
        run = active_run;
    } else {
        let (published, complete) = publish_pending(sys, hub, cfg, &path, pending).await;
        out.extend(published);
        if !complete || found.is_empty() {
            if found.is_empty() {
                let mut all = before;
                all.extend(out);
                return all;
            }
            out.extend(
                checks_inner(
                    sys,
                    f,
                    http,
                    configured_hub_store,
                    chrono::Utc::now(),
                    inventory,
                )
                .await,
            );
            return out;
        }
        records = Vec::new();
        run = new_fix_run();
    }

    let attempted = {
        let mut journal = FixJournal {
            sys,
            path: &path,
            source,
            found: &found,
            run: &run,
            records: &mut records,
        };
        crate::forge::provision::provision_report_observed(sys, f, inventory, http, &mut journal)
            .await
    };
    let (report, failure) = match attempted {
        Ok(report) => (report, None),
        Err(failure) => (failure.report, Some(failure.error)),
    };
    let changed = !report.changes.is_empty();
    let after = checks_inner(
        sys,
        f,
        http,
        configured_hub_store,
        chrono::Utc::now(),
        inventory,
    )
    .await;
    confirm_intents(&mut records, &run, &after);
    if let Err(e) = save_pending(sys, &path, &records) {
        out.push(Check::fail(
            "forge fix record",
            format!("cannot confirm the pending repairs: {e}"),
            "restore local state write access, then rerun `hgl-ai doctor --fix`",
        ));
    }
    let (published, _) = publish_pending(sys, hub, cfg, &path, records).await;
    out.extend(published);
    if let Some(error) = failure {
        out.push(Check::fail(
            "forge fix",
            error.to_string(),
            "rerun `hgl-ai doctor --fix`",
        ));
    } else if !changed && !had_uncertain {
        out.push(Check::fail(
            "forge fix",
            "provisioning made no change for the reported differences",
            "inspect the remaining doctor findings",
        ));
    }
    out.extend(after);
    out
}

async fn fix_installation(env: Env, source: FixSource) -> crate::Result<Vec<Check>> {
    let sys = RealSystem::new(env);
    let cfg = crate::load_config(&sys, sys.env())?
        .ok_or_else(|| other("doctor --fix --watch requires a configuration"))?;
    let f = cfg
        .resolve_forge_install()?
        .ok_or_else(|| other("doctor --fix --watch requires [forge_install]"))?;
    let http = Client::for_install(&f).map_err(other)?;
    let hub_store = cfg
        .server
        .as_ref()
        .map(|server| sys.env().expand(&server.store_dir));
    let before = checks_inner(
        &sys,
        &f,
        &http,
        hub_store.as_deref(),
        chrono::Utc::now(),
        cfg.forge.as_ref(),
    )
    .await;
    Ok(fix(
        &sys,
        &crate::BusHub,
        &cfg,
        &f,
        cfg.forge.as_ref(),
        &http,
        hub_store.as_deref(),
        before,
        source,
    )
    .await)
}

fn scheduled_result(checks: Vec<Check>) -> crate::Result<()> {
    let failed = checks.iter().any(|check| {
        fixable(check)
            || (matches!(check.name.as_str(), "forge fix" | "forge fix record")
                && check.level == super::Level::Fail)
    });
    for check in checks {
        println!("{}", check.line());
    }
    if failed {
        Err(other(
            "forge doctor repair or recording failed; leaving the tick unacknowledged",
        ))
    } else {
        Ok(())
    }
}

/// Restore forge inventory differences when the scheduler emits `forge-doctor` ticks.
pub async fn watch(bus: &Bus, env: Env, shutdown: impl Future<Output = ()>) -> crate::Result<()> {
    let mut subscriber =
        TickSubscriber::durable(bus, SCHEDULE_FORGE_DOCTOR, [SCHEDULE_FORGE_DOCTOR])
            .await
            .map_err(|e| other(e.to_string()))?;
    println!("watching {SCHEDULE_FORGE_DOCTOR} ticks");
    run_fix_ticks(
        &mut subscriber,
        &UtcClock,
        shutdown,
        async |seq| match fix_installation(env.clone(), FixSource::Scheduled { seq }).await {
            Ok(checks) => scheduled_result(checks),
            Err(e) => {
                eprintln!("{SCHEDULE_FORGE_DOCTOR} tick: {e}");
                Err(e)
            }
        },
    )
    .await
}

async fn run_fix_ticks<S: TickSource, C: TickClock>(
    subscriber: &mut TickSubscriber<S, C>,
    clock: &C,
    shutdown: impl Future<Output = ()>,
    mut pass: impl AsyncFnMut(u64) -> crate::Result<()>,
) -> crate::Result<()> {
    tokio::pin!(shutdown);
    loop {
        let delivery = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            tick = subscriber.next(Duration::from_secs(30)) => tick,
        }
        .map_err(|e| other(e.to_string()))?;
        let Some(tick) = delivery else { continue };
        if clock.now_secs() <= tick.not_after_secs() {
            pass(tick.seq()).await?;
        }
        tick.ack().await.map_err(|e| other(e.to_string()))?;
    }
}

/// Every forge check this host can make: the hub's (with the owner's token), this host's own
/// token, and the contexts that consume it (FORGE-19). A host that configures the forge and has
/// neither a service nor a credential fails: it checks nothing and uses nothing.
pub async fn checks(sys: &dyn System, f: &ForgeInstall, http: &Client) -> Vec<Check> {
    checks_inner(sys, f, http, None, chrono::Utc::now(), None).await
}

/// Check an installation against its declarative inventory as well as its legacy rows.
pub async fn checks_with_inventory(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: &Forge,
    http: &Client,
) -> Vec<Check> {
    checks_inner(sys, f, http, None, chrono::Utc::now(), Some(inventory)).await
}

/// [`checks`] with an optional co-located hub store directory (`[server].store_dir`).
pub async fn checks_for(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
    configured_hub_store: Option<&Path>,
) -> Vec<Check> {
    checks_inner(sys, f, http, configured_hub_store, chrono::Utc::now(), None).await
}

/// [`checks_for`] with the declarative inventory.
pub async fn checks_for_inventory(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: &Forge,
    http: &Client,
    configured_hub_store: Option<&Path>,
) -> Vec<Check> {
    checks_inner(
        sys,
        f,
        http,
        configured_hub_store,
        chrono::Utc::now(),
        Some(inventory),
    )
    .await
}

/// [`checks`] evaluated at an explicit UTC timestamp (for deterministic dump-age tests).
pub async fn checks_at(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Check> {
    checks_inner(sys, f, http, None, now, None).await
}

/// [`checks_for`] evaluated at an explicit UTC timestamp (for deterministic dump-age tests).
pub async fn checks_for_at(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
    configured_hub_store: Option<&Path>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Check> {
    checks_inner(sys, f, http, configured_hub_store, now, None).await
}

async fn checks_inner(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
    configured_hub_store: Option<&Path>,
    now: chrono::DateTime<chrono::Utc>,
    inventory: Option<&Forge>,
) -> Vec<Check> {
    let mut out = Vec::new();
    if f.server.is_some() {
        hub_checks(sys, f, http, configured_hub_store, now, inventory, &mut out).await;
    }
    match &f.credential {
        Some(c) => {
            let path = sys.env().expand(&c.file);
            out.push(match read_token(sys, &path) {
                Ok(t) => token_check(sys, http, f, &c.user, c.role, &t, &path).await,
                Err(e) => Check::fail(
                    format!("forge token {}", c.user),
                    e.to_string(),
                    "`hgl-ai forge credential install --from -` as this host's bridge user",
                ),
            });
            out.extend(context_checks(sys, f));
        }
        None if f.server.is_none() => out.push(Check::fail(
            "forge credential",
            "[forge_install] has neither a server nor a credential on this host",
            "add [forge_install.credential] and run `hgl-ai forge credential install --from -`",
        )),
        None => {}
    }
    out
}

/// The probe's command line in the bridge's own context: this executable, this configuration.
fn probe_cmd(sys: &dyn System) -> Cmd {
    let env = sys.env();
    Cmd::new(env.exe.display().to_string())
        .args([
            "--config".to_string(),
            env.config_path.display().to_string(),
        ])
        .args(["forge", "probe"])
        .timeout(std::time::Duration::from_secs(90))
}

/// The probe runs with this process's user, home and Git configuration. It speaks for the
/// bridge only when the caller is the user the credential belongs to: a privileged doctor can
/// read what the bridge cannot, and one run from another account has another Git configuration.
fn caller_mismatch(sys: &dyn System, credential: &std::path::Path) -> Option<String> {
    let me: Option<u32> = sys
        .query(&Cmd::new("id").arg("-u"))
        .ok()
        .and_then(|o| o.stdout.trim().parse().ok());
    let owner = sys.owner_uid(credential).ok();
    match (me, owner) {
        (Some(m), Some(o)) if m == o => None,
        (Some(m), Some(o)) => Some(format!(
            "doctor runs as uid {m}, the credential belongs to uid {o}: the probe would not be the bridge's"
        )),
        _ => Some("cannot tell who runs doctor and who owns the credential".to_string()),
    }
}

/// One context's probe: its outcome, or why there is none.
fn run_probe(sys: &dyn System, prefix: &[String]) -> Result<Outcome, String> {
    let mut cmd = probe_cmd(sys);
    if let Some((program, args)) = prefix.split_first() {
        let inner = cmd.argv();
        cmd = Cmd::new(program.clone()).args(args.to_vec()).args(inner);
        cmd = cmd.timeout(std::time::Duration::from_secs(90));
    }
    let out = sys.query(&cmd).map_err(|e| e.kind().to_string())?;
    probe::parse(&out.stdout).ok_or_else(|| "it printed no outcome".to_string())
}

/// FORGE-19: the bridge always; the seat's context by the host's mode. In the interim a turn
/// fetches, so a turn that cannot fails the host. After cut-over a turn has no route and no
/// credential: that is healthy when the bridge's probe passes, and a turn that can read the
/// credential, fetch, or read the port fails the host. A confined host with no way to run a
/// turn proves nothing and fails.
fn context_checks(sys: &dyn System, f: &ForgeInstall) -> Vec<Check> {
    let mut out = Vec::new();
    if let Some(c) = &f.credential
        && let Some(why) = caller_mismatch(sys, &sys.env().expand(&c.file))
    {
        out.push(Check::fail(
            "forge bridge context identity",
            why,
            "run `hgl-ai doctor` as the bridge's own user: `sudo -u <user> env HOME=<its home> hgl-ai doctor`",
        ));
    }
    let bridge = run_probe(sys, &[]);
    let bridge_ok = match &bridge {
        Ok(o) if o.credential_readable && o.token_valid && o.fetch_ok && o.port_ok => {
            out.push(Check::ok(
                "forge bridge context",
                "the bridge reads its credential, fetches a repository and reads the port",
            ));
            true
        }
        Ok(o) => {
            let mut bad = Vec::new();
            if !o.credential_readable {
                bad.push("cannot read its credential file");
            } else if !o.token_valid {
                bad.push("reads a credential file that holds no acceptable token (mode 0600, one plain word)");
            }
            if !o.fetch_ok {
                bad.push("cannot fetch a fleet repository");
            }
            if o.route_unknown {
                bad.push("has a forge address of a kind that cannot be tested");
            } else if !o.route_ok {
                bad.push("cannot reach the forge's address");
            } else if !o.port_ok {
                bad.push("reaches the forge but cannot read the port");
            }
            out.push(Check::fail(
                "forge bridge context",
                format!("the bridge {}", bad.join(", ")),
                "`hgl-ai forge credential install --from -` as the bridge's user, then check its Git configuration",
            ));
            false
        }
        Err(e) => {
            out.push(Check::fail(
                "forge bridge context",
                format!("the probe did not run: {e}"),
                "run `hgl-ai forge probe` as the bridge's user",
            ));
            false
        }
    };
    let seat = if f.seat_launcher.is_empty() {
        None
    } else {
        Some(run_probe(sys, &f.seat_launcher))
    };
    out.push(match (f.seat_access, seat) {
        (SeatAccess::Interim, None) => Check::fail(
            "forge seat context",
            "interim mode needs a turn that can fetch, and no seat_launcher says how to run one",
            "set [forge_install] seat_launcher (an unconfined host: [\"/usr/bin/env\"])",
        ),
        (SeatAccess::Interim, Some(Ok(o))) if o.fetch_ok => Check::ok(
            "forge seat context",
            "interim: a turn fetches a fleet repository",
        ),
        (SeatAccess::Interim, Some(Ok(_))) => Check::fail(
            "forge seat context",
            "interim: a turn cannot fetch a fleet repository",
            "give the seat sandbox a route to the forge and its Git configuration, or move the host to seat_access = \"confined\" once the bridge carries every write",
        ),
        (SeatAccess::Interim, Some(Err(e))) => Check::fail(
            "forge seat context",
            format!("interim: the turn's probe did not run: {e}"),
            "check [forge_install] seat_launcher",
        ),
        (SeatAccess::Confined, None) => Check::fail(
            "forge seat context",
            "confined: nothing shows that a turn has no credential and no route: no seat_launcher",
            "set [forge_install] seat_launcher to the command that runs a turn",
        ),
        (SeatAccess::Confined, Some(Ok(o)))
            if o.credential_readable
                || o.fetch_ok
                || o.port_ok
                || o.route_ok
                || o.route_unknown =>
        {
            let mut has = Vec::new();
            if o.credential_readable {
                has.push("read the forge credential");
            }
            if o.fetch_ok {
                has.push("fetch a fleet repository");
            }
            if o.port_ok {
                has.push("read the forge's port");
            }
            if o.route_ok && !o.fetch_ok && !o.port_ok {
                has.push("reach the forge's address (even if it cannot authenticate)");
            }
            if o.route_unknown {
                has.push(
                    "possibly reach the forge (an address of a kind this check cannot test)",
                );
            }
            Check::fail(
                "forge seat context",
                format!("confined: a turn can {}", has.join(", ")),
                "take the credential, the Git configuration and the route from the turn (FORGE-4, FORGE-18): the bridge alone has them",
            )
        }
        (SeatAccess::Confined, Some(Ok(_))) if bridge_ok => Check::ok(
            "forge seat context",
            "confined: a turn has no credential, and the bridge's probe passes",
        ),
        (SeatAccess::Confined, Some(Ok(_))) => Check::fail(
            "forge seat context",
            "confined: a turn has no credential, but the bridge's probe fails, so nothing reaches the forge",
            "fix the bridge context first",
        ),
        (SeatAccess::Confined, Some(Err(e))) => Check::fail(
            "forge seat context",
            format!("confined: the turn's probe did not run: {e}"),
            "check [forge_install] seat_launcher",
        ),
    });
    out
}

async fn hub_checks(
    sys: &dyn System,
    f: &ForgeInstall,
    http: &Client,
    configured_hub_store: Option<&Path>,
    now: chrono::DateTime<chrono::Utc>,
    inventory: Option<&Forge>,
    out: &mut Vec<Check>,
) {
    let Some(s) = &f.server else { return };
    let admin = match admin_token(sys, f) {
        Ok(t) => t,
        Err(e) => {
            out.push(Check::fail(
                "forge service",
                e.to_string(),
                "`hgl-ai forge install` makes the owner's token",
            ));
            return;
        }
    };
    let name = &f.product;
    let version = match http.send(Req::get("/version", &admin)).await {
        Ok(r) if r.ok() => r
            .json()
            .and_then(|v| v["version"].as_str().map(str::to_string)),
        Ok(r) => {
            out.push(Check::fail(
                "forge service",
                format!("{name} answers {} to the owner's token", r.status),
                "check the owner's token file, or the service's `journalctl`",
            ));
            return;
        }
        Err(e) => {
            out.push(Check::fail(
                "forge service",
                format!("{name} does not answer: {e}"),
                format!("`systemctl status {name}`; `hgl-ai forge install` if it is not installed"),
            ));
            return;
        }
    };
    let Some(running) = version.as_deref().and_then(parse_version) else {
        out.push(Check::fail(
            "forge service",
            format!("{name} answers, but its version is unreadable"),
            "check the service's version endpoint",
        ));
        return;
    };
    out.push(Check::ok(
        "forge service",
        format!("{name} {} answers", version_text(running)),
    ));
    out.push(version_check(http, f, &s.releases_url, running).await);
    // The declarative inventory, read only: every difference the provision would repair,
    // named (FORGE-4). A repository beyond the inventory, an extra team or label are not
    // this install's to change and are left alone, as the provision leaves them.
    if let Some(inventory) = inventory {
        let scoped = crate::forge::provision::scoped_repositories(f, inventory);
        let names = crate::forge::provision::team_names(&scoped);
        if let Some(check) = teams_check(http, f, &admin, inventory, &names).await {
            out.push(check);
        }
        for repo in &f.repos {
            let Some(repository) = scoped.get(repo).copied() else {
                continue;
            };
            out.push(repository_check(http, f, &admin, repo, repository).await);
            if !names.is_empty() {
                out.push(repository_teams_check(http, f, &admin, repo, repository, &names).await);
            }
            out.push(labels_check(http, f, &admin, repo, repository, inventory).await);
        }
    }
    for repo in &f.repos {
        out.push(
            protection_check(
                http,
                f,
                &admin,
                repo,
                inventory
                    .and_then(|i| i.repositories.get(repo))
                    .map(|r| &r.protection),
            )
            .await,
        );
        if let Some(co) = f.code_owner.as_deref() {
            out.push(code_owner_check(http, f, &admin, repo, co).await);
        }
    }
    for u in &f.users {
        out.push(user_check(http, f, &admin, &u.name, u.role).await);
        let path = token_path(s, &u.name);
        let path = sys.env().expand(&path.display().to_string());
        if sys.exists(&path) {
            out.push(
                match read_token(sys, &path) {
                    Ok(t) => token_check(sys, http, f, &u.name, u.role, &t, &path).await,
                    Err(e) => Check::fail(
                        format!("forge token {}", u.name),
                        e.to_string(),
                        format!("`chmod 600 {}`", path.display()),
                    ),
                }
                .with_identity(server_token_identity(&u.name)),
            );
        } else {
            out.push(
                Check::warn(
                    format!("forge token {}", u.name),
                    "no token issued yet",
                    "`hgl-ai forge provision`",
                )
                .with_identity(server_token_identity(&u.name)),
            );
        }
    }
    // The authoritative record of every token's scopes, whoever holds it.
    out.push(match crate::forge::scopes::check(sys, f) {
        Ok(detail) => Check::ok("forge token scopes", detail),
        Err(detail) => Check::fail(
            "forge token scopes",
            detail,
            "delete the token on the forge and issue its user a new one with `hgl-ai forge provision`; \
             the check reads the forge's SQLite database and needs `sqlite3` and read access to it",
        ),
    });
    if f.backup.is_some() {
        out.push(crate::forge::backup::doctor_check_for(
            sys,
            f,
            s,
            configured_hub_store,
            now,
        ));
    }
}

/// The configured repository exists on the forge. A `make` one the provision creates; an
/// `adopt` one the import makes, and the provision skips it until then.
async fn repository_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    repo: &str,
    repository: &ForgeRepository,
) -> Check {
    let name = format!("forge repository {repo}");
    match http
        .send(Req::get(format!("/repos/{}/{repo}", f.owner()), admin))
        .await
    {
        Ok(r) if r.ok() => Check::ok(
            name,
            if repository.make {
                "present"
            } else {
                "present (adopted)"
            },
        ),
        Ok(r) if r.status == 404 => {
            if repository.make {
                Check::fail(name, "missing", FIX)
            } else {
                Check::fail(
                    name,
                    "missing; the import makes it (adopt)",
                    "the import, then `hgl-ai forge provision`",
                )
            }
        }
        Ok(r) => Check::fail(
            name,
            format!("the forge answered {}", r.status),
            "check the owner's token",
        ),
        Err(e) => Check::fail(name, e, "check the forge service"),
    }
}

/// Every team the inventory uses exists with its configured permission and members, and the
/// organization prerequisite holds. Teams the forge has beyond the inventory are not managed
/// and are left alone.
async fn teams_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    inventory: &Forge,
    names: &std::collections::BTreeSet<String>,
) -> Option<Check> {
    if names.is_empty() {
        return None;
    }
    let name = "forge teams";
    let owner = f.owner();
    match http.send(Req::get(format!("/orgs/{owner}"), admin)).await {
        Ok(r) if r.ok() => {}
        Ok(r) if r.status == 404 => {
            return Some(Check::fail(
                name,
                format!(
                    "forge owner {owner} is not an organization: [forge] teams and merge_teams require an existing organization"
                ),
                "create the organization before `hgl-ai forge provision`",
            ));
        }
        Ok(r) => {
            return Some(Check::fail(
                name,
                format!("the forge answered {}", r.status),
                "check the owner's token",
            ));
        }
        Err(e) => return Some(Check::fail(name, e, "check the forge service")),
    }
    let existing =
        match crate::forge::provision::list(http, false, admin, &format!("/orgs/{owner}/teams"))
            .await
        {
            Ok(v) => v,
            Err(e) => return Some(Check::fail(name, e.to_string(), "check the forge service")),
        };
    let mut problems = Vec::new();
    for team_name in names {
        let team = &inventory.teams[team_name];
        let Some(found) = existing
            .iter()
            .find(|v| crate::forge::provision::name_matches(v, team_name))
        else {
            problems.push(format!("team {team_name} is absent"));
            continue;
        };
        if !crate::forge::provision::team_permission_matches(found, team.permission) {
            let got = found
                .get("permission")
                .and_then(Value::as_str)
                .unwrap_or_default();
            problems.push(format!(
                "team {team_name} has permission {:?}, [forge] says {}",
                short(got),
                crate::forge::provision::permission_name(team.permission)
            ));
        }
        let team_id = match crate::forge::provision::id(found, "team") {
            Ok(id) => id,
            Err(e) => {
                problems.push(format!("team {team_name}: {e}"));
                continue;
            }
        };
        match crate::forge::provision::list(
            http,
            false,
            admin,
            &format!("/teams/{team_id}/members"),
        )
        .await
        {
            Ok(members) => {
                let current = members
                    .iter()
                    .filter_map(|v| v.get("login").and_then(Value::as_str))
                    .collect::<std::collections::BTreeSet<_>>();
                let wanted = team
                    .members
                    .iter()
                    .map(String::as_str)
                    .collect::<std::collections::BTreeSet<_>>();
                let missing: Vec<_> = wanted.difference(&current).copied().collect();
                let extra: Vec<_> = current.difference(&wanted).copied().collect();
                let mut detail = Vec::new();
                if !missing.is_empty() {
                    detail.push(format!("missing members {}", missing.join(", ")));
                }
                if !extra.is_empty() {
                    detail.push(format!("extra members {}", extra.join(", ")));
                }
                if !detail.is_empty() {
                    problems.push(format!("team {team_name}: {}", detail.join(", ")));
                }
            }
            Err(e) => problems.push(format!("team {team_name}: cannot read its members: {e}")),
        }
    }
    if problems.is_empty() {
        Some(Check::ok(
            name,
            format!("{} teams match [forge]", names.len()),
        ))
    } else {
        Some(Check::fail(name, problems.join("; "), FIX))
    }
}

/// Each configured team is attached to the repository, and no attached team this install
/// manages is left over from an earlier configuration.
async fn repository_teams_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    repo: &str,
    repository: &ForgeRepository,
    managed: &std::collections::BTreeSet<String>,
) -> Check {
    let name = format!("forge teams {repo}");
    let existing = match crate::forge::provision::list_once(
        http,
        false,
        admin,
        &format!("/repos/{}/{repo}/teams", f.owner()),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return Check::fail(name, e.to_string(), "check the forge service"),
    };
    let wanted = repository
        .teams
        .iter()
        .map(String::as_str)
        .chain(repository.protection.merge_teams.iter().map(String::as_str))
        .collect::<std::collections::BTreeSet<_>>();
    let managed = managed
        .iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let (missing, detached) =
        crate::forge::provision::repository_team_problems(&existing, &wanted, &managed);
    let mut problems = Vec::new();
    for team in &missing {
        problems.push(format!("team {team} is not attached"));
    }
    for team in &detached {
        problems.push(format!("team {team} is attached but not configured"));
    }
    if problems.is_empty() {
        Check::ok(name, "teams match [forge]")
    } else {
        Check::fail(name, problems.join("; "), FIX)
    }
}

/// Each configured label exists on the repository with its configured color and description.
async fn labels_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    repo: &str,
    repository: &ForgeRepository,
    inventory: &Forge,
) -> Check {
    let name = format!("forge labels {repo}");
    let existing = match crate::forge::provision::list(
        http,
        false,
        admin,
        &format!("/repos/{}/{repo}/labels", f.owner()),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return Check::fail(name, e.to_string(), "check the forge service"),
    };
    let mut problems = Vec::new();
    for label_name in &repository.labels {
        let label = &inventory.labels[label_name];
        match existing
            .iter()
            .find(|v| v.get("name").and_then(Value::as_str) == Some(label_name.as_str()))
        {
            Some(v) => {
                if !v
                    .get("color")
                    .and_then(Value::as_str)
                    .is_some_and(|c| crate::forge::provision::color_eq(c, &label.color))
                {
                    problems.push(format!("label {label_name} color differs"));
                }
                if v.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    != label.description
                {
                    problems.push(format!("label {label_name} description differs"));
                }
            }
            None => problems.push(format!("label {label_name} is absent")),
        }
    }
    if problems.is_empty() {
        Check::ok(name, "labels match [forge]")
    } else {
        Check::fail(name, problems.join("; "), FIX)
    }
}

async fn version_check(
    http: &Client,
    f: &ForgeInstall,
    releases_url: &str,
    running: (u32, u32, u32),
) -> Check {
    let line = &f.lts_line;
    if running.0.to_string() != *line {
        return Check::fail(
            "forge version",
            format!("{} is not on the LTS line {line}", version_text(running)),
            "`hgl-ai forge upgrade` within the line; a new line is the owner's decision",
        );
    }
    let latest = match http.send(Req::anonymous(releases_url)).await {
        Ok(r) if r.ok() => latest_of_line(&r.body, line),
        _ => None,
    };
    match latest {
        Some(l) if running < l => Check::fail(
            "forge version",
            format!(
                "{} is behind the LTS line's latest {}",
                version_text(running),
                version_text(l)
            ),
            format!("`hgl-ai forge upgrade --to {}`", version_text(l)),
        ),
        Some(l) => Check::ok(
            "forge version",
            format!(
                "{} is the latest of line {line} ({})",
                version_text(running),
                version_text(l)
            ),
        ),
        None => Check::warn(
            "forge version",
            format!(
                "cannot read the LTS line's latest from releases_url; running {}",
                version_text(running)
            ),
            "check [forge.server] releases_url and the host's outbound access",
        ),
    }
}

/// What is wrong with a branch protection record: it must let only `lander` push and merge,
/// and bind administrators.
pub fn protection_problems(v: &Value, lander: &str) -> Vec<String> {
    let names = |key: &str| -> Option<Vec<String>> {
        Some(
            v.get(key)?
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
        )
    };
    let flag = |key: &str| v[key].as_bool();
    let mut p = Vec::new();
    let only_lander = |key: &str| names(key).as_deref() == Some(&[lander.to_string()][..]);
    let empty = |key: &str| names(key).is_none_or(|n| n.is_empty());
    if flag("enable_push") != Some(true) || flag("enable_push_whitelist") != Some(true) {
        p.push("pushes are not limited to a whitelist".to_string());
    }
    if !only_lander("push_whitelist_usernames") {
        p.push(format!("the push whitelist is not {lander} alone"));
    }
    if !empty("push_whitelist_teams") || flag("push_whitelist_deploy_keys") == Some(true) {
        p.push("a team or a deploy key may push".to_string());
    }
    if flag("enable_merge_whitelist") != Some(true) || !only_lander("merge_whitelist_usernames") {
        p.push(format!("the merge whitelist is not {lander} alone"));
    }
    if !empty("merge_whitelist_teams") {
        p.push("a team may merge".to_string());
    }
    if flag("apply_to_admins") != Some(true) {
        p.push("administrators are not bound".to_string());
    }
    p
}

fn configured_protection_problems(
    value: &Value,
    lander: &str,
    protection: &ForgeProtection,
) -> Vec<String> {
    // Only the fields the provision owns, by its own comparison. Another rule's approvals,
    // status checks and signing are somebody's policy and are never a difference.
    let fields = crate::forge::provision::configured_fields(lander, protection);
    crate::forge::provision::protection_differences(value, &fields).map_or_else(
        || vec!["unreadable".to_string()],
        |keys| {
            keys.iter()
                .map(|key| format!("{key} differs from [forge]"))
                .collect()
        },
    )
}

async fn protection_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    repo: &str,
    configured: Option<&ForgeProtection>,
) -> Check {
    let name = format!("forge protection {repo}");
    let Some(lander) = f.lander() else {
        return Check::fail(
            name,
            "no lander user is configured",
            "add a [[forge.user]] with role lander",
        );
    };
    let path = format!(
        "/repos/{}/{repo}/branch_protections/{}",
        f.owner(),
        f.main_branch
    );
    match http.send(Req::get(path, admin)).await {
        Ok(r) if r.ok() => {
            let problems = r.json().map_or_else(
                || vec!["unreadable".to_string()],
                |v| match configured {
                    Some(p) => configured_protection_problems(&v, lander, p),
                    None => protection_problems(&v, lander),
                },
            );
            if problems.is_empty() {
                let enforced =
                    configured.is_some_and(crate::forge::provision::has_enforced_settings);
                let extra = configured.map_or(&[][..], |p| &p.push_users);
                let pushes = crate::forge::provision::push_names(lander, extra).join(", ");
                Check::ok(
                    name,
                    if enforced {
                        format!(
                            "{} protection matches [forge]; pushes only by {pushes}",
                            f.main_branch
                        )
                    } else {
                        format!(
                            "{} moves only by {pushes}; administrators are bound",
                            f.main_branch
                        )
                    },
                )
            } else {
                Check::fail(name, problems.join("; "), FIX)
            }
        }
        Ok(r) if r.status == 404 => Check::fail(
            name,
            format!(
                "{} has no protection (or the repository is absent)",
                f.main_branch
            ),
            FIX,
        ),
        Ok(r) => Check::fail(
            name,
            format!("the forge answered {}", r.status),
            "check the owner's token",
        ),
        Err(e) => Check::fail(name, e, "check the forge service"),
    }
}

/// The repository's configured code owner administers it.
async fn code_owner_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    repo: &str,
    co: &str,
) -> Check {
    let name = format!("forge code owner {repo}");
    if co == f.owner() {
        return Check::ok(name, format!("{co} owns it"));
    }
    let path = format!("/repos/{}/{repo}/collaborators/{co}/permission", f.owner());
    match http.send(Req::get(path, admin)).await {
        Ok(r) if r.ok() => {
            let got = r
                .json()
                .and_then(|v| v["permission"].as_str().map(str::to_string))
                .unwrap_or_default();
            if matches!(got.as_str(), "admin" | "owner") {
                Check::ok(name, format!("{co} administers it"))
            } else {
                Check::fail(
                    name,
                    format!("{co} has permission {:?}, not admin", short(&got)),
                    FIX,
                )
            }
        }
        Ok(r) => Check::fail(
            name,
            format!("{co}: the forge answered {}", r.status),
            "`hgl-ai forge provision` (the code owner must be a user of the forge)",
        ),
        Err(e) => Check::fail(name, e, "check the forge service"),
    }
}

/// The user exists, is an administrator only when its row says so, and holds its row's
/// permission on each repository.
async fn user_check(
    http: &Client,
    f: &ForgeInstall,
    admin: &str,
    user: &str,
    role: ForgeRole,
) -> Check {
    let name = format!("forge user {user}");
    let reply = match http.send(Req::get(format!("/users/{user}"), admin)).await {
        Ok(r) if r.ok() => r,
        Ok(r) if r.status == 404 => {
            return Check::fail(name, "absent", FIX);
        }
        Ok(r) => {
            return Check::fail(
                name,
                format!("the forge answered {}", r.status),
                "check the owner's token",
            );
        }
        Err(e) => return Check::fail(name, e, "check the forge service"),
    };
    let want = row(role);
    let mut problems = Vec::new();
    let is_admin = reply
        .json()
        .and_then(|v| v["is_admin"].as_bool())
        .unwrap_or(false);
    if is_admin != want.admin {
        problems.push(if is_admin {
            "is an administrator".to_string()
        } else {
            "is not an administrator".to_string()
        });
    }
    if let Some(perm) = want.permission {
        for repo in &f.repos {
            let path = format!(
                "/repos/{}/{repo}/collaborators/{user}/permission",
                f.owner()
            );
            match http.send(Req::get(path, admin)).await {
                Ok(r) if r.ok() => {
                    let got = r
                        .json()
                        .and_then(|v| v["permission"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    if got != perm {
                        problems.push(format!(
                            "{repo}: permission {:?}, row says {perm}",
                            short(&got)
                        ));
                    }
                }
                Ok(r) if r.status == 404 => {
                    problems.push(format!("{repo}: no permission record (404)"));
                }
                Ok(r) => problems.push(format!("{repo}: the forge answered {}", r.status)),
                Err(e) => problems.push(format!("{repo}: {e}")),
            }
        }
    }
    if problems.is_empty() {
        Check::ok(
            name,
            match want.permission {
                Some(p) => format!("{role}: {p} on {} repositories", f.repos.len()),
                None => format!("{role}"),
            },
        )
    } else {
        Check::fail(name, problems.join("; "), FIX)
    }
}

/// One token: it belongs to `user`, and the probes show its row's rights and no others.
async fn token_check(
    sys: &dyn System,
    http: &Client,
    f: &ForgeInstall,
    user: &str,
    role: ForgeRole,
    token: &str,
    token_file: &std::path::Path,
) -> Check {
    let name = format!("forge token {user}");
    let fix = format!(
        "issue {user} a new token with `hgl-ai forge provision` and deliver it with `hgl-ai forge credential install --from - --attest <file>`"
    );
    // The token's whole scope list, as the forge recorded it at issuance, bound to this token:
    // the probes cannot show every scope, so without this the check does not pass.
    let attestation = crate::forge::attest::beside(token_file);
    let attested = sys
        .read_to_string(&attestation)
        .map_err(|e| format!("no attestation of its scopes beside it ({})", e.kind()))
        .and_then(|text| {
            let issuer = crate::forge::attest::issuer_public_key(sys, f)?;
            crate::forge::attest::verify(&text, token, user, role, &issuer)
        });
    if let Err(why) = attested {
        return Check::fail(
            name,
            format!("the token's full scope list is not established on this host: {why}"),
            fix,
        );
    }
    match verify_token(http, f, user, role, token).await {
        Ok(detail) => Check::ok(name, format!("{detail}; scopes attested")),
        Err(detail) => Check::fail(name, detail, fix),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hgl_ai_forge::http::Method;
    use hgl_ai_forge::http::scripted::Scripted;
    use serde_json::json;

    use super::*;
    use crate::doctor::Level;
    use crate::forge::api::testutil::{api_path, reply, scripted, token};
    use crate::forge::provision::protection_body;
    use crate::forge::rights::PROBES;
    use crate::sys::fake::Fake;

    fn forge(dir: &std::path::Path) -> ForgeInstall {
        let mut f: ForgeInstall = toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/admin.token"
[[user]]
name = "lander"
role = "lander"
[[user]]
name = "bridge-a"
role = "bridge"
[[user]]
name = "builder-a"
role = "builder"
"#,
            d = dir.display()
        ))
        .unwrap();
        f.attestation_key = Some(crate::forge::attest::test_key().public_key());
        f.validate().unwrap();
        f
    }

    /// A forge as installed: the grants of each user's token follow its row, except where
    /// `flip` changes the status of a probe for one token, and the inventory objects follow
    /// the declarative `[forge]` of the inventory tests.
    struct World {
        version: &'static str,
        latest: &'static str,
        protection: Arc<Mutex<Value>>,
        protection_patch: u16,
        /// (token, scope) pairs whose probe is answered against the row.
        flip: Mutex<Vec<(&'static str, &'static str)>>,
        owner_of: fn(&str) -> (&'static str, ForgeRole),
        /// `GET /repos/{owner}/{repo}` status.
        repo: u16,
        /// `GET /orgs/{owner}` status.
        org: u16,
        /// `GET /orgs/{owner}/teams`.
        teams: Vec<Value>,
        /// `GET /teams/{id}/members`.
        members: Vec<Value>,
        /// `GET /repos/{owner}/{repo}/teams`.
        repo_teams: Vec<Value>,
        /// `GET /repos/{owner}/{repo}/labels`.
        labels: Vec<Value>,
    }

    fn owner_of(token: &str) -> (&'static str, ForgeRole) {
        match token {
            "tlander" => ("lander", ForgeRole::Lander),
            "tbridge" => ("bridge-a", ForgeRole::Bridge),
            "tbuilder" => ("builder-a", ForgeRole::Builder),
            "tscopes" => ("scopes", ForgeRole::Bridge),
            "tsecond" => ("second", ForgeRole::Bridge),
            _ => ("nobody", ForgeRole::Builder),
        }
    }

    /// The handler owns its state; the test clones what it set up.
    impl Clone for World {
        fn clone(&self) -> Self {
            World {
                version: self.version,
                latest: self.latest,
                protection: self.protection.clone(),
                protection_patch: self.protection_patch,
                flip: Mutex::new(self.flip.lock().unwrap().clone()),
                owner_of: self.owner_of,
                repo: self.repo,
                org: self.org,
                teams: self.teams.clone(),
                members: self.members.clone(),
                repo_teams: self.repo_teams.clone(),
                labels: self.labels.clone(),
            }
        }
    }

    fn world() -> World {
        World {
            version: "15.0.12+gitea-1.22.0",
            latest: "v15.0.12",
            protection: Arc::new(Mutex::new(protection_body("main", "lander"))),
            protection_patch: 200,
            flip: Mutex::new(Vec::new()),
            owner_of,
            repo: 200,
            org: 200,
            teams: vec![json!({"id": 1, "name": "maintainers", "permission": "admin"})],
            members: vec![json!({"login": "owner"})],
            repo_teams: vec![json!({"name": "maintainers"})],
            labels: vec![json!({
                "name": "ready",
                "color": "#0e8a16",
                "description": "Ready to take",
            })],
        }
    }

    impl World {
        fn http_with_log(&self) -> (Client, Arc<Scripted>) {
            let w = self.clone();
            scripted(move |r| {
                let Some(path) = api_path(r.url) else {
                    return reply(
                        200,
                        &format!(
                            r#"[{{"tag_name":"{}"}},{{"tag_name":"v17.0.2"}}]"#,
                            w.latest
                        ),
                    );
                };
                let tok = token(r.authorization).unwrap_or_default();
                if tok == "admintoken" {
                    return match path {
                        "/version" => reply(200, &json!({"version": w.version}).to_string()),
                        p if p.starts_with("/users/") => reply(200, r#"{"is_admin":false}"#),
                        p if p.contains("/collaborators/builder-a/permission") => {
                            reply(200, r#"{"permission":"read"}"#)
                        }
                        p if p.contains("/permission") => reply(200, r#"{"permission":"write"}"#),
                        p if p.contains("branch_protections") && r.method == Method::Get => {
                            reply(200, &w.protection.lock().unwrap().to_string())
                        }
                        p if p.contains("branch_protections")
                            && r.method == Method::Patch
                            && w.protection_patch != 200 =>
                        {
                            reply(w.protection_patch, "")
                        }
                        p if p.contains("branch_protections") && r.method == Method::Patch => {
                            let body = r.body.as_ref().unwrap();
                            let mut protection = w.protection.lock().unwrap();
                            for (key, value) in body.as_object().unwrap() {
                                protection[key] = value.clone();
                            }
                            reply(200, &protection.to_string())
                        }
                        "/orgs/fleet" => reply(w.org, "{}"),
                        p if p.starts_with("/orgs/fleet/teams") => {
                            reply(200, &serde_json::to_string(&w.teams).unwrap())
                        }
                        p if p.contains("/teams/") && p.contains("/members") => {
                            reply(200, &serde_json::to_string(&w.members).unwrap())
                        }
                        p if p.starts_with("/repos/fleet/") && p.ends_with("/teams") => {
                            reply(200, &serde_json::to_string(&w.repo_teams).unwrap())
                        }
                        p if p.starts_with("/repos/fleet/") && p.contains("/labels") => {
                            reply(200, &serde_json::to_string(&w.labels).unwrap())
                        }
                        p if p.starts_with("/repos/fleet/") => reply(w.repo, "{}"),
                        other => panic!("unscripted {other}"),
                    };
                }
                let (login, role) = (w.owner_of)(tok);
                if path == "/user" {
                    return reply(200, &json!({"login": login, "is_admin": false}).to_string());
                }
                let probe = PROBES
                    .iter()
                    .find(|p| p.method == r.method.as_str() && p.path_for("fleet", "one") == path)
                    .unwrap_or_else(|| panic!("unscripted probe {path}"));
                let mut granted = row(role).grants(probe.scope);
                if w.flip
                    .lock()
                    .unwrap()
                    .contains(&(token_name(tok), probe.scope))
                {
                    granted = !granted;
                }
                reply(if granted { probe.allowed[0] } else { 403 }, "{}")
            })
        }

        fn http(&self) -> Client {
            self.http_with_log().0
        }
    }

    fn token_name(t: &str) -> &'static str {
        match t {
            "tlander" => "tlander",
            "tbridge" => "tbridge",
            "tscopes" => "tscopes",
            "tsecond" => "tsecond",
            _ => "tbuilder",
        }
    }

    /// The attestation `forge provision` writes beside a token: its role's whole row.
    fn attest_for(
        sys: &Fake,
        token_file: &std::path::Path,
        token: &str,
        user: &str,
        role: ForgeRole,
    ) {
        let scopes: Vec<String> = row(role).scopes.iter().map(|s| s.to_string()).collect();
        sys.write(
            &crate::forge::attest::beside(token_file),
            crate::forge::attest::render(
                token,
                user,
                role,
                &scopes,
                &crate::forge::attest::test_key(),
            )
            .unwrap()
            .as_bytes(),
            0o644,
        )
        .unwrap();
    }

    fn setup(dir: &std::path::Path) -> Fake {
        let sys = Fake::new(dir, crate::Os::Linux);
        for (file, token) in [
            ("admin.token", "admintoken"),
            ("tokens/lander", "tlander"),
            ("tokens/bridge-a", "tbridge"),
            ("tokens/builder-a", "tbuilder"),
        ] {
            sys.write(&dir.join(file), format!("{token}\n").as_bytes(), 0o600)
                .unwrap();
        }
        for (file, token, user, role) in [
            ("tokens/lander", "tlander", "lander", ForgeRole::Lander),
            ("tokens/bridge-a", "tbridge", "bridge-a", ForgeRole::Bridge),
            (
                "tokens/builder-a",
                "tbuilder",
                "builder-a",
                ForgeRole::Builder,
            ),
        ] {
            attest_for(&sys, &dir.join(file), token, user, role);
        }
        sys.write(
            &dir.join("custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys
    }

    fn by_name<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks.iter().find(|c| c.name == name).unwrap_or_else(|| {
            panic!(
                "{name} in {:?}",
                checks.iter().map(|c| &c.name).collect::<Vec<_>>()
            )
        })
    }

    fn inventory() -> Forge {
        toml::from_str(
            r##"
statuses = ["linux"]
[teams.maintainers]
permission = "admin"
members = ["owner"]
[labels.ready]
color = "#0E8A16"
description = "Ready to take"
[repositories.one]
make = true
teams = ["maintainers"]
labels = ["ready"]
[repositories.one.protection]
merge_users = ["lander"]
merge_teams = ["maintainers"]
required_statuses = ["linux"]
require_up_to_date = true
required_approvals = 1
"##,
        )
        .unwrap()
    }

    /// A forge whose inventory objects are exactly the provision's output.
    fn provisioned() -> World {
        let w = world();
        *w.protection.lock().unwrap() = crate::forge::provision::configured_fields(
            "lander",
            &inventory().repositories["one"].protection,
        );
        w
    }

    async fn inventory_checks(dir: &std::path::Path, w: &World) -> (Vec<Check>, Arc<Scripted>) {
        let sys = setup(dir);
        let (http, transport) = w.http_with_log();
        let out = checks_with_inventory(&sys, &forge(dir), &inventory(), &http).await;
        (out, transport)
    }

    #[tokio::test]
    async fn a_forge_as_installed_passes_every_check() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let bad: Vec<_> = out.iter().filter(|c| c.level != Level::Ok).collect();
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(by_name(&out, "forge service").detail.contains("15.0.12"));
        assert!(
            by_name(&out, "forge protection one")
                .detail
                .contains("lander")
        );
    }

    #[tokio::test]
    async fn a_forge_matching_the_inventory_passes_every_check_and_only_reads() {
        let dir = tempfile::tempdir().unwrap();
        let w = provisioned();
        let (out, http) = inventory_checks(dir.path(), &w).await;
        let bad: Vec<_> = out.iter().filter(|c| c.level != Level::Ok).collect();
        assert!(bad.is_empty(), "{bad:#?}");
        for name in [
            "forge repository one",
            "forge teams",
            "forge teams one",
            "forge labels one",
            "forge protection one",
        ] {
            assert_eq!(by_name(&out, name).level, Level::Ok, "{name}");
        }
        // The inventory comparison acts as the owner and reads only: the doctor changes
        // nothing (the fix is I1d). The user-token probes are a separate check.
        assert!(
            http.seen()
                .iter()
                .filter(|r| token(r.authorization.as_deref()) == Some("admintoken"))
                .all(|r| r.method == Method::Get),
            "an inventory check sent a write as the owner: {:?}",
            http.seen()
        );
    }

    #[tokio::test]
    async fn a_configured_push_user_passes_the_doctor_and_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut with = inventory();
        let protection = &mut with.repositories.get_mut("one").unwrap().protection;
        protection.push_users = vec!["extra".into()];
        let w = provisioned();
        w.protection.lock().unwrap()["push_whitelist_usernames"] = json!(["extra", "lander"]);
        for (inventory, level, detail) in [
            (&with, Level::Ok, "pushes only by lander, extra"),
            (&inventory(), Level::Fail, "push_whitelist_usernames"),
        ] {
            let out = checks_with_inventory(&sys, &forge(dir.path()), inventory, &w.http()).await;
            let c = by_name(&out, "forge protection one");
            assert_eq!(c.level, level, "{c:?}");
            assert!(c.detail.contains(detail), "{c:?}");
        }
    }

    #[tokio::test]
    async fn a_repository_the_inventory_says_to_make_is_reported_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = provisioned();
        w.repo = 404;
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge repository one");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("missing"), "{c:?}");
        assert_eq!(c.fix.as_deref(), Some(FIX), "{c:?}");
    }

    #[tokio::test]
    async fn a_repository_still_to_be_adopted_is_reported_with_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = provisioned();
        w.repo = 404;
        let mut inv = inventory();
        let repository = inv.repositories.get_mut("one").unwrap();
        repository.make = false;
        repository.adopt = true;
        let sys = setup(dir.path());
        let out = checks_with_inventory(&sys, &forge(dir.path()), &inv, &w.http()).await;
        let c = by_name(&out, "forge repository one");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("the import makes it"), "{c:?}");
        assert!(c.fix.as_deref().unwrap().contains("import"), "{c:?}");
    }

    #[tokio::test]
    async fn a_team_that_differs_is_named_by_team_and_field() {
        let dir = tempfile::tempdir().unwrap();
        // The organization prerequisite.
        let mut w = provisioned();
        w.org = 404;
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge teams");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("not an organization"), "{c:?}");
        // A team the inventory states is absent.
        let mut w = provisioned();
        w.teams.clear();
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge teams");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("team maintainers is absent"), "{c:?}");
        // The permission differs.
        let mut w = provisioned();
        w.teams[0]["permission"] = json!("read");
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge teams");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail
                .contains("team maintainers has permission \"read\", [forge] says admin"),
            "{c:?}"
        );
        // The members differ.
        let mut w = provisioned();
        w.members = vec![json!({"login": "stranger"})];
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge teams");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail.contains("missing members owner")
                && c.detail.contains("extra members stranger"),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn a_label_and_an_attachment_that_differ_are_named() {
        let dir = tempfile::tempdir().unwrap();
        // The label is absent.
        let mut w = provisioned();
        w.labels.clear();
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge labels one");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("label ready is absent"), "{c:?}");
        // Its color differs.
        let mut w = provisioned();
        w.labels[0]["color"] = json!("#000000");
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge labels one");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("label ready color differs"), "{c:?}");
        // Its description differs.
        let mut w = provisioned();
        w.labels[0]["description"] = json!("Something else");
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge labels one");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail.contains("label ready description differs"),
            "{c:?}"
        );
        // A configured team is not attached to the repository.
        let mut w = provisioned();
        w.repo_teams.clear();
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge teams one");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail.contains("team maintainers is not attached"),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn a_protection_loosened_by_hand_names_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let w = provisioned();
        w.protection.lock().unwrap()["merge_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        let (out, _) = inventory_checks(dir.path(), &w).await;
        let c = by_name(&out, "forge protection one");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail
                .contains("merge_whitelist_usernames differs from [forge]"),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn fix_restores_and_records_loosened_protection_but_a_clean_pass_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let issuer = crate::forge::attest::test_key();
        sys.write(
            &dir.path().join("attest.seed"),
            format!("{}\n", issuer.seed().unwrap()).as_bytes(),
            0o600,
        )
        .unwrap();
        sys.write(
            &dir.path().join("attest.pub"),
            format!("{}\n", issuer.public_key()).as_bytes(),
            0o644,
        )
        .unwrap();
        let f = forge(dir.path());
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let hub = crate::hub::fake::FakeHub::up();
        let w = provisioned();
        w.protection.lock().unwrap()["merge_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        let (http, transport) = w.http_with_log();
        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        assert!(by_name(&before, "forge protection one").fix.as_deref() == Some(FIX));

        let fixed = fix(
            &sys,
            &hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            before,
            FixSource::Manual,
        )
        .await;
        assert_eq!(
            fixed
                .iter()
                .rfind(|check| check.name == "forge protection one")
                .unwrap()
                .level,
            Level::Ok,
            "{fixed:#?}"
        );
        assert_eq!(by_name(&fixed, "forge protection one").level, Level::Warn);
        assert!(
            !crate::doctor::any_fail(&fixed),
            "a repaired and recorded manual pass must not exit with failure: {fixed:#?}"
        );
        assert!(fixed.iter().any(|check| {
            check.name == "forge fix"
                && check.detail.contains("protection updated")
                && check.detail.contains(hgl_ai_proto::KEY_FORGE_FIXES)
        }));
        let records = hub.forge_fixes.borrow().clone();
        assert_eq!(records.len(), 1, "{records:?}");
        let record: Value = serde_json::from_str(&records[0]).unwrap();
        assert_eq!(record["trigger"], json!("manual"));
        assert!(
            record["found"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("merge_whitelist_usernames"),
            "{record}"
        );
        assert!(
            record["put_back"]
                .as_str()
                .unwrap()
                .contains("protection updated"),
            "{record}"
        );
        drop(records);

        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        let unchanged = fix(
            &sys,
            &hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            before,
            FixSource::Scheduled { seq: 9 },
        )
        .await;
        assert!(!unchanged.iter().any(|check| check.name == "forge fix"));
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        let owner_writes: Vec<_> = transport
            .seen()
            .into_iter()
            .filter(|r| {
                token(r.authorization.as_deref()) == Some("admintoken") && r.method != Method::Get
            })
            .collect();
        assert_eq!(owner_writes.len(), 1, "{owner_writes:?}");
        assert_eq!(owner_writes[0].method, Method::Patch);
    }

    #[tokio::test]
    async fn a_partial_publication_failure_keeps_only_the_unpublished_record() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let f = forge(dir.path());
        let path = pending_path(&sys, &f);
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let records = vec![
            PendingFix {
                run: "run".into(),
                state: IntentState::Completed,
                postcondition: crate::forge::provision::Postcondition::Teams,
                record: FixRecord::new(
                    "run",
                    FixSource::Scheduled { seq: 3 },
                    Vec::new(),
                    "one".into(),
                ),
            },
            PendingFix {
                run: "run".into(),
                state: IntentState::Completed,
                postcondition: crate::forge::provision::Postcondition::Teams,
                record: FixRecord::new(
                    "run",
                    FixSource::Scheduled { seq: 3 },
                    Vec::new(),
                    "two".into(),
                ),
            },
        ];
        save_pending(&sys, &path, &records).unwrap();
        let mut hub = crate::hub::fake::FakeHub::up();
        hub.forge_fix_fail_at = Some(2);
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, records).await;
        assert!(!complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        let owed = load_pending(&sys, &path).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].record.put_back, "two");

        hub.forge_fix_fail_at = None;
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, owed).await;
        assert!(complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 2);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn a_committed_append_with_a_lost_response_is_not_published_twice() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let f = forge(dir.path());
        let path = pending_path(&sys, &f);
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let records = vec![PendingFix {
            run: "stable-run".into(),
            state: IntentState::Completed,
            postcondition: crate::forge::provision::Postcondition::Teams,
            record: FixRecord::new(
                "stable-run",
                FixSource::Scheduled { seq: 4 },
                Vec::new(),
                "one".into(),
            ),
        }];
        save_pending(&sys, &path, &records).unwrap();
        let mut hub = crate::hub::fake::FakeHub::up();
        hub.forge_fix_lose_response_at = Some(1);
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, records).await;
        assert!(!complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 1);

        hub.forge_fix_lose_response_at = None;
        let owed = load_pending(&sys, &path).unwrap();
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, owed).await;
        assert!(complete);
        let records = hub.forge_fixes.borrow();
        assert_eq!(records.len(), 1, "the committed line was appended twice");
        let record: Value = serde_json::from_str(&records[0]).unwrap();
        assert!(record["id"].as_str().is_some_and(|id| !id.is_empty()));
        drop(records);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn an_outage_before_the_mutation_keeps_the_intent_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let issuer = crate::forge::attest::test_key();
        sys.write(
            &dir.path().join("attest.seed"),
            format!("{}\n", issuer.seed().unwrap()).as_bytes(),
            0o600,
        )
        .unwrap();
        sys.write(
            &dir.path().join("attest.pub"),
            format!("{}\n", issuer.public_key()).as_bytes(),
            0o644,
        )
        .unwrap();
        let f = forge(dir.path());
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let mut w = provisioned();
        w.protection.lock().unwrap()["merge_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        w.protection_patch = 503;
        let (http, _) = w.http_with_log();
        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        let hub = crate::hub::fake::FakeHub::up();
        let failed = fix(
            &sys,
            &hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            before,
            FixSource::Scheduled { seq: 11 },
        )
        .await;
        assert!(crate::doctor::any_fail(&failed));
        assert!(hub.forge_fixes.borrow().is_empty());
        let path = pending_path(&sys, &f);
        let pending = load_pending(&sys, &path).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, IntentState::Intended);
        assert_eq!(
            pending[0].postcondition,
            crate::forge::provision::Postcondition::Protection { repo: "one".into() }
        );

        w.protection_patch = 200;
        let (http, _) = w.http_with_log();
        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        let repaired = fix(
            &sys,
            &hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            before,
            FixSource::Scheduled { seq: 12 },
        )
        .await;
        assert!(!crate::doctor::any_fail(&repaired), "{repaired:#?}");
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn a_user_named_scopes_does_not_hide_later_server_token_intents_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut f = forge(dir.path());
        for (user, token) in [("scopes", "tscopes"), ("second", "tsecond")] {
            f.users.push(hgl_ai_config::ForgeUser {
                name: user.into(),
                role: ForgeRole::Bridge,
            });
            let path = dir.path().join(format!("tokens/{user}"));
            sys.write(&path, format!("{token}\n").as_bytes(), 0o600)
                .unwrap();
            attest_for(&sys, &path, token, user, ForgeRole::Bridge);
        }
        let after = checks_with_inventory(&sys, &f, &inventory(), &provisioned().http()).await;
        let user_scopes = after
            .iter()
            .find(|check| check.identity.as_deref() == Some("server-token:scopes"))
            .unwrap();
        assert_eq!(user_scopes.name, "forge token scopes");
        assert_eq!(user_scopes.level, Level::Ok);
        let second = after
            .iter()
            .find(|check| check.identity.as_deref() == Some("server-token:second"))
            .unwrap();
        assert_eq!(second.level, Level::Ok);
        let aggregate = after
            .iter()
            .rfind(|check| check.name == "forge token scopes")
            .unwrap();
        assert_eq!(aggregate.identity, None);

        let path = pending_path(&sys, &f);
        let records: Vec<_> = ["scopes", "second"]
            .into_iter()
            .map(|user| PendingFix {
                run: "scopes-restart".into(),
                state: IntentState::Intended,
                postcondition: crate::forge::provision::Postcondition::Token { user: user.into() },
                record: FixRecord::new(
                    "scopes-restart",
                    FixSource::Scheduled { seq: 15 },
                    Vec::new(),
                    format!("token {user}: issued"),
                ),
            })
            .collect();
        save_pending(&sys, &path, &records).unwrap();
        let mut restarted = load_pending(&sys, &path).unwrap();
        confirm_intents(&mut restarted, "scopes-restart", &after);
        assert!(
            restarted
                .iter()
                .all(|pending| pending.state == IntentState::Completed),
            "{restarted:#?}"
        );
        save_pending(&sys, &path, &restarted).unwrap();
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let hub = crate::hub::fake::FakeHub::up();
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, restarted).await;
        assert!(complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 2);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn a_client_token_check_cannot_confirm_a_server_token_intent_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let client_token = dir.path().join("cred/bridge-a");
        sys.write(&client_token, b"tbridge\n", 0o600).unwrap();
        attest_for(
            &sys,
            &client_token,
            "tbridge",
            "bridge-a",
            ForgeRole::Bridge,
        );
        let mut f = forge(dir.path());
        f.credential = Some(hgl_ai_config::ForgeCredential {
            user: "bridge-a".into(),
            role: ForgeRole::Bridge,
            file: client_token.display().to_string(),
        });
        sys.remove_file(&dir.path().join("tokens/bridge-a.attest"))
            .unwrap();
        let duplicated = checks_with_inventory(&sys, &f, &inventory(), &provisioned().http()).await;
        let tokens: Vec<_> = duplicated
            .iter()
            .filter(|check| check.name == "forge token bridge-a")
            .collect();
        assert_eq!(tokens.len(), 2, "{duplicated:#?}");
        assert_eq!(tokens[0].level, Level::Fail, "server token");
        assert_eq!(tokens[1].level, Level::Ok, "client credential");
        assert_eq!(tokens[0].identity.as_deref(), Some("server-token:bridge-a"));
        assert_eq!(tokens[1].identity, None);

        let path = pending_path(&sys, &f);
        let records = vec![PendingFix {
            run: "token-restart".into(),
            state: IntentState::Intended,
            postcondition: crate::forge::provision::Postcondition::Token {
                user: "bridge-a".into(),
            },
            record: FixRecord::new(
                "token-restart",
                FixSource::Scheduled { seq: 14 },
                Vec::new(),
                "token bridge-a: issued".into(),
            ),
        }];
        save_pending(&sys, &path, &records).unwrap();
        let mut restarted = load_pending(&sys, &path).unwrap();
        confirm_intents(&mut restarted, "token-restart", &duplicated);
        assert_eq!(restarted[0].state, IntentState::Intended);
        let server_verification_absent = vec![
            Check::fail("forge service", "unavailable", "restore the forge"),
            Check::ok("forge token bridge-a", "client credential is valid"),
        ];
        confirm_intents(&mut restarted, "token-restart", &server_verification_absent);
        assert_eq!(restarted[0].state, IntentState::Intended);
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let hub = crate::hub::fake::FakeHub::up();
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, restarted.clone()).await;
        assert!(!complete);
        assert!(hub.forge_fixes.borrow().is_empty());

        attest_for(
            &sys,
            &dir.path().join("tokens/bridge-a"),
            "tbridge",
            "bridge-a",
            ForgeRole::Bridge,
        );
        let server_ok = checks_with_inventory(&sys, &f, &inventory(), &provisioned().http()).await;
        confirm_intents(&mut restarted, "token-restart", &server_ok);
        assert_eq!(restarted[0].state, IntentState::Completed);
        save_pending(&sys, &path, &restarted).unwrap();
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, restarted).await;
        assert!(complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn a_recheck_outage_retains_the_intent_until_its_own_check_passes() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let f = forge(dir.path());
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let path = pending_path(&sys, &f);
        let mut records = vec![PendingFix {
            run: "outage-run".into(),
            state: IntentState::Intended,
            postcondition: crate::forge::provision::Postcondition::Protection {
                repo: "one".into(),
            },
            record: FixRecord::new(
                "outage-run",
                FixSource::Scheduled { seq: 13 },
                Vec::new(),
                "repo one: protection updated".into(),
            ),
        }];
        save_pending(&sys, &path, &records).unwrap();
        let (down, _) = scripted(|_| Err("connection failed".into()));
        let outage = checks_with_inventory(&sys, &f, &inventory(), &down).await;
        assert_eq!(by_name(&outage, "forge service").level, Level::Fail);
        assert!(
            !outage
                .iter()
                .any(|check| check.name == "forge protection one")
        );
        confirm_intents(&mut records, "outage-run", &outage);
        assert_eq!(records[0].state, IntentState::Intended);
        let hub = crate::hub::fake::FakeHub::up();
        let (failed, complete) = publish_pending(&sys, &hub, &cfg, &path, records.clone()).await;
        assert!(!complete);
        assert_eq!(by_name(&failed, "forge fix record").level, Level::Fail);
        assert!(hub.forge_fixes.borrow().is_empty());
        assert_eq!(load_pending(&sys, &path).unwrap().len(), 1);

        let available = checks_with_inventory(&sys, &f, &inventory(), &provisioned().http()).await;
        confirm_intents(&mut records, "outage-run", &available);
        assert_eq!(records[0].state, IntentState::Completed);
        save_pending(&sys, &path, &records).unwrap();
        let (_, complete) = publish_pending(&sys, &hub, &cfg, &path, records).await;
        assert!(complete);
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        assert!(!sys.exists(&path));
    }

    #[tokio::test]
    async fn interruption_after_remote_success_reconciles_the_intent_before_publishing() {
        struct Interrupt<'a>(FixJournal<'a>);
        impl crate::forge::provision::ChangeObserver for Interrupt<'_> {
            fn intend(
                &mut self,
                line: &str,
                postcondition: &crate::forge::provision::Postcondition,
            ) -> crate::Result<()> {
                crate::forge::provision::ChangeObserver::intend(&mut self.0, line, postcondition)
            }
            fn complete(&mut self, _: &str) -> crate::Result<()> {
                Err(other("interrupted after remote success"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let issuer = crate::forge::attest::test_key();
        sys.write(
            &dir.path().join("attest.seed"),
            format!("{}\n", issuer.seed().unwrap()).as_bytes(),
            0o600,
        )
        .unwrap();
        sys.write(
            &dir.path().join("attest.pub"),
            format!("{}\n", issuer.public_key()).as_bytes(),
            0o644,
        )
        .unwrap();
        let f = forge(dir.path());
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let w = provisioned();
        w.protection.lock().unwrap()["merge_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        let (http, transport) = w.http_with_log();
        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        let found: Vec<Difference> = before
            .iter()
            .filter(|check| fixable(check))
            .map(|check| Difference {
                check: check.name.clone(),
                detail: check.detail.clone(),
            })
            .collect();
        let path = pending_path(&sys, &f);
        let mut records = Vec::new();
        let interrupted = {
            let journal = FixJournal {
                sys: &sys,
                path: &path,
                source: FixSource::Scheduled { seq: 7 },
                found: &found,
                run: "interrupted-run",
                records: &mut records,
            };
            let mut observer = Interrupt(journal);
            crate::forge::provision::provision_report_observed(
                &sys,
                &f,
                Some(&inventory()),
                &http,
                &mut observer,
            )
            .await
        };
        assert!(interrupted.is_err());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, IntentState::Intended);
        let owed = load_pending(&sys, &path).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].state, IntentState::Intended);
        let owner_writes = || {
            transport
                .seen()
                .into_iter()
                .filter(|r| {
                    token(r.authorization.as_deref()) == Some("admintoken")
                        && r.method != Method::Get
                })
                .count()
        };
        assert_eq!(owner_writes(), 1, "the remote mutation succeeded");

        let hub = crate::hub::fake::FakeHub::up();
        let clean = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        assert!(!clean.iter().any(fixable));
        let recovered = fix(
            &sys,
            &hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            clean,
            FixSource::Scheduled { seq: 8 },
        )
        .await;
        assert!(!crate::doctor::any_fail(&recovered), "{recovered:#?}");
        assert_eq!(hub.forge_fixes.borrow().len(), 1);
        assert!(!sys.exists(&path));
        assert_eq!(owner_writes(), 1, "reconciliation did not mutate again");
    }

    #[tokio::test]
    async fn unpublished_changes_are_replayed_after_restart_on_a_clean_forge() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let issuer = crate::forge::attest::test_key();
        sys.write(
            &dir.path().join("attest.seed"),
            format!("{}\n", issuer.seed().unwrap()).as_bytes(),
            0o600,
        )
        .unwrap();
        sys.write(
            &dir.path().join("attest.pub"),
            format!("{}\n", issuer.public_key()).as_bytes(),
            0o644,
        )
        .unwrap();
        let f = forge(dir.path());
        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        let mut w = provisioned();
        w.protection.lock().unwrap()["merge_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        w.labels.clear();
        let (http, transport) = w.http_with_log();
        let before = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        let unavailable = crate::hub::fake::FakeHub::down();
        let failed = fix(
            &sys,
            &unavailable,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            before,
            FixSource::Scheduled { seq: 9 },
        )
        .await;
        assert!(by_name(&failed, "forge fix record").level == Level::Fail);
        assert!(scheduled_result(failed.clone()).is_err());
        assert_eq!(
            failed
                .iter()
                .find(|check| check.name == "forge protection one")
                .unwrap()
                .level,
            Level::Warn
        );
        let pending = pending_path(&sys, &f);
        let owed: Vec<PendingFix> =
            serde_json::from_str(&sys.read_to_string(&pending).unwrap()).unwrap();
        assert_eq!(owed.len(), 2, "{owed:?}");
        assert!(unavailable.forge_fixes.borrow().is_empty());
        let writes = transport
            .seen()
            .into_iter()
            .filter(|r| {
                token(r.authorization.as_deref()) == Some("admintoken") && r.method != Method::Get
            })
            .count();
        assert_eq!(writes, 2);

        let w = provisioned();
        let (http, transport) = w.http_with_log();
        let recovered_hub = crate::hub::fake::FakeHub::up();
        let clean = checks_with_inventory(&sys, &f, &inventory(), &http).await;
        assert!(!clean.iter().any(fixable));
        let recovered = fix(
            &sys,
            &recovered_hub,
            &cfg,
            &f,
            Some(&inventory()),
            &http,
            None,
            clean,
            FixSource::Scheduled { seq: 10 },
        )
        .await;
        assert!(
            scheduled_result(recovered.clone()).is_ok(),
            "{recovered:#?}"
        );
        assert!(!sys.exists(&pending));
        let records = recovered_hub.forge_fixes.borrow();
        assert_eq!(records.len(), 2, "{records:?}");
        for record in records.iter() {
            let record: Value = serde_json::from_str(record).unwrap();
            assert_eq!(record["tick"], json!(9));
            assert!(!record["put_back"].as_str().unwrap().is_empty());
        }
        drop(records);
        let after = transport
            .seen()
            .into_iter()
            .filter(|r| {
                token(r.authorization.as_deref()) == Some("admintoken") && r.method != Method::Get
            })
            .count();
        assert_eq!(after, 0, "recovery must not provision again");
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_fix_consumes_only_fresh_matching_ticks_once() {
        use hgl_ai_bus::{ScriptedClock, TickMessage};
        use hgl_ai_proto::timer::secs_to_stamp;
        use hgl_ai_proto::{Event, EventKind, TickEvent};

        struct Msg {
            seq: u64,
            subject: String,
            payload: Vec<u8>,
        }
        impl TickMessage for Msg {
            fn seq(&self) -> u64 {
                self.seq
            }
            fn subject(&self) -> &str {
                &self.subject
            }
            fn published_at(&self) -> chrono::DateTime<chrono::Utc> {
                chrono::DateTime::UNIX_EPOCH
            }
            fn payload(&self) -> &[u8] {
                &self.payload
            }
            async fn ack(&self) -> hgl_ai_bus::Result<()> {
                Ok(())
            }
            async fn nak(&self, _: Duration) -> hgl_ai_bus::Result<()> {
                unreachable!()
            }
        }
        struct Source {
            ticks: std::collections::VecDeque<Msg>,
            clock: ScriptedClock,
        }
        impl TickSource for Source {
            type Msg = Msg;
            fn is_durable(&self) -> bool {
                true
            }
            fn cursor(&self) -> Option<u64> {
                None
            }
            async fn next_raw(&mut self, _: Duration) -> hgl_ai_bus::Result<Option<Msg>> {
                let msg = self
                    .ticks
                    .pop_front()
                    .ok_or_else(|| hgl_ai_bus::BusError::Nats("end of scripted ticks".into()))?;
                if msg.seq == 6 {
                    self.clock.advance(2);
                }
                Ok(Some(msg))
            }
        }

        let clock = ScriptedClock::new(100);
        let ticks = [
            (1, "other", 1, 110, false),
            (2, SCHEDULE_FORGE_DOCTOR, 1, 99, false),
            (3, SCHEDULE_FORGE_DOCTOR, 2, 110, false),
            (4, SCHEDULE_FORGE_DOCTOR, 2, 110, false),
            (5, SCHEDULE_FORGE_DOCTOR, 3, 110, true),
            (6, SCHEDULE_FORGE_DOCTOR, 4, 101, true),
        ]
        .into_iter()
        .map(|(stream_seq, schedule, seq, expiry, manual)| {
            let due = secs_to_stamp(90);
            let mut event = Event::new(
                format!("tick-{schedule}-{seq}"),
                due.clone(),
                "scheduler".into(),
                EventKind::Tick,
            );
            event.tick = Some(TickEvent {
                schedule: schedule.into(),
                seq,
                due,
                not_after: secs_to_stamp(expiry),
                manual,
            });
            Msg {
                seq: stream_seq,
                subject: EventKind::Tick.subject(),
                payload: serde_json::to_vec(&event).unwrap(),
            }
        })
        .collect();
        let source = Source {
            ticks,
            clock: clock.clone(),
        };
        let mut subscriber =
            TickSubscriber::with_parts(source, clock.clone(), [SCHEDULE_FORGE_DOCTOR]).unwrap();
        let mut passes = Vec::new();
        let result = run_fix_ticks(
            &mut subscriber,
            &clock,
            std::future::pending(),
            async |seq| {
                passes.push(seq);
                Ok(())
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("end of scripted ticks")
        );
        assert_eq!(passes, [2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_failure_leaves_the_scheduled_tick_unacknowledged() {
        use hgl_ai_bus::{ScriptedClock, TickMessage};
        use hgl_ai_proto::timer::secs_to_stamp;
        use hgl_ai_proto::{Event, EventKind, TickEvent};

        struct Msg {
            acks: Arc<Mutex<Vec<u64>>>,
            subject: String,
            payload: Vec<u8>,
        }
        impl TickMessage for Msg {
            fn seq(&self) -> u64 {
                1
            }
            fn subject(&self) -> &str {
                &self.subject
            }
            fn published_at(&self) -> chrono::DateTime<chrono::Utc> {
                chrono::DateTime::UNIX_EPOCH
            }
            fn payload(&self) -> &[u8] {
                &self.payload
            }
            async fn ack(&self) -> hgl_ai_bus::Result<()> {
                self.acks.lock().unwrap().push(self.seq());
                Ok(())
            }
            async fn nak(&self, _: Duration) -> hgl_ai_bus::Result<()> {
                unreachable!()
            }
        }
        struct Source {
            tick: Option<Msg>,
        }
        impl TickSource for Source {
            type Msg = Msg;
            fn is_durable(&self) -> bool {
                true
            }
            fn cursor(&self) -> Option<u64> {
                None
            }
            async fn next_raw(&mut self, _: Duration) -> hgl_ai_bus::Result<Option<Msg>> {
                self.tick
                    .take()
                    .map(Some)
                    .ok_or_else(|| hgl_ai_bus::BusError::Nats("end of scripted ticks".into()))
            }
        }

        let due = secs_to_stamp(90);
        let mut event = Event::new(
            "tick-forge-doctor-9".into(),
            due.clone(),
            "scheduler".into(),
            EventKind::Tick,
        );
        event.tick = Some(TickEvent {
            schedule: SCHEDULE_FORGE_DOCTOR.into(),
            seq: 9,
            due,
            not_after: secs_to_stamp(110),
            manual: false,
        });
        let acks = Arc::new(Mutex::new(Vec::new()));
        let source = Source {
            tick: Some(Msg {
                acks: acks.clone(),
                subject: EventKind::Tick.subject(),
                payload: serde_json::to_vec(&event).unwrap(),
            }),
        };
        let clock = ScriptedClock::new(100);
        let mut subscriber =
            TickSubscriber::with_parts(source, clock.clone(), [SCHEDULE_FORGE_DOCTOR]).unwrap();
        let result = run_fix_ticks(
            &mut subscriber,
            &clock,
            std::future::pending(),
            async |_| {
                scheduled_result(vec![Check::fail(
                    "forge fix record",
                    "hub unavailable",
                    "rerun",
                )])
            },
        )
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("leaving the tick unacknowledged")
        );
        assert!(acks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_version_behind_the_lts_latest_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut w = world();
        w.version = "15.0.11+gitea-1.22.0";
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge version");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("behind"), "{c:?}");
        assert!(c.fix.as_deref().unwrap().contains("--to 15.0.12"));
    }

    #[tokio::test]
    async fn another_line_than_the_configured_fails_and_a_silent_listing_warns() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut w = world();
        w.version = "17.0.2";
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        assert!(
            by_name(&out, "forge version")
                .detail
                .contains("not on the LTS line")
        );
        let (down, _) = scripted(|r| match api_path(r.url) {
            None => Err("connection failed".into()),
            Some("/version") => reply(200, r#"{"version":"15.0.12"}"#),
            _ => reply(500, ""),
        });
        let out = checks(&sys, &forge(dir.path()), &down).await;
        assert_eq!(by_name(&out, "forge version").level, Level::Warn);
    }

    #[tokio::test]
    async fn a_service_that_does_not_answer_is_one_failure_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let (down, _) = scripted(|_| Err("connection failed".into()));
        let out = checks(&sys, &forge(dir.path()), &down).await;
        assert_eq!(out.len(), 1, "{out:#?}");
        assert_eq!(out[0].level, Level::Fail);
        assert!(out[0].detail.contains("does not answer"));
    }

    #[tokio::test]
    async fn a_token_with_a_right_outside_its_row_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        // The builder's token can write issues.
        let w = world();
        w.flip.lock().unwrap().push(("tbuilder", "write:issue"));
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge token builder-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("outside its row (builder)"), "{c:?}");
        assert!(c.detail.contains("write:issue"), "{c:?}");
        // The others are untouched.
        assert_eq!(by_name(&out, "forge token bridge-a").level, Level::Ok);
    }

    #[tokio::test]
    async fn a_token_lacking_a_right_of_its_row_and_a_foreign_token_fail() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let w = world();
        w.flip.lock().unwrap().push(("tbridge", "write:repository"));
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge token bridge-a");
        assert!(c.detail.contains("lacks rights of its row"), "{c:?}");
        // lander's file holds the bridge's token.
        sys.write(&dir.path().join("tokens/lander"), b"tbridge\n", 0o600)
            .unwrap();
        attest_for(
            &sys,
            &dir.path().join("tokens/lander"),
            "tbridge",
            "lander",
            ForgeRole::Lander,
        );
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token lander");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("belongs to \"bridge-a\""), "{c:?}");
    }

    #[tokio::test]
    async fn a_probe_the_forge_accepts_is_reported_as_a_possible_change() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let (http, _) = scripted(|r| {
            let t = token(r.authorization).unwrap_or_default();
            if t == "admintoken" {
                return match api_path(r.url) {
                    Some("/version") => reply(200, r#"{"version":"15.0.12"}"#),
                    Some(p) if p.starts_with("/users/") => reply(200, r#"{"is_admin":false}"#),
                    Some(p) if p.contains("permission") => reply(200, r#"{"permission":"read"}"#),
                    Some(p) if p.contains("branch_protections") => {
                        reply(200, &protection_body("main", "lander").to_string())
                    }
                    None => reply(200, r#"[{"tag_name":"v15.0.12"}]"#),
                    _ => reply(404, ""),
                };
            }
            match api_path(r.url) {
                Some("/user") => reply(200, r#"{"login":"builder-a","is_admin":false}"#),
                _ if r.method == Method::Post => reply(201, "{}"),
                _ => reply(200, "{}"),
            }
        });
        let mut f = forge(dir.path());
        f.users
            .retain(|u| u.name == "lander" || u.name == "builder-a");
        let out = checks(&sys, &f, &http).await;
        let c = by_name(&out, "forge token builder-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("may have changed state"), "{c:?}");
    }

    #[tokio::test]
    async fn the_owners_token_is_never_the_probe_and_no_token_leaks_into_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let (http, transport) = world().http_with_log();
        let out = checks(&sys, &forge(dir.path()), &http).await;
        let lines: Vec<String> = out.iter().map(Check::line).collect();
        for l in &lines {
            assert!(!l.contains("admintoken") && !l.contains("tbuilder"), "{l}");
        }
        let seen = transport.seen();
        let probes = seen.iter().filter(|r| r.method == Method::Post).count();
        assert!(probes > 0);
        assert!(
            seen.iter().filter(|r| r.method == Method::Post).all(|r| {
                token(r.authorization.as_deref()) != Some("admintoken")
                    && r.body.as_ref() == Some(&json!({}))
            }),
            "the probes are empty-bodied and not the owner's"
        );
    }

    #[test]
    fn protection_must_name_the_lander_alone_and_bind_administrators() {
        let good = protection_body("main", "lander");
        assert!(protection_problems(&good, "lander").is_empty());
        for (key, bad) in [
            ("push_whitelist_usernames", json!(["lander", "bridge-a"])),
            ("merge_whitelist_usernames", json!([])),
            ("push_whitelist_teams", json!(["owners"])),
            ("enable_push_whitelist", json!(false)),
            ("apply_to_admins", json!(false)),
            ("push_whitelist_deploy_keys", json!(true)),
            ("enable_merge_whitelist", json!(false)),
        ] {
            let mut v = good.clone();
            v[key] = bad;
            assert!(!protection_problems(&v, "lander").is_empty(), "{key}");
        }
        assert!(!protection_problems(&json!({}), "lander").is_empty());
    }

    #[test]
    fn configured_protection_accepts_merge_teams_and_ignores_unenforced_statuses() {
        let protection = ForgeProtection {
            merge_users: vec!["lander".into()],
            merge_teams: vec!["maintainers".into()],
            required_statuses: vec!["linux".into()],
            require_up_to_date: true,
            required_approvals: 1,
            ..Default::default()
        };
        let mut value = crate::forge::provision::configured_fields("lander", &protection);
        value["enable_status_check"] = json!(true);
        value["status_check_contexts"] = json!(["hand-policy"]);
        value["require_signed_commits"] = json!(true);
        assert!(configured_protection_problems(&value, "lander", &protection).is_empty());
        assert!(!protection_problems(&value, "lander").is_empty());
        value["merge_whitelist_teams"] = json!([]);
        assert!(
            configured_protection_problems(&value, "lander", &protection)
                .iter()
                .any(|p| p.contains("merge_whitelist_teams"))
        );
    }

    #[test]
    fn configured_protection_names_each_loosened_field_and_keeps_unowned_policy() {
        // No enforced settings: only the landing fields are compared, per field. Approvals and
        // checks somebody set by hand are not a [forge] difference when the config states none.
        let protection = ForgeProtection::default();
        let mut value = crate::forge::provision::landing_fields("lander");
        value["push_whitelist_usernames"] = json!(["lander", "bridge-a"]);
        value["required_approvals"] = json!(2);
        value["enable_status_check"] = json!(true);
        assert_eq!(
            configured_protection_problems(&value, "lander", &protection),
            vec!["push_whitelist_usernames differs from [forge]".to_string()]
        );
        // The configured extra push user is expected, in any order, with or without enforced
        // settings; without it, with another name or as a merge user it is a difference.
        for merge_users in [vec![], vec!["lander".to_string()]] {
            let protection = ForgeProtection {
                push_users: vec!["extra".into()],
                merge_users,
                ..Default::default()
            };
            let mut value = crate::forge::provision::configured_fields("lander", &protection);
            for (key, names, ok) in [
                ("push_whitelist_usernames", json!(["lander", "extra"]), true),
                ("push_whitelist_usernames", json!(["extra", "lander"]), true),
                ("push_whitelist_usernames", json!(["lander"]), false),
                ("push_whitelist_usernames", json!(["extra"]), false),
                (
                    "push_whitelist_usernames",
                    json!(["lander", "other"]),
                    false,
                ),
                (
                    "push_whitelist_usernames",
                    json!(["lander", "extra", "other"]),
                    false,
                ),
                (
                    "merge_whitelist_usernames",
                    json!(["lander", "extra"]),
                    false,
                ),
            ] {
                let before = value[key].take();
                value[key] = names;
                let problems = configured_protection_problems(&value, "lander", &protection);
                let wanted = if ok {
                    vec![]
                } else {
                    vec![format!("{key} differs from [forge]")]
                };
                assert_eq!(problems, wanted, "{}", value[key]);
                value[key] = before;
            }
        }
        // Enforced settings: each enforced field is compared and named.
        let protection = ForgeProtection {
            merge_users: vec!["lander".into()],
            require_up_to_date: true,
            required_approvals: 1,
            ..Default::default()
        };
        let mut value = crate::forge::provision::configured_fields("lander", &protection);
        value["required_approvals"] = json!(4);
        value["block_on_outdated_branch"] = json!(false);
        let problems = configured_protection_problems(&value, "lander", &protection);
        assert!(
            problems.contains(&"required_approvals differs from [forge]".to_string()),
            "{problems:?}"
        );
        assert!(
            problems.contains(&"block_on_outdated_branch differs from [forge]".to_string()),
            "{problems:?}"
        );
    }

    // ---- FORGE-19: the contexts that consume the forge on a host ----

    /// A consuming host: no service, one bridge credential, a turn launcher; `access` says
    /// what the host's seats may do.
    fn client(dir: &std::path::Path, access: &str) -> ForgeInstall {
        let mut f = forge(dir);
        f.server = None;
        f.users.clear();
        let file = dir.join("cred/forge.token");
        f.credential = Some(hgl_ai_config::ForgeCredential {
            user: "bridge-a".into(),
            role: ForgeRole::Bridge,
            file: file.display().to_string(),
        });
        f.seat_launcher = vec!["/usr/bin/env".into()];
        f.seat_access = if access == "interim" {
            SeatAccess::Interim
        } else {
            SeatAccess::Confined
        };
        f
    }

    /// The probe's reply in each context: `bridge` for the bridge's own command, `seat` for the
    /// one that starts with the launcher.
    fn host(dir: &std::path::Path, bridge: &'static str, seat: &'static str) -> Fake {
        let sys = setup(dir);
        sys.write(&dir.join("cred/forge.token"), b"tbridge\n", 0o600)
            .unwrap();
        attest_for(
            &sys,
            &dir.join("cred/forge.token"),
            "tbridge",
            "bridge-a",
            ForgeRole::Bridge,
        );
        let me = std::os::unix::fs::MetadataExt::uid(
            &std::fs::metadata(dir.join("cred/forge.token")).unwrap(),
        );
        sys.on(move |c| {
            if c.line() == "id -u" {
                crate::sys::Output::success(format!("{me}\n"))
            } else if c.program == "/usr/bin/env" {
                crate::sys::Output::success(seat)
            } else {
                crate::sys::Output::success(bridge)
            }
        });
        sys
    }

    const ALL_OK: &str = "credential readable\ntoken ok\nfetch ok\nport ok\nroute ok\n";
    const NO_ROUTE: &str =
        "credential unreadable\ntoken invalid\nfetch FAIL\nport FAIL\nroute FAIL\n";

    async fn contexts(sys: &Fake, f: &ForgeInstall) -> Vec<Check> {
        checks(sys, f, &world().http())
            .await
            .into_iter()
            .filter(|c| c.name.contains("context"))
            .collect()
    }

    #[tokio::test]
    async fn interim_a_turn_that_can_fetch_is_healthy_and_one_that_cannot_fails_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "interim");
        let sys = host(dir.path(), ALL_OK, ALL_OK);
        let c = contexts(&sys, &f).await;
        assert!(c.iter().all(|c| c.level == Level::Ok), "{c:#?}");
        // The seat sandbox cannot fetch: the host fails, and the bridge's own is still fine.
        let sys = host(dir.path(), ALL_OK, NO_ROUTE);
        let c = contexts(&sys, &f).await;
        assert_eq!(by_name(&c, "forge bridge context").level, Level::Ok);
        let seat = by_name(&c, "forge seat context");
        assert_eq!(seat.level, Level::Fail, "{seat:?}");
        assert!(seat.detail.contains("cannot fetch"), "{seat:?}");
        // The probe really ran through the launcher.
        assert!(
            sys.queries()
                .iter()
                .any(|q| q.starts_with("/usr/bin/env ") && q.ends_with("forge probe"))
        );
    }

    #[tokio::test]
    async fn after_cutover_a_turn_with_no_route_and_no_credential_is_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "confined");
        let sys = host(dir.path(), ALL_OK, NO_ROUTE);
        let c = contexts(&sys, &f).await;
        assert!(c.iter().all(|c| c.level == Level::Ok), "{c:#?}");
    }

    #[tokio::test]
    async fn after_cutover_a_turn_that_can_read_the_credential_fails_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "confined");
        let sys = host(
            dir.path(),
            ALL_OK,
            "credential readable\ntoken ok\nfetch FAIL\nport FAIL\nroute FAIL\n",
        );
        let c = contexts(&sys, &f).await;
        let seat = by_name(&c, "forge seat context");
        assert_eq!(seat.level, Level::Fail);
        assert!(
            seat.detail.contains("can read the forge credential"),
            "{seat:?}"
        );
    }

    #[tokio::test]
    async fn a_bridge_that_cannot_read_its_credential_fails_in_either_mode() {
        for access in ["interim", "confined"] {
            let dir = tempfile::tempdir().unwrap();
            let f = client(dir.path(), access);
            let sys = host(
                dir.path(),
                "credential unreadable\ntoken invalid\nfetch ok\nport FAIL\nroute ok\n",
                NO_ROUTE,
            );
            let c = contexts(&sys, &f).await;
            let b = by_name(&c, "forge bridge context");
            assert_eq!(b.level, Level::Fail, "{access}");
            assert!(
                b.detail.contains("cannot read its credential"),
                "{access}: {b:?}"
            );
        }
        // After cut-over a failing bridge is not rescued by a turn that has nothing.
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "confined");
        let sys = host(dir.path(), NO_ROUTE, NO_ROUTE);
        let c = contexts(&sys, &f).await;
        assert_eq!(by_name(&c, "forge seat context").level, Level::Fail);
    }

    #[tokio::test]
    async fn a_probe_that_prints_nothing_readable_is_a_failure_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "interim");
        let sys = host(dir.path(), "sudo: a password is required\n", "");
        let c = contexts(&sys, &f).await;
        assert!(c.iter().all(|c| c.level == Level::Fail), "{c:#?}");
    }

    #[tokio::test]
    async fn without_a_launcher_neither_mode_can_show_its_turn_and_both_fail() {
        let dir = tempfile::tempdir().unwrap();
        for (access, level) in [("interim", Level::Fail), ("confined", Level::Fail)] {
            let mut f = client(dir.path(), access);
            f.seat_launcher.clear();
            let sys = host(dir.path(), ALL_OK, ALL_OK);
            let c = contexts(&sys, &f).await;
            assert_eq!(by_name(&c, "forge seat context").level, level, "{access}");
        }
    }

    #[tokio::test]
    async fn a_client_profile_with_no_credential_is_not_silent() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = client(dir.path(), "interim");
        f.credential = None;
        let sys = setup(dir.path());
        let out = checks(&sys, &f, &world().http()).await;
        assert_eq!(out.len(), 1, "{out:#?}");
        assert_eq!(out[0].level, Level::Fail);
        assert!(out[0].detail.contains("neither a server nor a credential"));
    }

    #[tokio::test]
    async fn a_missing_permission_record_for_an_existing_repository_fails_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let (http, _) = scripted(|r| match api_path(r.url) {
            None => reply(200, r#"[{"tag_name":"v15.0.12"}]"#),
            Some("/version") => reply(200, r#"{"version":"15.0.12"}"#),
            Some(p) if p.starts_with("/users/") => reply(200, r#"{"is_admin":false}"#),
            Some(p) if p.contains("/permission") => reply(404, "{}"),
            Some(p) if p.contains("branch_protections") => {
                reply(200, &protection_body("main", "lander").to_string())
            }
            _ => reply(404, ""),
        });
        let out = checks(&sys, &forge(dir.path()), &http).await;
        let c = by_name(&out, "forge user bridge-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("no permission record"), "{c:?}");
    }

    #[tokio::test]
    async fn an_answer_that_is_not_the_scopes_own_fails_the_token_check() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        // The forge throttles every read probe: 429 says nothing about the token's rights.
        let (http, _) = scripted(|r| {
            let t = token(r.authorization).unwrap_or_default();
            match api_path(r.url) {
                Some("/user") if t == "tbridge" => {
                    reply(200, r#"{"login":"bridge-a","is_admin":false}"#)
                }
                Some(_) if t == "tbridge" && r.method == Method::Get => reply(429, ""),
                Some(_) if t == "tbridge" => reply(403, ""),
                None => reply(200, r#"[{"tag_name":"v15.0.12"}]"#),
                _ => reply(404, ""),
            }
        });
        let mut f = client(dir.path(), "confined");
        f.credential.as_mut().unwrap().file =
            dir.path().join("tokens/bridge-a").display().to_string();
        f.seat_launcher.clear();
        let out = checks(&sys, &f, &http).await;
        let c = by_name(&out, "forge token bridge-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("no clear answer"), "{c:?}");
    }

    /// FORGE-19: a skill or a prompt names no address and no credential path.
    #[test]
    fn no_skill_or_prompt_names_a_forge_address_or_a_credential_path() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["skill", "crates/roles/src/prompt"] {
            let mut stack = vec![root.join(dir)];
            while let Some(d) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&d) else {
                    continue;
                };
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        files.push(p);
                    }
                }
            }
        }
        files.push(root.join("crates/roles/src/prompt.rs"));
        let forbidden = [
            "forge.token",
            "admin.token",
            "forge_install",
            "extraHeader",
            "/tokens/",
            "Authorization: token",
        ];
        for p in files {
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            for needle in forbidden {
                assert!(
                    !text.contains(needle),
                    "{} names {needle:?}: a skill or prompt must not name a forge address or credential path",
                    p.display()
                );
            }
        }
    }

    #[tokio::test]
    async fn the_code_owner_must_administer_each_repository() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut f = forge(dir.path());
        // The forge's generic answer for a collaborator is write: not enough for a code owner.
        f.code_owner = Some("codeowner".into());
        let out = checks(&sys, &f, &world().http()).await;
        let c = by_name(&out, "forge code owner one");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("not admin"), "{c:?}");
        // The account that owns the repositories is its own code owner.
        f.code_owner = Some("fleet".into());
        let out = checks(&sys, &f, &world().http()).await;
        assert_eq!(by_name(&out, "forge code owner one").level, Level::Ok);
    }

    #[tokio::test]
    async fn the_hub_fails_a_token_the_forge_records_with_more_than_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let rows = "lander\u{1f}a\u{1f}read:user,write:repository,write:issue\u{1f}aaaaaaaa\n\
                    builder-a\u{1f}b\u{1f}read:repository,read:misc\u{1f}bbbbbbbb\n";
        sys.on(move |c| {
            if c.program == "sqlite3" {
                crate::sys::Output::success(rows)
            } else {
                crate::sys::Output::success("")
            }
        });
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token scopes");
        assert_eq!(c.level, Level::Fail);
        assert!(
            c.detail.contains("builder-a") && c.detail.contains("read:misc"),
            "{c:?}"
        );
        // The probes alone saw nothing wrong: only the record shows a scope no request can.
        assert_eq!(by_name(&out, "forge token builder-a").level, Level::Ok);
    }

    #[tokio::test]
    async fn the_hub_fails_when_it_cannot_establish_the_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        sys.on(|_| crate::sys::Output::failure(127, "sqlite3: not found"));
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token scopes");
        assert_eq!(c.level, Level::Fail, "{c:?}");
    }

    #[tokio::test]
    async fn after_cutover_a_turn_that_can_still_fetch_or_reach_the_port_fails_the_host() {
        for turn in [
            "credential unreadable\ntoken invalid\nfetch ok\nport FAIL\nroute ok\n",
            "credential unreadable\ntoken invalid\nfetch FAIL\nport ok\nroute ok\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let f = client(dir.path(), "confined");
            let sys = host(dir.path(), ALL_OK, turn);
            let c = contexts(&sys, &f).await;
            let seat = by_name(&c, "forge seat context");
            assert_eq!(seat.level, Level::Fail, "{turn}: {seat:?}");
            assert!(
                seat.detail.contains("can fetch") || seat.detail.contains("port"),
                "{seat:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_credential_file_that_exists_but_holds_no_acceptable_token_is_not_called_unreadable()
    {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "interim");
        let sys = host(
            dir.path(),
            "credential readable\ntoken invalid\nfetch ok\nport FAIL\nroute ok\n",
            ALL_OK,
        );
        let c = contexts(&sys, &f).await;
        let b = by_name(&c, "forge bridge context");
        assert_eq!(b.level, Level::Fail);
        assert!(b.detail.contains("holds no acceptable token"), "{b:?}");
        assert!(
            !b.detail.contains("cannot read its credential file"),
            "{b:?}"
        );
        // And a confined turn that can open the file fails, valid token or not.
        let f = client(dir.path(), "confined");
        let sys = host(
            dir.path(),
            ALL_OK,
            "credential readable\ntoken invalid\nfetch FAIL\nport FAIL\nroute FAIL\n",
        );
        let c = contexts(&sys, &f).await;
        assert_eq!(by_name(&c, "forge seat context").level, Level::Fail);
    }

    #[tokio::test]
    async fn a_doctor_run_by_another_user_than_the_credentials_owner_is_not_the_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "interim");
        let sys = host(dir.path(), ALL_OK, ALL_OK);
        // The same files, a different caller (a privileged doctor reads what the bridge may not).
        sys.on(|c| {
            if c.line() == "id -u" {
                crate::sys::Output::success("0\n")
            } else {
                crate::sys::Output::success(ALL_OK)
            }
        });
        let c = contexts(&sys, &f).await;
        let id = by_name(&c, "forge bridge context identity");
        assert_eq!(id.level, Level::Fail);
        assert!(id.detail.contains("doctor runs as uid 0"), "{id:?}");
    }

    /// The forge's address and credential are the provider's, never a skill's or a prompt's:
    /// no credential path, no install key, no API path, no product host.
    #[test]
    fn no_skill_or_prompt_names_the_forge_by_address() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut stack = vec![root.join("skill"), root.join("crates/bridge/src")];
        let mut seen_any = false;
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let (Some(name), Ok(text)) = (
                    p.file_name().and_then(|n| n.to_str()),
                    std::fs::read_to_string(&p),
                ) else {
                    continue;
                };
                let is_prompt = name.contains("prompt") || p.starts_with(root.join("skill"));
                if !is_prompt {
                    continue;
                }
                seen_any = true;
                for needle in [
                    "/api/v1",
                    "forgejo",
                    "gitea",
                    ".ts.net/forge",
                    "forge.token",
                    "forge_install",
                ] {
                    assert!(
                        !text.to_lowercase().contains(needle),
                        "{} names {needle:?}",
                        p.display()
                    );
                }
            }
        }
        assert!(seen_any, "the guard found no skill or prompt to check");
    }

    #[tokio::test]
    async fn after_cutover_a_turn_that_reaches_the_forge_but_cannot_log_in_has_a_route_and_fails() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "confined");
        // No credential, no fetch, no authenticated read: but the address answers.
        let sys = host(
            dir.path(),
            ALL_OK,
            "credential unreadable\ntoken invalid\nfetch FAIL\nport FAIL\nroute ok\n",
        );
        let c = contexts(&sys, &f).await;
        let seat = by_name(&c, "forge seat context");
        assert_eq!(seat.level, Level::Fail, "{seat:?}");
        assert!(
            seat.detail.contains("reach the forge's address"),
            "{seat:?}"
        );
    }

    #[tokio::test]
    async fn after_cutover_a_route_that_cannot_be_tested_is_not_a_route_that_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let f = client(dir.path(), "confined");
        // A turn that has no credential and cannot fetch, with a forge address of a kind the
        // probe cannot test and nothing else connecting: unknown, not "no route".
        let sys = host(
            dir.path(),
            ALL_OK,
            "credential unreadable\ntoken invalid\nfetch FAIL\nport FAIL\nroute UNKNOWN\n",
        );
        let c = contexts(&sys, &f).await;
        let seat = by_name(&c, "forge seat context");
        assert_eq!(seat.level, Level::Fail, "{seat:?}");
        assert!(seat.detail.contains("cannot test"), "{seat:?}");
        // The same on a bridge: its route is not shown to be missing, and it is named so.
        let f = client(dir.path(), "interim");
        let sys = host(
            dir.path(),
            "credential readable\ntoken ok\nfetch FAIL\nport FAIL\nroute UNKNOWN\n",
            ALL_OK,
        );
        let c = contexts(&sys, &f).await;
        let b = by_name(&c, "forge bridge context");
        assert_eq!(b.level, Level::Fail, "{b:?}");
        assert!(b.detail.contains("cannot be tested"), "{b:?}");
    }

    #[tokio::test]
    async fn a_token_with_no_attestation_is_not_established_whatever_the_probes_show() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        std::fs::remove_file(dir.path().join("tokens/bridge-a.attest")).unwrap();
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token bridge-a");
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("not established"), "{c:?}");
        // An attestation of another token is no better.
        attest_for(
            &sys,
            &dir.path().join("tokens/bridge-a"),
            "not-this-token",
            "bridge-a",
            ForgeRole::Bridge,
        );
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token bridge-a");
        assert!(c.detail.contains("another token"), "{c:?}");
    }

    #[tokio::test]
    async fn doctor_fails_when_the_newest_dump_is_older_than_two_hours() {
        use sha2::{Digest as _, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut f = forge(dir.path());
        f.backup = Some(hgl_ai_config::ForgeBackup {
            mirror_url: format!("{}/mirrors/{{repo}}.git", dir.path().display()),
            public_url: None,
            off_host_dir: dir.path().join("second-host").display().to_string(),
            dump_dir: Some(dir.path().join("backup").display().to_string()),
            hub_store_dir: None,
            max_dump_age_secs: 7200,
        });
        let dump_bytes = b"forge-dump-archive";
        let sha = hex::encode(Sha256::digest(dump_bytes));
        sys.write(
            &dir.path().join("backup/forge-dump-20261203T100000Z.tar.gz"),
            dump_bytes,
            0o644,
        )
        .unwrap();
        sys.write(
            &dir.path()
                .join("second-host/forge-dump-20261203T100000Z.tar.gz"),
            dump_bytes,
            0o644,
        )
        .unwrap();
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let latest = crate::forge::backup::LatestDump {
            stamp: "20261203T100000Z".into(),
            unix_secs: t0.timestamp(),
            forge_dump: "forge-dump-20261203T100000Z.tar.gz".into(),
            forge_dump_sha256: sha,
            hub_store: None,
            hub_store_sha256: None,
            off_host_dir: dir.path().join("second-host").display().to_string(),
        };
        sys.write(
            &dir.path().join("second-host/latest.json"),
            serde_json::to_vec(&latest).unwrap().as_slice(),
            0o600,
        )
        .unwrap();

        let fresh = checks_at(
            &sys,
            &f,
            &world().http(),
            t0 + chrono::Duration::minutes(90),
        )
        .await;
        assert_eq!(by_name(&fresh, "forge backup").level, Level::Ok);

        let stale = checks_at(
            &sys,
            &f,
            &world().http(),
            t0 + chrono::Duration::minutes(121),
        )
        .await;
        let c = by_name(&stale, "forge backup");
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("121m old"), "{c:?}");
    }
}
