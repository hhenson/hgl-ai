//! `hgl-ai state`, `hgl-ai init`, `hgl-ai hosts` (docs/protocol.md §8, §9).

use anyhow::Context as _;
use hgl_ai_bus::{Bus, BusError, MAX_VALUE_BYTES};
use hgl_ai_proto::build::{KV_BUILD, KV_VERDICTS};
use hgl_ai_proto::{
    HostRecord, KV_CAPS, KV_CONSOLE, KV_ENDED, KV_HOSTS, KV_LOCKS, KV_METRICS, KV_PRECHECK,
    KV_PRECHECK_REQUESTS, KV_PRECHECK_RUNS, KV_SCREEN, KV_SLACK, KV_STATE, KV_THREADS, KV_TREES,
    KV_USAGE, STREAM_NOTES, STREAM_OWNER, STREAM_USAGE,
};

use super::note::read_bounded;
use super::{Ctx, EXIT_FAIL, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Print a value; exit status 1 when the key is missing.
    Get { key: String },
    /// Write a value (`-`: standard input); an empty value deletes. Prints the revision.
    Put {
        key: String,
        value: String,
        /// Write only if the key is still at revision N (0: only if absent);
        /// exit status 3 when another writer got there first.
        #[arg(long, value_name = "N")]
        if_revision: Option<u64>,
    },
    /// Append one line (`-`: standard input), retrying against other writers. Prints the revision.
    Append { key: String, line: String },
    /// Delete a key.
    Del { key: String },
}

async fn connect(ctx: &Ctx) -> anyhow::Result<Bus> {
    Ok(Bus::connect(&ctx.load_config()?).await?)
}

fn arg_or_stdin(v: String) -> anyhow::Result<String> {
    if v == "-" {
        read_bounded(std::io::stdin().lock(), "standard input", MAX_VALUE_BYTES)
    } else {
        Ok(v)
    }
}

/// A lost compare-and-set is a gate not satisfied (exit status 3).
fn conflict_is_not_ready(e: BusError) -> anyhow::Error {
    match e {
        BusError::Conflict { .. } => NotReady(e.to_string()).into(),
        other => other.into(),
    }
}

fn print_revision(ctx: &Ctx, key: &str, revision: u64) {
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "key": key, "revision": revision })
        );
    } else if revision == 0 {
        println!("deleted");
    } else {
        println!("revision {revision}");
    }
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Get { key } => {
            let Some(e) = connect(ctx).await?.state_get(&key).await? else {
                return Ok(EXIT_FAIL);
            };
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({ "key": key, "value": e.value, "revision": e.revision })
                );
            } else if e.value.ends_with('\n') {
                print!("{}", e.value);
            } else {
                println!("{}", e.value);
            }
        }
        Cmd::Put {
            key,
            value,
            if_revision,
        } => {
            let value = arg_or_stdin(value)?;
            let bus = connect(ctx).await?;
            let rev = match if_revision {
                Some(n) => bus
                    .state_update(&key, &value, n)
                    .await
                    .map_err(conflict_is_not_ready)?,
                None => bus.state_put(&key, &value).await?,
            };
            print_revision(ctx, &key, rev);
        }
        Cmd::Append { key, line } => {
            let line = arg_or_stdin(line)?;
            let rev = connect(ctx)
                .await?
                .append_line(&key, &line)
                .await
                .map_err(conflict_is_not_ready)?;
            print_revision(ctx, &key, rev);
        }
        Cmd::Del { key } => connect(ctx).await?.state_del(&key).await?,
    }
    Ok(EXIT_OK)
}

fn grant_warning(created: &[&str]) -> Option<String> {
    (!created.is_empty()).then(|| {
        format!(
            "warning: created {}. If the deployed role grants predate these buckets, \
         rerun `hgl-ai server install` on the hub to refresh the grants.",
            created.join(" ")
        )
    })
}

pub async fn init(ctx: &Ctx) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let bus = connect(ctx).await?;
    let who = bus.who().to_string();
    let admin_cred = ctx
        .config_path()?
        .with_file_name("hub-users")
        .join(format!("{}-admin.cred", cfg.host));
    let screen = cfg.screen_controller()?;
    let mut created = Vec::new();
    let provision = bus.provision_reporting(Default::default(), screen.as_ref(), |bucket| {
        created.push(bucket)
    });
    let result: Result<(), BusError> = provision.await;
    if let Some(warning) = grant_warning(&created) {
        eprintln!("{warning}");
    }
    result.with_context(|| {
        if who.ends_with("(admin)") || who == "shared token" {
            "provisioning the hub".to_string()
        } else {
            format!(
                "provisioning the hub as {who}: it takes an admin hub user, \
                 `HGL_AI_HUB_CREDENTIAL={} hgl-ai init`",
                hgl_ai_install::sys::shell_quote(&admin_cred.display().to_string())
            )
        }
    })?;
    if cfg.server.is_some() {
        hgl_ai_install::hub::provision_hosts(&bus, &cfg, &super::server::real_system(ctx)?).await?;
    }
    // What an upgrade must undo too, the same on every provisioning path (hgl-ai#173):
    // the viewer's tree consumers.
    for line in hgl_ai_install::hub::upgrade_cleanup(&cfg)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    {
        eprintln!("{line}");
    }
    let names = [
        hgl_ai_proto::host::ORDERS,
        hgl_ai_proto::host::BUCKET,
        STREAM_NOTES,
        hgl_ai_proto::STREAM_ROUTING,
        STREAM_OWNER,
        STREAM_USAGE,
        KV_STATE,
        KV_HOSTS,
        KV_TREES,
        KV_LOCKS,
        KV_ENDED,
        KV_THREADS,
        KV_METRICS,
        KV_CONSOLE,
        KV_SLACK,
        KV_SCREEN,
        KV_CAPS,
        KV_PRECHECK,
        KV_PRECHECK_REQUESTS,
        KV_PRECHECK_RUNS,
        KV_USAGE,
        KV_BUILD,
        KV_VERDICTS,
        hgl_ai_bus::timers::KV_TIMERS,
    ];
    if ctx.json {
        println!("{}", serde_json::json!({ "provisioned": names }));
    } else {
        println!("provisioned {}", names.join(" "));
    }
    Ok(EXIT_OK)
}

pub async fn hosts(ctx: &Ctx) -> anyhow::Result<i32> {
    for h in connect(ctx).await?.hosts().await? {
        print_host(ctx, &h)?;
    }
    Ok(EXIT_OK)
}

pub(crate) async fn bridge_status(ctx: &Ctx) -> anyhow::Result<i32> {
    let bus = connect(ctx).await?;
    let mut sightings = bus.bridge_sightings().await?;
    let hosts = bus.hosts().await?;
    for host in &hosts {
        // The main-node monitor can outlive its bridge. Older bridge rows
        // lacked an instance but still carried seats or a configured memcap.
        if host.bridge.is_some() || !host.seats.is_empty() || host.memcap_gb > 0 {
            sightings.remove(&host.host);
        }
    }
    for host in hosts {
        if !sightings.contains_key(&host.host) {
            print_host(ctx, &host)?;
        }
    }
    for (host, down_since) in sightings {
        if ctx.json {
            println!(
                "{}",
                serde_json::json!({
                    "host": host, "down_since": down_since, "updated_at": down_since,
                    "seats": [], "memcap_gb": 0, "work_root_free_gb": 0
                })
            );
        } else {
            println!("{host} down since {down_since}");
        }
    }
    Ok(EXIT_OK)
}

fn print_host(ctx: &Ctx, h: &HostRecord) -> anyhow::Result<()> {
    if ctx.json {
        println!("{}", serde_json::to_string(h)?);
    } else {
        println!("{}", host_line(h));
    }
    Ok(())
}

/// `build-1 at STAMP memcap 64G free 812 GB: w3 implementor/codex/gpt-6.1-sol, ...`
fn host_line(h: &HostRecord) -> String {
    let seats: Vec<String> = h
        .seats
        .iter()
        .map(|s| {
            let turn = match &s.turn {
                None => String::new(),
                Some(t) => match &t.task {
                    None => " (in a turn: inbox)".into(),
                    Some(k) if t.review => format!(" (in a turn: {}#{} review)", k.repo, k.issue),
                    Some(k) => format!(" (in a turn: {}#{})", k.repo, k.issue),
                },
            };
            let held = s.held.as_ref().map_or_else(String::new, |x| {
                let id = x.id.map(|i| format!(" #{i}")).unwrap_or_default();
                let why = hgl_ai_proto::redact::single_line(
                    &x.reason,
                    hgl_ai_proto::dispatch_hold::MAX_REASON,
                );
                format!(" (held{id}, {} queued: {why})", x.queued)
            });
            let effort = s
                .effort
                .as_ref()
                .map(|e| format!(" effort {e}"))
                .unwrap_or_default();
            let runtime = s
                .profile
                .as_ref()
                .map_or_else(|| s.runtime.to_string(), |p| format!("{}@{p}", s.runtime));
            format!(
                "{} {}/{}/{}{effort}{turn}{held}",
                s.seat, s.role, runtime, s.model
            )
        })
        .collect();
    let seats = if seats.is_empty() {
        "no seats".to_string()
    } else {
        seats.join(", ")
    };
    let bridge = h.bridge.as_ref().map_or_else(String::new, |b| {
        if b.upgrading {
            let turns = h.seats.iter().filter(|s| s.turn.is_some()).count();
            format!(" bridge {} (upgrading: {turns} turns left)", b.pid)
        } else {
            format!(" bridge {}", b.pid)
        }
    });
    let power = h
        .power
        .paused()
        .map(|p| format!(" {p}"))
        .unwrap_or_default();
    let policy = h.policy.label();
    let policy = if policy.is_empty() {
        String::new()
    } else {
        format!(" {policy}")
    };
    format!(
        "{}{bridge}{policy}{power} at {} memcap {}G free {} GB: {seats}",
        h.host, h.updated_at, h.memcap_gb, h.work_root_free_gb
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Family, Role, Runtime, Seat, SeatRecord};

    #[test]
    fn init_warns_when_granted_buckets_are_created_and_is_quiet_on_repeat() {
        let warning = grant_warning(&[KV_VERDICTS]).unwrap();
        assert!(warning.contains(KV_VERDICTS) && warning.contains("hgl-ai server install"));
        assert_eq!(grant_warning(&[]), None);
    }

    #[test]
    fn host_lines() {
        let h = HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "build-1".into(),
            seats: vec![SeatRecord {
                profile: None,
                seat: Seat::new("w3").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "gpt-6.1-sol".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 64,
            work_root_free_gb: 812,
            min_free_gb: None,
            free_measured: false,
            updated_at: "20261127T083000Z".into(),
            bridge: None,
            accounts_capable: false,
            seat_builds: None,
        };
        assert_eq!(
            host_line(&h),
            "build-1 at 20261127T083000Z memcap 64G free 812 GB: w3 implementor/codex/gpt-6.1-sol"
        );
        let old = serde_json::to_value(&h).unwrap();
        let mut h: HostRecord = serde_json::from_value(old).unwrap();
        assert_eq!(h.seats[0].effort, None);
        h.seats[0].effort = Some("high".into());
        assert!(host_line(&h).ends_with("gpt-6.1-sol effort high"));
        h.seats[0].effort = None;
        h.seats[0].turn = Some(hgl_ai_proto::SeatTurn {
            handoff_seq: None,
            notes_stream: None,
            through: None,
            task: Some(hgl_ai_proto::TaskKey {
                repo: "alpha".into(),
                issue: 7,
            }),
            review: false,
            started_at: "20261127T082900Z".into(),
            runbook: None,
        });
        assert!(host_line(&h).ends_with("gpt-6.1-sol (in a turn: alpha#7)"));
        h.seats[0].held = Some(hgl_ai_proto::SeatHeld {
            id: Some(3),
            reason: "cutover".into(),
            queued: 2,
        });
        assert!(
            host_line(&h).ends_with("(in a turn: alpha#7) (held #3, 2 queued: cutover)"),
            "{}",
            host_line(&h)
        );
        h.seats[0].held = None;
        h.seats.clear();
        assert!(host_line(&h).ends_with(": no seats"));
    }
}
