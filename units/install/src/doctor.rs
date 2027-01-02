//! v2 Check, Level, line and any_fail moved to the kit. Unit-specific
//! checks come from health.v1, never from another unit's private state.
use crate::{
    client::{Host, Limits, Policy, Role, Settings, build_home, digest, mac, single_user},
    components::{self, Local, Units},
    hub, plan,
    refusal::{Found, Root, above, look},
    requests,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Alive, Answer, Check, Draft, Hub, HubError, UtcClock,
    hub::nats::NatsHub,
    testing::{layout::Layout, schema::Schemas},
};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path, sync::Arc, time::Duration};

/// The landing policy is the reviewed one, and only `root` can change it or put another in
/// its place.
pub fn landing(p: &Policy, home: &Path, root: &Root) -> Result<()> {
    let at = p.path.display();
    ensure!(
        p.path.is_absolute(),
        "unsafe landing path {at}: it is not absolute"
    );
    ensure!(
        !p.path.starts_with("/etc/hgl-ai"),
        "unsafe landing path {at}: it is in v2's folder"
    );
    ensure!(
        !p.path.starts_with(home),
        "unsafe landing path {at}: it is in the home of this login"
    );
    let real = p.path.canonicalize();
    let real = real.with_context(|| format!("unsafe landing path {at}"))?;
    ensure!(
        real == p.path,
        "unsafe landing path {at}: its real path is {}",
        real.display()
    );
    let m = look(&p.path)?;
    let found = Found::new(&m).file().owner(root.uid).closed();
    let found = found.one_link().at_most(1 << 20);
    found.accept("unprotected landing policy", &p.path)?;
    let what = "unprotected folder of the landing policy";
    above(&p.path, &root.top, root.uid, what)?;
    let text = fs::read_to_string(&p.path);
    let text = text.with_context(|| format!("cannot read the landing policy {at}"))?;
    let has = digest(text.as_bytes());
    ensure!(
        has == p.sha256,
        "unreviewed landing policy {at}: its SHA-256 is {has}, not {}",
        p.sha256
    );
    let root = if cfg!(target_os = "macos") {
        home.to_owned()
    } else {
        home.join(".local/share/hgl-v3")
    }
    .join("contracts");
    ensure!(
        fs::read(root.join(POLICY_SCHEMA))?
            == include_bytes!("../../../contracts/lander/file.lander.landing.v1.schema.json"),
        "the staged contracts hold another landing contract than this installer"
    );
    policy(&text, &root)
}

/// The services that read the landing policy, in the order in which they start. None of them
/// runs while it changes. The forge adaptor comes last: what it writes by a new line, or
/// settles without a write, cannot be taken back if the others do not start.
pub const POLICY_READERS: [&str; 3] = ["lander", "coordinator", "forge"];

/// The setting of `reader` that names the landing policy.
pub fn policy_key(reader: &str) -> &'static str {
    match reader {
        "forge" => "landing_settings",
        _ => "landing",
    }
}

const POLICY_SCHEMA: &str = "lander/file.lander.landing.v1.schema.json";

/// The one contract that the landing policy is checked against. A tree of
/// contracts that was staged before keeps its own copy.
pub fn policy_schema(host: &Host) -> Result<()> {
    let path = host.base.join("contracts").join(POLICY_SCHEMA);
    let dir = path.parent().unwrap();
    if !dir.try_exists()? {
        host.managed.mkdir(dir)?;
    }
    if !path.try_exists()? {
        let text = include_str!("../../../contracts/lander/file.lander.landing.v1.schema.json");
        host.managed.write(&path, text, None)?;
    }
    Ok(())
}

/// The policy text against the pinned schema under `root`, after the checks
/// JSON cannot make.
fn policy(text: &str, root: &Path) -> Result<()> {
    let table: toml::Table = toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid policy"))?;
    revoked_cutoffs(&table)?;
    tier_paths(&table)?;
    let mut schemas = Schemas::new(&[root.to_owned()]);
    ensure!(
        schemas
            .validate(&root.join(POLICY_SCHEMA), &serde_json::to_value(table)?)
            .is_empty(),
        "invalid landing policy"
    );
    Ok(())
}

/// The same check with the contract that this installer carries, for a file
/// that is not installed yet.
pub fn reviewed_policy(text: &str) -> Result<toml::Table> {
    let table: toml::Table =
        toml::from_str(text).map_err(|_| anyhow::anyhow!("the landing file is not valid TOML"))?;
    revoked_cutoffs(&table)?;
    tier_paths(&table)?;
    ensure!(
        crate::reader::accepts("file.lander.landing.v1", &serde_json::to_value(&table)?),
        "the landing file does not match its contract"
    );
    Ok(table)
}

/// Each present `landing.revoked[].through_seq` is a TOML integer from 1 to
/// i64::MAX (hgl-ai#2957, #2645 comment 105542). The schema sees JSON, where
/// 48210.0 is an integer and 9007199254740993.0 has already been rounded, so
/// the type is checked here on the value as written. An omitted list or
/// cutoff stays omitted; the schema checks the rows themselves.
fn revoked_cutoffs(table: &toml::Table) -> Result<()> {
    let rows = table
        .get("landing")
        .and_then(|l| l.get("revoked"))
        .and_then(toml::Value::as_array);
    for row in rows.into_iter().flatten() {
        if let Some(seq) = row.get("through_seq") {
            ensure!(
                matches!(seq, toml::Value::Integer(n) if *n >= 1),
                "invalid landing policy: through_seq must be an integer from 1"
            );
        }
    }
    Ok(())
}

/// The reader check of `github.gate.<repo>` (hgl-ai#5202): each tier path can be the path
/// of a file in Git, or the beginning of one where the key takes a prefix. The readers stop
/// on another one, so it is refused before it is installed. The schema checks the shapes.
fn tier_paths(table: &toml::Table) -> Result<()> {
    let gates = table
        .get("github")
        .and_then(|g| g.get("gate"))
        .and_then(toml::Value::as_table);
    for (repo, gate) in gates.into_iter().flatten() {
        let rows = |key: &str| {
            key.split('.')
                .try_fold(gate, |at, part| at.get(part))
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
        };
        let check = |key: &str, value: Option<&toml::Value>, prefix: bool| {
            let Some(path) = value.and_then(toml::Value::as_str) else {
                return Ok(());
            };
            let kind = if prefix { "prefix" } else { "whole path" };
            ensure!(
                clean_path(path.strip_suffix('/').filter(|_| prefix).unwrap_or(path)),
                "invalid landing policy: {key} of {repo} has {path:?}, a {kind} that matches no file"
            );
            Ok(())
        };
        for (key, prefix) in [
            ("tier3_paths", true),
            ("tier3_new_exceptions", false),
            ("tier3_raises.sensitive", true),
            ("tier3_raises.baseline", false),
        ] {
            for path in rows(key) {
                check(key, Some(path), prefix)?;
            }
        }
        for row in rows("tier3_raises.origins") {
            for name in ["path", "origin"] {
                check(
                    &format!("tier3_raises.origins.{name}"),
                    row.get(name),
                    false,
                )?;
            }
        }
        for key in ["tier_paths.tier_two_floor", "tier_paths.docs_or_tests"] {
            for row in rows(key) {
                match row.get("kind").and_then(toml::Value::as_str) {
                    Some("exact") => check(key, row.get("value"), false)?,
                    Some("prefix") => check(key, row.get("value"), true)?,
                    // The others are compared with one name, not with a path.
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// As the lander and the forge adaptor take a path of Git.
fn clean_path(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn shared_policy(host: &Host, s: &Settings) -> Result<()> {
    let policy = s.landing.as_ref().context("missing policy")?;
    landing(policy, &host.home, &host.root)?;
    let staged = |role: &&str| s.program.contains_key(*role);
    // One does not judge without the other. The adaptor can be staged alone.
    let judges = ["lander", "coordinator"];
    if judges.iter().any(staged) {
        for role in judges {
            ensure!(staged(&role), "{role} is not staged");
        }
    }
    readers_agree(host, s, policy)
}

/// Doctor's row of the archive of manifests.
pub(crate) fn manifests_row(found: Result<()>) -> Check {
    match found {
        Ok(()) => Check::ok("deploy manifests", "archive matches reviewed digests"),
        Err(e) => Check::fail(
            "deploy manifests",
            format!("{e:#}"),
            "stage the reviewed manifests, see step 4 of the install guide",
        ),
    }
}

/// Doctor's row of the landing policy, where a reader of it is staged.
pub fn policy_row(host: &Host, s: &Settings) -> Option<Check> {
    let staged = |role: &&str| s.program.contains_key(*role);
    if !POLICY_READERS.iter().any(staged) {
        return None;
    }
    Some(match shared_policy(host, s) {
        Ok(()) => Check::ok("landing", "protected policy matches reviewed digest"),
        Err(e) => Check::fail(
            "landing",
            format!("missing, unsupported or divergent policy readers: {e:#}"),
            "stage a reader that differs again with replace = true. For a missing or changed \
             policy the owner installs a fresh protected v3 policy",
        ),
    })
}

/// Each staged reader has the path of `policy`. The error names the one that has not.
pub fn readers_agree(host: &Host, s: &Settings, policy: &Policy) -> Result<()> {
    for role in POLICY_READERS {
        if !s.program.contains_key(role) {
            continue;
        }
        let file = host.base.join(format!("services/{role}.toml"));
        let agrees = || -> Result<()> {
            let text = host.managed.read(&file)?;
            reader_policy(&text.context("missing service file")?, role, policy)
        };
        agrees().with_context(|| role.to_owned())?;
    }
    Ok(())
}

/// The settings of the forge adaptor that is staged here.
pub fn adaptor(host: &Host) -> Result<toml::Table> {
    let file = host.managed.read(&host.base.join("services/forge.toml"))?;
    let mut file: toml::Table = toml::from_str(&file.context("missing service file")?)
        .map_err(|_| anyhow::anyhow!("invalid service file"))?;
    match file.remove("forge") {
        Some(toml::Value::Table(cfg)) => Ok(cfg),
        _ => anyhow::bail!("invalid service file"),
    }
}

/// `main_branch` of the adaptor's settings, or its default.
pub fn main_branch(cfg: &toml::Table) -> &str {
    let name = cfg.get("main_branch").and_then(|v| v.as_str());
    name.filter(|name| !name.is_empty()).unwrap_or("main")
}

/// Whether the forge adaptor's user may merge into main of a repository that it
/// watches: the rule there has no merge whitelist, or names it (#3689).
fn main_rules(sys: &dyn System, host: &Host, limits: &Limits) -> Vec<Check> {
    let read = || -> Result<(toml::Table, String)> {
        let cfg = adaptor(host)?;
        let path = cfg.get("token_file").and_then(|v| v.as_str());
        let path = path.context("no token_file")?;
        let path = match path.strip_prefix("~/") {
            Some(rest) => host.home.join(rest),
            None => path.into(),
        };
        let token = crate::client::secret(&host.home, &path)?;
        Ok((cfg, token))
    };
    match read() {
        Ok((cfg, token)) => {
            let limits = crate::limits::Limits::of_doctor(limits.command_seconds);
            merge_rows(sys, &cfg, &token, limits)
        }
        Err(e) => vec![unknown_rule("main rule", &e)],
    }
}

fn unknown_rule(name: &str, e: &anyhow::Error) -> Check {
    Check::warn(
        name,
        format!("whether the forge adaptor may merge is not known: {e:#}"),
        "check the forge and the adaptor's token, then run doctor again",
    )
}

fn merge_rows(
    sys: &dyn System,
    cfg: &toml::Table,
    token: &str,
    limits: crate::limits::Limits,
) -> Vec<Check> {
    let word = |key: &str| cfg.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    let main = main_branch(cfg);
    let repositories = cfg.get("repositories").and_then(|v| v.as_array());
    let mut out = vec![];
    for repo in repositories
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
    {
        let repo = format!("{}/{repo}", word("owner"));
        let name = format!("{main} rule {repo}");
        let may = crate::access::may_merge(sys, word("api_base"), token, &repo, main, limits);
        out.push(match may {
            Ok(Some(false)) => Check::ok(name, "the forge adaptor's user may not merge"),
            Ok(Some(true)) => Check::fail(
                name,
                "the forge adaptor's user may merge: no merge whitelist, or one that names it",
                "switch the merge whitelist on, without the adaptor's user",
            ),
            Ok(None) => Check::fail(
                name,
                "not protected on the forge",
                "protect it, with a push and a merge whitelist",
            ),
            Err(e) => unknown_rule(&name, &e),
        });
    }
    out
}

fn reader_policy(text: &str, role: &str, policy: &Policy) -> Result<()> {
    // The parser's own error quotes the file.
    let cfg: toml::Table =
        toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid service file"))?;
    ensure!(
        cfg.get(role)
            .and_then(|u| u.get(policy_key(role)))
            .and_then(|p| p.as_str())
            == policy.path.to_str(),
        "divergent policy"
    );
    Ok(())
}

fn summary(unit: &str, value: &Value) -> Result<Vec<Check>> {
    ensure!(crate::reader::accepts("health.v1", value), "invalid health");
    let version = value["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("version")?;
    ensure!(
        value.get("unit").is_none_or(|u| u == unit),
        "foreign health"
    );
    let mut checks = vec![Check::ok(unit, format!("version {version}"))];
    for row in value["checks"].as_array().context("checks")? {
        let mut row = row.clone();
        if row.get("detail").is_none() {
            row.as_object_mut()
                .context("invalid check")?
                .insert("detail".into(), "".into());
        }
        let mut check: Check = serde_json::from_value(row)?;
        ensure!(!check.name.is_empty(), "unnamed check");
        check.name = format!("{unit} {}", check.name);
        checks.push(check);
    }
    Ok(checks)
}

/// A service did not report its health in time.
#[derive(Debug)]
struct Silent(u64);
impl std::fmt::Display for Silent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no health report within {} s", self.0)
    }
}
impl std::error::Error for Silent {}

/// The request waits on the hub until the service takes it.
pub(crate) async fn service_within(
    hub: &dyn Hub,
    unit: &str,
    host: Option<&str>,
    wait: Duration,
) -> Result<Vec<Check>> {
    let mut draft = Draft::new(format!("req.{unit}.health"), serde_json::json!({}));
    if let Some(h) = host {
        draft = draft.host(h);
    }
    let Answer::Reply(m) = hub.request(draft, hub.clock().now() + wait).await? else {
        return Err(Silent(wait.as_secs()).into());
    };
    check_sender(&m.env.sender, unit, host)?;
    ensure!(m.body["state"] == "done" && m.env.v == 1, "health refused");
    summary(unit, &m.body["value"])
}

fn check_sender(sender: &str, unit: &str, host: Option<&str>) -> Result<()> {
    let principal = host.map_or_else(|| unit.to_owned(), |h| format!("{unit}.{h}"));
    ensure!(sender == principal, "unexpected health sender");
    Ok(())
}

/// The hub of this host, once it is known to be the one that was set up.
struct Connected {
    layout: Layout,
    hosts: Vec<String>,
    keys: hub::Keys,
    /// As its administrator, and as its operator.
    js: async_nats::jetstream::Context,
    operator: NatsHub,
}

async fn connected(host: &Host, s: &Settings) -> Result<Connected> {
    let layout = hub::contracts()?;
    let (keys, hosts, expected) = host.audit(s)?;
    let (name, js) = keys.admin(&s.endpoint).await?;
    ensure!(name == expected, "hub generation drift");
    let operator = keys
        .users
        .iter()
        .find(|k| k.identity == layout.operator)
        .context("missing operator")?;
    let operator = NatsHub::connect_with(&s.endpoint, operator, Arc::new(UtcClock)).await?;
    Ok(Connected {
        layout,
        hosts,
        keys,
        js,
        operator,
    })
}

/// The hub of this host, as its operator.
pub(crate) async fn operator(host: &Host, s: &Settings) -> Result<NatsHub> {
    Ok(connected(host, s).await?.operator)
}

async fn hub_checks(
    host: &Host,
    s: &Settings,
    before: &Units,
    connection: Connected,
) -> Result<Vec<Check>> {
    let Connected {
        layout,
        hosts,
        keys,
        js,
        operator: client,
    } = connection;
    let req = js.get_stream("REQ").await?;
    // A disconnected process can leave a pull behind until its expiry.
    let local = components::watch(before, |unit| components::read(host, &[unit]));
    let mut checks = components::records(&js, s, &local).await?;
    let reply = js.get_stream("REPLY").await?.cached_info().clone();
    checks.push(Check::ok(
        "hub replies",
        format!(
            "kept {} s (reply_age_seconds of the hub's profile), {} MiB now",
            reply.config.max_age.as_secs(),
            reply.state.bytes >> 20
        ),
    ));
    // What runs under a login of its own is not staged here, and answers all the same.
    let mut asked = s.clone();
    retain_registered_exemptions(&mut asked, &keys);
    for app in components::apart(host) {
        asked.program.entry(app.into()).or_default();
    }
    checks.extend(service_checks(&req, &client, &layout, &hosts, &asked, local).await?);
    Ok(checks)
}

fn retain_registered_exemptions(settings: &mut Settings, keys: &hub::Keys) {
    settings
        .intermittent_hosts
        .retain(|host, pinned| keys.host_registration(host).as_ref() == Some(pinned));
}

/// Gate a remote health ask on the worker's own heartbeat. The hub timestamps
/// the write, so the worker's clock does not affect the result.
async fn remote_worker(
    client: &dyn Hub,
    unit: &str,
    host: &str,
    reader: &str,
    intermittent: bool,
) -> Option<Check> {
    let malformed = || {
        Check::fail(
            reader,
            "malformed remote worker heartbeat, health skipped",
            "check the worker service on its host",
        )
    };
    let Ok(key) = Alive::name(unit, host) else {
        return Some(malformed());
    };
    let beat = match client.doc_get(&key).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return Some(Check::fail(
                reader,
                "missing remote worker heartbeat, health skipped",
                "check the worker service on its host",
            ));
        }
        // NatsHub uses Invalid for both JSON decode errors and other broker errors.
        Err(HubError::Invalid(why))
            if why
                .strip_prefix(&key)
                .is_some_and(|why| why.starts_with(" at ") && why.contains(" is not JSON: ")) =>
        {
            return Some(malformed());
        }
        Err(_) => {
            return Some(Check::fail(
                reader,
                "cannot read remote worker heartbeat from the hub, health skipped",
                "verify hub access and run doctor again",
            ));
        }
    };
    let lifetime = (|| {
        if !crate::reader::accepts("alive.v1", &beat.value)
            || beat.value["unit"] != unit
            || beat.value["host"] != host
        {
            return None;
        }
        let beats = match beat.value.get("silent_after") {
            Some(value) => value.as_u64()?,
            None => 3,
        };
        let seconds = beat.value["every_s"].as_u64()?.checked_mul(beats)?;
        (seconds > 0).then(|| Duration::from_secs(seconds))
    })();
    let Some(lifetime) = lifetime else {
        return Some(malformed());
    };
    let age = (client.clock().now() - beat.created).to_std();
    match age {
        Ok(age) if age <= lifetime => None,
        Ok(_) if intermittent => Some(Check::warn(
            reader,
            "remote worker away: heartbeat expired, health skipped",
            "check again when the host is back",
        )),
        Ok(_) => Some(Check::fail(
            reader,
            "remote worker heartbeat expired, health skipped",
            "check the worker service on its host",
        )),
        Err(_) => Some(Check::fail(
            reader,
            "remote worker heartbeat is dated in the future, health skipped",
            "check the hub clock",
        )),
    }
}

pub(crate) async fn service_checks(
    req: &async_nats::jetstream::stream::Stream,
    client: &dyn Hub,
    layout: &hgl_ai_kit::testing::layout::Layout,
    hosts: &[String],
    s: &Settings,
    local: impl Fn(&str) -> Local,
) -> Result<Vec<Check>> {
    let switching = plan::per_host_workers(layout);
    let mut checks = vec![];
    let mut blocked = vec![];
    let workers = requests::WORKERS
        .into_iter()
        .filter(|worker| switching || s.program.contains_key(*worker))
        .collect::<Vec<_>>();
    let rows = if workers.is_empty() {
        vec![]
    } else {
        requests::readers(req).await?
    };
    // A worker makes its readers at its first start, so before that nothing
    // is missing. Its component row says that it is stopped.
    let mut fresh = vec![];
    for worker in workers {
        if !switching && requests::unread(&rows, worker) && local(worker) == Local::Stopped {
            checks.push(Check::ok(
                format!("{worker} REQ"),
                "no reader yet, the worker makes it at its first start",
            ));
            fresh.push(worker);
            continue;
        }
        let result = requests::diagnose(&rows, worker, hosts, switching).unwrap_or_else(|_| {
            vec![Check::fail(
                format!("{worker} REQ"),
                "unexpected readers",
                "inspect consumer ownership and filters",
            )]
        });
        if hgl_ai_kit::way::any_fail(&result) {
            blocked.push(worker);
        }
        checks.extend(result);
    }
    // During cutover neither worker may receive new asks until the whole
    // reader set is ready. Independent singleton services can start in order.
    if switching && !blocked.is_empty() {
        blocked = requests::WORKERS.to_vec();
    }
    checks.push(Check::warn(
        "hub reads",
        "shared reads remain broad (#2479)",
        "keep service credentials private",
    ));
    for u in layout
        .units
        .iter()
        .filter(|u| u.identity.is_some() && s.program.contains_key(&u.unit))
    {
        if fresh.contains(&u.unit.as_str()) {
            continue;
        }
        if blocked.contains(&u.unit.as_str()) {
            checks.push(Check::fail(
                &u.unit,
                "health skipped during reader reconciliation",
                "check REQ first",
            ));
            continue;
        }
        for target in hosts.iter().take(if u.per_host { hosts.len() } else { 1 }) {
            // A durable survives its worker. A health ask is persistent work,
            // so require a waiting pull on the actual route immediately before it.
            if requests::WORKERS.contains(&u.unit.as_str()) {
                let mut reader = hgl_ai_kit::hub::nats::request_consumer(&u.unit);
                if u.per_host {
                    reader.push('~');
                    reader.push_str(target);
                }
                if u.per_host && target != &s.host {
                    if let Some(check) = remote_worker(
                        client,
                        &u.unit,
                        target,
                        &reader,
                        s.intermittent_hosts.contains_key(target),
                    )
                    .await
                    {
                        checks.push(check);
                        continue;
                    }
                } else if local(&u.unit) != Local::Running {
                    checks.push(Check::fail(
                        reader,
                        "worker inactive or manager unavailable, health skipped",
                        "verify the local worker service",
                    ));
                    continue;
                }
                let info = req.consumer_info(&reader).await?;
                if info.num_waiting == 0 {
                    checks.push(Check::fail(
                        reader,
                        "no waiting worker, health skipped",
                        "start the worker after reader reconciliation",
                    ));
                    continue;
                }
            } else if u.per_host && target != &s.host {
                // An ask to one that is stopped would wait in REQ. Its pull on its own
                // route shows that it runs, for as long as the hub keeps the pull.
                if !requests::waits(req, &u.unit, target).await? {
                    checks.push(Check::warn(
                        format!("{target} {}", u.unit),
                        "not seen waiting for requests on the hub, health skipped",
                        "check the service on its host",
                    ));
                    continue;
                }
            } else {
                match local(&u.unit) {
                    Local::Running => {}
                    // Its component row says so. An ask would wait in REQ for
                    // its next start.
                    Local::Stopped => continue,
                    Local::Failed => {
                        checks.push(Check::fail(
                            &u.unit,
                            "not running: it failed, health skipped",
                            "read the service's log, then start it again",
                        ));
                        continue;
                    }
                    Local::Unsure => {
                        checks.push(Check::fail(
                            &u.unit,
                            "state unknown or changed during the check, health skipped",
                            "check the service, then run doctor again",
                        ));
                        continue;
                    }
                }
            }
            let at = u.per_host.then_some(target.as_str());
            let wait = Duration::from_secs(s.limits.health_seconds.into());
            let mut result = match service_within(client, &u.unit, at, wait).await {
                Ok(mut checks) => {
                    components::evidence(&u.unit, &mut checks);
                    checks
                }
                Err(e) if crate::offline(&e) => return Err(e),
                Err(e) => vec![match e.downcast_ref::<Silent>() {
                    Some(silent) => Check::fail(
                        &u.unit,
                        format!("{silent} (limits.health_seconds)"),
                        "read the service's log",
                    ),
                    None => unavailable(&u.unit),
                }],
            };
            if u.per_host {
                for check in &mut result {
                    check.name = format!("{target} {}", check.name);
                }
            }
            checks.append(&mut result);
        }
    }
    Ok(checks)
}

fn check_help(value: &Value, mut expected: BTreeMap<String, String>) -> bool {
    crate::reader::success("cmd.cli.help.v1", value)
        && value
            .get("conflicts")
            .is_none_or(|c| c.as_array().is_some_and(Vec::is_empty))
        && value["groups"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                let (Some(group), Some(unit)) = (row["group"].as_str(), row["unit"].as_str())
                else {
                    return false;
                };
                expected.remove(group).as_deref() == Some(unit)
            }) && expected.is_empty()
        })
}

// CLI and cap currently have no health command. Exercise their supported
// interfaces and identify the limited probe separately from health.v1.
fn tool_check(system: &dyn System, host: &Host, s: &Settings, unit: &str, cmd: &Cmd) -> Check {
    let time = s.limits.cap_time();
    let (name, args) = if unit == "cap" {
        (
            "cap",
            &[
                "cap", "2G", "--time", &time, "--", "/bin/sh", "-c", "exit 0",
            ][..],
        )
    } else {
        ("cli", &["--json", "help"][..])
    };
    let passed = system
        .run(&cmd.clone().args(args.iter().copied()))
        .is_ok_and(|o| {
            o.ok()
                && !o.stdout_invalid
                && (name == "cap"
                    || serde_json::from_str::<Value>(&o.stdout).is_ok_and(|v| {
                        s.command_groups(host)
                            .is_ok_and(|expected| check_help(&v, expected))
                    }))
        });
    if passed {
        Check::warn(
            name,
            "command probe passed, health report unavailable",
            "use the unit health report when supported",
        )
    } else {
        Check::fail(
            name,
            "command probe failed",
            "verify the program and command tree",
        )
    }
}

pub(crate) fn command_summary(unit: &str, output: &crate::sys::Output) -> Result<Vec<Check>> {
    let mut result = summary(unit, &serde_json::from_str(&output.stdout)?)?;
    if !output.ok() && !hgl_ai_kit::way::any_fail(&result) {
        result.push(Check::fail(
            unit,
            "health command failed",
            "check command exit status",
        ));
    }
    Ok(result)
}

pub(crate) fn unavailable(unit: &str) -> Check {
    Check::fail(
        unit,
        "health unavailable or invalid",
        "verify the installed unit and its grants",
    )
}

pub async fn run(host: &Host) -> Result<(Vec<Check>, bool)> {
    let mut unreachable = false;
    let mut checks = mac::held(host);
    let mut s = match host.checked() {
        // A first stage that was cut off has left no settings.
        Err(e) => {
            checks.extend(mac::refused_queues(host, None));
            if checks.is_empty() {
                return Err(e);
            }
            let name = "install settings";
            checks.push(Check::fail(name, format!("{e:#}"), "stage the host"));
            return Ok((checks, false));
        }
        Ok(s) => s,
    };
    checks.extend(mac::refused_queues(host, Some(&s)));
    let connection = if host.role == Role::Hub {
        let connection = connected(host, &s).await;
        if let Ok(connection) = &connection {
            match s.limits.connected(&connection.operator, &s.host).await {
                Ok(limits) => s.limits = limits,
                Err(error) => checks.push(Check::fail(
                    "install rules",
                    format!("{error}. Using staged limits"),
                    "verify access and the install.client figures for this host",
                )),
            }
        }
        Some(connection)
    } else {
        None
    };
    let system = host.system_with(s.limits);
    let disk = system.run(
        &Cmd::new("df")
            .args(["-Pk", &host.home.display().to_string()])
            .bounded_output(8192),
    )?;
    checks.push(match parse_df(&disk.stdout) {
        Some(n) if disk.ok() && n > 0 => Check::ok("disk", format!("{n} GB available")),
        _ => Check::fail("disk", "missing or exhausted", "check free space"),
    });
    if let Some(connection) = connection {
        checks.extend(crate::store::checks(&system, host, &s.limits));
        let apart = components::apart(host);
        let units = components::read(host, &components::known(&apart));
        checks.extend(components::rows(&s, &units, &apart));
        checks.extend(
            apart
                .iter()
                .map(|app| crate::console::closed(&system, app, &s.user)),
        );
        let js = connection.as_ref().ok().map(|connection| &connection.js);
        checks.extend(crate::sweep::checks(host, js).await);
        if let Some(command) = s.staged_command(host, crate::release::NAME) {
            checks.push(crate::release::command(&system, &apart, &command));
        }
        let result = match connection {
            Ok(connection) => hub_checks(host, &s, &units, connection).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(mut c) => checks.append(&mut c),
            Err(e) => {
                unreachable = crate::offline(&e);
                checks.push(Check::fail(
                    "hub",
                    "hub unavailable or unreadable during service checks",
                    "verify hub access and run doctor again",
                ));
            }
        }
    } else {
        if host.role == Role::Build {
            checks.extend(build_home::rows(&system, host, &s));
        }
        if matches!(host.role, Role::Build | Role::Seat) {
            checks.extend(mac::rows(&system, host, &s));
        }
        if host.role == Role::Seat {
            checks.extend(mac::seat_rows(&system, host, &s));
        }
        if host.role == Role::Single {
            let workers = requests::WORKERS;
            if workers.iter().any(|app| s.program.contains_key(*app)) {
                checks.extend(build_home::rows(&system, host, &s));
            }
            checks.extend(single_user::rows(&system, host, &s));
        }
        checks.push(Check::warn(
            "services",
            "operator key stays on the hub",
            "run service health there",
        ));
    }
    if let Ok(limits) = fs::read_to_string("/proc/self/limits")
        && let Some((soft, hard)) = parse_nofile_limits(&limits)
        && soft < hard
    {
        checks.push(Check::warn(
            "file descriptors",
            format!("soft {soft}, hard {hard}"),
            "check service limits",
        ));
    }
    checks.extend(policy_row(host, &s));
    if s.program.contains_key("deploy")
        || s.program.contains_key("deploy-agent")
        || host.has_archive(&s)
    {
        checks.push(manifests_row(host.check_manifests(&s)));
    }
    checks.extend(crate::isolation::worker_checks(host, &s));
    checks.extend(crate::tools::checks(&system, host, &s));
    if s.program.contains_key("forge") {
        checks.extend(main_rules(&system, host, &s.limits));
        checks.extend(crate::worker::checks(&system, host, &s));
    }
    if host.role != Role::Hub {
        checks.extend(crate::worker::staged_checks(&system, host, &s));
    }
    if s.program.contains_key("bridge") {
        checks.extend(crate::isolation::checks(host, &s));
    }
    for unit in s.program.keys() {
        let cmd = match host.command(&s, unit) {
            Ok(cmd) => cmd,
            Err(e) => {
                let why = format!("missing or unsafe program: {e:#}");
                checks.push(Check::fail(unit, why, "verify staging"));
                continue;
            }
        };
        if matches!(unit.as_str(), "hgl-ai" | "cap") {
            checks.push(tool_check(&system, host, &s, unit, &cmd));
            continue;
        }
        if unit.contains('.')
            || matches!(unit.as_str(), "cli" | "install")
            || hub::APPLICATIONS.contains(&unit.as_str())
        {
            continue;
        }
        let result = system
            .run(&cmd.args(["health", "--json"]))
            .ok()
            .filter(|o| matches!(o.code, Some(0 | 1)) && !o.stdout_invalid)
            .and_then(|o| command_summary(unit, &o).ok());
        checks.extend(result.unwrap_or_else(|| vec![unavailable(unit)]));
    }
    checks.extend(limits(host.role, &s.limits, &host.expired.borrow()));
    Ok((checks, unreachable))
}

/// The figures in force that act here, and the commands of this run that one ended. The
/// two of the hub's store are in its own row.
fn limits(role: Role, limits: &Limits, expired: &[String]) -> Vec<Check> {
    let shown = |name: &str, figure: u32, what: &str| Check::ok(name, format!("{figure} {what}"));
    let mut out = vec![
        shown(
            "adaptor limit",
            limits.adaptor_seconds,
            "s (limits.adaptor_seconds)",
        ),
        if expired.is_empty() {
            shown(
                "command limit",
                limits.command_seconds,
                "s (limits.command_seconds)",
            )
        } else {
            Check::fail(
                "command limit",
                expired.join(", "),
                "see why it hangs, or stage a higher figure",
            )
        },
        shown(
            "usage age limit",
            limits.usage_age_seconds,
            "s (limits.usage_age_seconds)",
        ),
        shown(
            "program limit",
            limits.program_mib,
            "MiB (limits.program_mib)",
        ),
    ];
    if role == Role::Hub {
        out.push(shown(
            "health limit",
            limits.health_seconds,
            "s (limits.health_seconds)",
        ));
        out.push(shown(
            "start health limit",
            limits.start_health_seconds,
            "s (limits.start_health_seconds)",
        ));
        out.push(Check::ok("pair limits", limits.pair.shown()));
    }
    out
}
pub(super) fn parse_df(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let f: Vec<&str> = line.split_whitespace().collect();
    let cap = f.iter().position(|w| w.ends_with('%'))?;
    let kb: u64 = f.get(cap.checked_sub(1)?)?.parse().ok()?;
    Some(kb.saturating_mul(1024) / 1_000_000_000)
}

/// The soft and hard `RLIMIT_NOFILE` in `/proc/<pid>/limits`; `unlimited` is forever.
pub(super) fn parse_nofile_limits(text: &str) -> Option<(u64, u64)> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("Max open files"))?;
    let mut fields = line.split_whitespace();
    let value = |f: Option<&str>| match f? {
        "unlimited" => Some(u64::MAX),
        v => v.parse().ok(),
    };
    // "Max open files <soft> <hard> files".
    let _ = (fields.next(), fields.next(), fields.next());
    Some((value(fields.next())?, value(fields.next())?))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_landing_policy_that_root_does_not_protect_is_refused_by_name() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, top, uid) = place();
        let (home, etc) = (top.join("home"), top.join("etc"));
        for dir in [&home, &etc] {
            fs::create_dir(dir).unwrap();
            chmod(dir, 0o755);
        }
        let path = etc.join("landing.toml");
        file(&path, "", 0o644);
        let mut root = crate::root_of(&home);
        assert_eq!(root.top, top);
        let refused = |path: &Path, root: &Root| {
            let sha256 = digest(b"x");
            let path = path.to_owned();
            why(landing(&Policy { path, sha256 }, &home, root))
        };
        let at = path.display();
        // All is as it must be but for its text.
        assert_eq!(
            refused(&path, &root),
            format!(
                "unreviewed landing policy {at}: its SHA-256 is {}, not {}",
                digest(b""),
                digest(b"x")
            )
        );
        let link = etc.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        for (path, wrong) in [
            (Path::new("landing.toml"), "it is not absolute".to_owned()),
            (Path::new("/etc/hgl-ai/x"), "it is in v2's folder".into()),
            (&home.join("x"), "it is in the home of this login".into()),
            (&link, format!("its real path is {at}")),
        ] {
            assert_eq!(
                refused(path, &root),
                format!("unsafe landing path {}: {wrong}", path.display())
            );
        }
        let gone = refused(&etc.join("none"), &root);
        assert!(
            gone.contains("etc/none: ") && gone.contains("os error 2"),
            "{gone}"
        );

        chmod(&path, 0o666);
        assert_eq!(
            refused(&path, &root),
            format!("unprotected landing policy {at}: its mode 0666 lets others write it")
        );
        chmod(&path, 0o644);
        for dir in [&etc, &top] {
            chmod(dir, 0o775);
            assert_eq!(
                refused(&path, &root),
                format!(
                    "unprotected folder of the landing policy {}: its mode 0775 lets others \
                     write it",
                    dir.display()
                )
            );
            chmod(dir, 0o755);
        }
        // Whoever is root is a value, and no test build leaves the check out.
        root.uid = uid + 1;
        assert_eq!(
            refused(&path, &root),
            format!(
                "unprotected landing policy {at}: UID {uid} owns it, not {}",
                uid + 1
            )
        );
    }

    #[test]
    fn help_requires_exact_groups_and_owners_but_conflicts_can_be_absent() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../contracts/cli/cmd.cli.help.v1.examples/ok/help.json"
        ))
        .unwrap();
        let expected = [
            ("thread", "owner"),
            ("deploy", "deploy"),
            ("restart", "deploy"),
            ("release", "release"),
        ]
        .map(|(g, u)| (g.to_owned(), u.to_owned()))
        .into();
        let mut help = example["result"].clone();
        let valid = |v: &Value| check_help(v, BTreeMap::clone(&expected));
        assert!(valid(&help));
        help["conflicts"] = serde_json::json!([]);
        assert!(valid(&help));
        help["conflicts"] = serde_json::json!([{"group":"thread","units":["owner","other"]}]);
        assert!(!valid(&help));
        for row in [
            serde_json::json!({"group":"thread","unit":"other"}),
            serde_json::json!({"group":"thread"}),
            help["groups"][1].clone(),
        ] {
            let mut bad = example["result"].clone();
            bad["groups"][0] = row;
            assert!(!valid(&bad));
        }
        assert!(!valid(&serde_json::json!({"groups":[]})));
    }
    #[tokio::test]
    async fn a_service_that_stays_silent_is_named_with_the_limit_in_force() {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.unit("rules", "rules", false);
        hub.unit("operator", "operator", false);
        hub.only("req.rules.health", &["operator"]);
        let client = hub.connect("operator");
        let ask = service_within(&client, "rules", None, Duration::from_secs(7));
        let pass = async {
            // The question was polled first, so its wait has begun.
            let now = hgl_ai_kit::Clock::now(&clock);
            clock.advance(now + Duration::from_secs(8) - now);
        };
        let (answer, ()) = tokio::join!(ask, pass);
        let why = answer.unwrap_err();
        assert_eq!(why.to_string(), "no health report within 7 s");
        assert!(why.is::<Silent>());
    }
    #[tokio::test]
    async fn build_only_worker_expires_and_returns_by_its_own_heartbeat() -> Result<()> {
        use hgl_ai_kit::{Clock, Level, clock::utc_stamp, hub::memory::MemoryHub};

        let (hub, clock) = MemoryHub::scripted();
        let host = "build-only";
        hub.unit("operator", "operator", false);
        let operator = hub.connect("operator");

        for unit in requests::WORKERS {
            hub.unit(unit, unit, true);
            let worker = hub.connect(&format!("{unit}.{host}"));
            let key = Alive::name(unit, host).map_err(anyhow::Error::msg)?;
            let reader = format!("req_{unit}~{host}");
            let check = |intermittent| remote_worker(&operator, unit, host, &reader, intermittent);
            assert_eq!(check(true).await.unwrap().level, Level::Fail);

            let at = utc_stamp(clock.now());
            let mut heartbeat = serde_json::json!({
                "unit": unit, "host": host, "version": "test", "id": "worker",
                "started_at": at, "at": at, "every_s": 10, "silent_after": 2
            });
            let revision = worker.doc_create(&key, heartbeat.clone()).await?;
            let written = clock.now();
            clock.set(written + Duration::from_secs(20));
            assert!(check(true).await.is_none());
            clock.set(written + Duration::from_secs(21));
            let away = check(true).await.unwrap();
            assert_eq!(away.level, Level::Warn);
            assert!(away.detail.contains("away"));
            assert_eq!(check(false).await.unwrap().level, Level::Fail);

            heartbeat["at"] = utc_stamp(clock.now()).into();
            let revision = worker.doc_update(&key, heartbeat.clone(), revision).await?;
            assert!(check(true).await.is_none());
            heartbeat["host"] = "other".into();
            worker.doc_update(&key, heartbeat, revision).await?;
            assert_eq!(check(true).await.unwrap().level, Level::Fail);
        }
        hub.reads("operator", &[]);
        let unreadable = remote_worker(&operator, "builder", host, "req_builder~build-only", true)
            .await
            .unwrap();
        assert_eq!(unreadable.level, Level::Fail);
        assert!(unreadable.detail.contains("cannot read"));
        Ok(())
    }

    #[test]
    fn intermittent_exemption_only_applies_to_the_staged_registration() -> Result<()> {
        use hgl_ai_kit::hub::cred::Credential;

        let mut keys = hub::Keys {
            admin: Credential::generate("admin")?,
            users: vec![Credential::generate("bridge.build-only")?],
            apart: vec![],
        };
        let mut staged = Settings::default();
        staged.intermittent_hosts.insert(
            "build-only".into(),
            keys.host_registration("build-only").unwrap(),
        );

        let mut active = staged.clone();
        retain_registered_exemptions(&mut active, &keys);
        assert_eq!(active.intermittent_hosts, staged.intermittent_hosts);

        keys.users.clear();
        retain_registered_exemptions(&mut active, &keys);
        assert!(active.intermittent_hosts.is_empty());

        keys.users.push(Credential::generate("bridge.build-only")?);
        retain_registered_exemptions(&mut staged, &keys);
        assert!(staged.intermittent_hosts.is_empty());
        Ok(())
    }

    #[test]
    fn doctor_shows_the_limits_in_force_and_what_one_ended() {
        let own = Limits {
            command_seconds: 90,
            health_seconds: 30,
            start_health_seconds: 120,
            ..Limits::default()
        };
        let lines = |role, expired: &[String]| -> Vec<String> {
            let rows = limits(role, &own, expired);
            rows.iter().map(Check::line).collect()
        };
        let hub = lines(Role::Hub, &[]);
        assert!(hub.contains(&"ok   command limit: 90 s (limits.command_seconds)".into()));
        assert!(hub.contains(&"ok   health limit: 30 s (limits.health_seconds)".into()));
        let start = "ok   start health limit: 120 s (limits.start_health_seconds)";
        assert!(hub.contains(&start.into()));
        assert!(hub.contains(&"ok   program limit: 512 MiB (limits.program_mib)".into()));
        let seat = lines(Role::Seat, &["df ran out of time after 90 s".into()]);
        assert!(!seat.iter().any(|l| l.contains("health limit")));
        let ended = "FAIL command limit: df ran out of time after 90 s; fix: ";
        assert!(seat.iter().any(|l| l.starts_with(ended)), "{seat:?}");
    }
    #[test]
    fn health_requires_expected_sender_and_successful_exit() {
        assert!(check_sender("bridge.one", "bridge", Some("one")).is_ok());
        assert!(check_sender("bridge.two", "bridge", Some("one")).is_err());
        assert!(check_sender("builder.one", "builder", None).is_err());
        let mut out = crate::sys::Output::success(r#"{"version":"test","checks":[]}"#);
        assert!(!hgl_ai_kit::way::any_fail(
            &command_summary("cli", &out).unwrap()
        ));
        out.code = Some(1);
        assert!(hgl_ai_kit::way::any_fail(
            &command_summary("cli", &out).unwrap()
        ));
    }
    #[test]
    fn a_main_rule_that_lets_the_adaptor_merge_is_reported() {
        struct Forge;
        impl System for Forge {
            fn run(&self, cmd: &Cmd) -> std::io::Result<crate::sys::Output> {
                let crate::sys::Input::Secret(text) = &cmd.input else {
                    panic!("no request")
                };
                let text = std::str::from_utf8(text).unwrap();
                let repo = text.split("http://f/api/v1/repos/o/").nth(1).unwrap();
                let (repo, rest) = repo.split_once('/').unwrap();
                assert!(rest.starts_with("branches/trunk\""));
                let (protected, may, status) = match repo {
                    "listed" => (true, false, 200),
                    "open" => (true, true, 200),
                    "bare" => (false, true, 200),
                    _ => (true, false, 500),
                };
                let body = serde_json::json!({"protected": protected, "user_can_merge": may});
                Ok(crate::sys::Output::success(format!("{body}\n{status}")))
            }
        }
        let cfg = toml::from_str(
            "api_base='http://f/api/v1'\nowner='o'\nmain_branch='trunk'\n\
             repositories=['listed','open','bare','down']",
        )
        .unwrap();
        let rows = merge_rows(&Forge, &cfg, "tok9", Default::default());
        use hgl_ai_kit::Level;
        let levels: Vec<_> = rows.iter().map(|c| c.level).collect();
        assert_eq!(levels, [Level::Ok, Level::Fail, Level::Fail, Level::Warn]);
        assert_eq!(rows[1].name, "trunk rule o/open");
        assert!(
            rows[1]
                .detail
                .contains("no merge whitelist, or one that names it")
        );
    }
    #[test]
    fn only_the_effective_reader_setting_counts() {
        let pin = Policy {
            path: "/policy/a".into(),
            sha256: "digest".into(),
        };
        let cfg = "[lander]\nlanding='/policy/a'\n[coordinator]\nlanding='/policy/b'\n";
        assert!(reader_policy(cfg, "lander", &pin).is_ok());
        assert!(reader_policy(cfg, "coordinator", &pin).is_err());
        assert!(reader_policy("[install.landing]\npath='/policy/a'", "lander", &pin).is_err());
        // The forge adaptor has another word for it.
        for (cfg, agrees) in [
            ("landing_settings='/policy/a'", true),
            ("landing_settings='/policy/b'", false),
            ("landing='/policy/a'", false),
            ("", false),
        ] {
            let read = reader_policy(&format!("[forge]\n{cfg}\n"), "forge", &pin);
            assert_eq!(read.is_ok(), agrees, "{cfg}");
        }
    }
    const POLICY: &str =
        "[github.gate.hgl-ai]\nreview_receipt = true\n[landing]\noverriders = [\"operator\"]\n";
    const ROWS: &str = "[[landing.revoked]]\nidentity = \"bridge.host-a\"\nthrough_seq = 48210\n";

    fn contracts() -> &'static Path {
        Path::new("../../contracts")
    }

    fn cutoff(seq: &str) -> String {
        format!("{POLICY}[[landing.revoked]]\nidentity = \"bridge.host-b\"\nthrough_seq = {seq}\n")
    }

    #[test]
    fn revoked_cutoffs_are_exact_positive_toml_integers() {
        let ok = |text: &str| policy(text, contracts());
        ok(POLICY).unwrap();
        ok(&format!(
            "{POLICY}{ROWS}[[landing.revoked]]\nidentity = \"bridge.host-b\"\n"
        ))
        .unwrap();
        ok(&format!("{POLICY}revoked = []\n")).unwrap();
        for seq in ["1", "9007199254740993", "9223372036854775807", "0x1"] {
            ok(&cutoff(seq)).unwrap_or_else(|e| panic!("{seq}: {e}"));
        }
        for seq in [
            "0",
            "-1",
            "-9223372036854775808",
            "9223372036854775808",
            "18446744073709551616",
            "\"48210\"",
            "true",
            "48210.0",
            "4.821e4",
            "9007199254740993.0",
            "1.0",
            "inf",
            "nan",
            "[48210]",
            "{ seq = 48210 }",
        ] {
            assert!(ok(&cutoff(seq)).is_err(), "{seq}");
            // A bad cutoff after a valid row refuses the whole file.
            let after = cutoff(seq).replacen(
                "[[landing.revoked]]",
                &format!("{ROWS}[[landing.revoked]]"),
                1,
            );
            assert!(ok(&after).is_err(), "after a valid row: {seq}");
        }
        let inline = format!(
            "{POLICY}revoked = [{{ identity = \"bridge.host-a\", through_seq = 48210 }}, {{ identity = \"bridge.host-b\", through_seq = 48210.0 }}]\n"
        );
        assert!(ok(&inline).is_err());
        ok(&inline.replace("48210.0", "48211")).unwrap();
    }

    #[test]
    fn tier_paths_that_match_no_file_are_refused_by_name() {
        // `@` is the value. The bool says whether the key takes a prefix.
        let raises = |sensitive: &str, baseline: &str, origins: &str| {
            format!(
                "tier3_raises = {{ sensitive = [{sensitive}], baseline = [{baseline}], origins = [{origins}] }}"
            )
        };
        let list = |key: &str, kind: &str| {
            let row = format!("{{ kind = \"{kind}\", value = @ }}");
            let (floor, docs) = match key {
                "tier_two_floor" => (row, String::new()),
                _ => (String::new(), row),
            };
            format!("tier_paths = {{ tier_two_floor = [{floor}], docs_or_tests = [{docs}] }}")
        };
        let good = "\"a/b\"";
        let fields = [
            ("tier3_paths", true, "tier3_paths = [\"a/\", @]".into()),
            (
                "tier3_new_exceptions",
                false,
                "tier3_new_exceptions = [\"a/b\", @]".into(),
            ),
            ("tier3_raises.sensitive", true, raises("@", good, "")),
            ("tier3_raises.baseline", false, raises(good, "@", "")),
            (
                "tier3_raises.origins.path",
                false,
                raises("", "", "{ path = @, origin = \"a/b\" }"),
            ),
            (
                "tier3_raises.origins.origin",
                false,
                raises("", "", "{ path = \"a/b\", origin = @ }"),
            ),
            (
                "tier_paths.tier_two_floor",
                false,
                list("tier_two_floor", "exact"),
            ),
            (
                "tier_paths.tier_two_floor",
                true,
                list("tier_two_floor", "prefix"),
            ),
            (
                "tier_paths.docs_or_tests",
                false,
                list("docs_or_tests", "exact"),
            ),
            (
                "tier_paths.docs_or_tests",
                true,
                list("docs_or_tests", "prefix"),
            ),
        ];
        for (key, prefix, field) in fields {
            let text = |value: &str| {
                let field = field.replace('@', &toml::Value::from(value).to_string());
                POLICY.replacen("[landing]", &format!("{field}\n[landing]"), 1)
            };
            for value in ["Cargo.toml", ".github/CODEOWNERS", "a/..b/c d", "a/b."] {
                policy(&text(value), contracts()).unwrap_or_else(|e| panic!("{key} {value}: {e}"));
                reviewed_policy(&text(value)).unwrap_or_else(|e| panic!("{key} {value}: {e}"));
            }
            assert_eq!(policy(&text("a/b/"), contracts()).is_ok(), prefix, "{key}");
            for value in [
                "", "/", "/a", "a//b", "a//", ".", "./a", "a/./b", "..", "a/../b", "a/..", "a\\b",
                "a\nb", "a\u{7f}",
            ] {
                let refusals = [
                    policy(&text(value), contracts()).unwrap_err(),
                    reviewed_policy(&text(value)).unwrap_err(),
                ];
                for e in refusals {
                    let e = e.to_string();
                    assert!(
                        e.contains(&format!("{key} of hgl-ai has {value:?}")),
                        "{key} {value:?}: {e}"
                    );
                }
            }
        }
    }

    #[test]
    fn policy_examples_read_as_toml() {
        let contracts =
            hgl_ai_kit::testing::player::Contracts::open(&[contracts().into()]).unwrap();
        let (good, bad) = contracts.examples("file.lander.landing.v1").unwrap();
        assert!(!good.is_empty() && !bad.is_empty());
        for example in good {
            let text = toml::to_string(&example.value).unwrap();
            policy(&text, self::contracts()).unwrap_or_else(|e| panic!("{:?}: {e}", example.file));
        }
        for example in bad {
            // TOML has no null and no integer above i64::MAX: such a file never parses.
            if let Ok(text) = toml::to_string(&example.value) {
                assert!(
                    policy(&text, self::contracts()).is_err(),
                    "{:?}",
                    example.file
                );
            }
        }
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
}
