//! `hgl-ai usage collect|show|label|forget` (docs/protocol.md PROTO-23, PROTO-24).

use hgl_ai_bus::{Bus, UsagePut};
use hgl_ai_proto::Runtime;
use hgl_ai_usage::{Collected, Sources};

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Read this host's configured seat runtimes without a model turn and publish one
    /// record per login.
    Collect {
        /// Only this runtime (repeatable): claude, codex, agy or kimi.
        #[arg(long = "runtime", value_name = "RUNTIME")]
        runtimes: Vec<Runtime>,
        /// Print the records as JSON instead of publishing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Every login's limits across hosts and runtimes, with hours to reset. Records
    /// replaced by a newer login of their host, or not observed for longer than their
    /// shortest window, are left out.
    Show {
        /// Include replaced and not-seen records, with their state.
        #[arg(long)]
        all: bool,
    },
    /// Give an account fingerprint a label; an empty label removes it.
    Label { account: String, label: String },
    /// Delete the usage records of an account fingerprint, whatever its runtime. A host
    /// still signed in to it writes the record again at its next collection.
    Forget { account: String },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Collect { runtimes, dry_run } => collect(ctx, &runtimes, dry_run).await,
        Cmd::Show { all } => show(ctx, all).await,
        Cmd::Forget { account } => {
            let bus = Bus::connect(&ctx.load_config()?).await?;
            let gone = bus.usage_forget(&account).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({ "account": account, "forgotten": gone })
                );
            } else if gone.is_empty() {
                println!("no usage record of {account}");
            } else {
                println!("{account} forgotten: {}", gone.join(", "));
            }
            Ok(if gone.is_empty() { EXIT_FAIL } else { EXIT_OK })
        }
        Cmd::Label { account, label } => {
            let label = Some(label.trim()).filter(|l| !l.is_empty());
            let bus = Bus::connect(&ctx.load_config()?).await?;
            bus.usage_label(&account, label).await?;
            match label {
                Some(l) => println!("{account} labelled {l}"),
                None => println!("{account} unlabelled"),
            }
            Ok(EXIT_OK)
        }
    }
}

async fn collect(ctx: &Ctx, runtimes: &[Runtime], dry_run: bool) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    super::client::require_legacy_mode(&cfg)?;
    let selected: Vec<_> = Runtime::ALL
        .iter()
        .copied()
        .filter(|rt| {
            (cfg.seat_uses_runtime(*rt)
                || (*rt == Runtime::Claude
                    && cfg
                        .screen
                        .as_ref()
                        .is_some_and(|s| s.bindings.iter().any(|b| b.runtime == *rt))))
                && (runtimes.is_empty() || runtimes.contains(rt))
        })
        .collect();
    if selected.is_empty() {
        eprintln!("no configured seat uses the requested runtimes");
        return Ok(EXIT_OK);
    }
    // A runtime that takes login profiles reads its native login only when a seat
    // or screen binding uses it, as the bridge does; each profile is its own login.
    let native: Vec<_> = selected
        .iter()
        .copied()
        .filter(|rt| {
            !hgl_ai_config::login::supported(*rt)
                || cfg
                    .seats
                    .iter()
                    .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback))
                    // The screen runs only its Claude bindings.
                    .chain(
                        cfg.screen
                            .iter()
                            .flat_map(|s| &s.bindings)
                            .filter(|b| b.runtime == Runtime::Claude),
                    )
                    .any(|b| b.runtime == *rt && b.profile.is_none())
        })
        .collect();
    let sources = Sources::from_env().with_kimi(cfg.usage.kimi.clone());
    // An empty runtime list would collect every runtime.
    let mut got = if native.is_empty() {
        Vec::new()
    } else {
        hgl_ai_usage::collect(&sources, &native, &cfg.host).await
    };
    got.extend(collect_logins(&cfg, &sources, &selected).await);
    if dry_run {
        for c in &got {
            match c {
                Collected::Record(r) => println!("{}", serde_json::to_string(r)?),
                Collected::Skipped { runtime, why } => eprintln!("{runtime} skipped: {why}"),
            }
        }
        return Ok(EXIT_OK);
    }
    let bus = Bus::connect(&cfg).await?;
    let labels = bus.usage_labels().await?;
    let mut code = EXIT_OK;
    for c in got {
        let (line, json) = match c {
            Collected::Skipped { runtime, why } => (
                format!("{runtime} skipped: {why}"),
                serde_json::json!({ "runtime": runtime, "outcome": "skipped", "why": why }),
            ),
            Collected::Record(mut r) => {
                r.label = labels.get(&r.account).cloned();
                let key = r.key();
                let put = bus.usage_put(&r).await;
                // This host's other logins of the runtime are no longer current, whether
                // or not this observation was the newest of the login. After the put, as
                // the bridge does: a login of the same second is ordered by its write.
                let replaced = match bus.usage_supersede(&r).await {
                    Ok(keys) => keys,
                    Err(e) => {
                        code = EXIT_FAIL;
                        eprintln!(
                            "{key}: other logins of {} not marked replaced: {e}",
                            r.runtime
                        );
                        Vec::new()
                    }
                };
                let note = if replaced.is_empty() {
                    String::new()
                } else {
                    format!("; replaced {}", replaced.join(", "))
                };
                match put {
                    Ok(UsagePut::Written { revision, .. }) => (
                        format!(
                            "{key}: {} bucket{}, written{note}",
                            r.buckets.len(),
                            if r.buckets.len() == 1 { "" } else { "s" }
                        ),
                        serde_json::json!({ "key": key, "outcome": "written", "revision": revision, "replaced": replaced }),
                    ),
                    Ok(UsagePut::Stale { host, observed_at }) => (
                        format!(
                            "{key}: the hub holds a newer observation ({observed_at} from {host}){note}"
                        ),
                        serde_json::json!({ "key": key, "outcome": "stale", "host": host, "observed_at": observed_at, "replaced": replaced }),
                    ),
                    Err(e) => {
                        code = EXIT_FAIL;
                        (
                            format!("{key}: not written: {e}"),
                            serde_json::json!({ "key": key, "outcome": "failed", "why": e.to_string() }),
                        )
                    }
                }
            }
        };
        if ctx.json {
            println!("{json}");
        } else {
            println!("{line}");
        }
    }
    Ok(code)
}

/// One record per login profile a seat names (hgl-ai#2453), each its own account row.
async fn collect_logins(
    cfg: &hgl_ai_config::Config,
    sources: &Sources,
    selected: &[Runtime],
) -> Vec<Collected> {
    let mut got = Vec::new();
    for name in hgl_ai_config::login::used(cfg) {
        let runtime = cfg.profile[name].runtime;
        if !selected.contains(&runtime) {
            continue;
        }
        let observed = match hgl_ai_config::login::checked_dir(cfg, name) {
            Ok((runtime, dir)) => {
                hgl_ai_usage::collect_runtime(&sources.login(runtime, &dir), runtime, &cfg.host)
                    .await
            }
            Err(why) => Err(why.to_string()),
        };
        got.push(match observed {
            Ok(mut record) => {
                record.profile = Some(name.to_string());
                Collected::Record(Box::new(record))
            }
            Err(why) => Collected::Skipped {
                runtime,
                why: format!("profile {name}: {why}"),
            },
        });
    }
    got
}

async fn show(ctx: &Ctx, all: bool) -> anyhow::Result<i32> {
    let mut records = Bus::connect(&ctx.load_config()?).await?.usage().await?;
    let now = chrono::Utc::now();
    let total = records.len();
    if !all {
        records.retain(|r| hgl_ai_usage::stale(r, now).is_none());
    }
    if !ctx.json {
        if total == 0 {
            println!("no usage records; run `hgl-ai usage collect`");
        } else if records.is_empty() {
            println!(
                "every usage record is replaced or not seen; `hgl-ai usage show --all` lists them"
            );
        } else {
            print!("{}", hgl_ai_usage::table(&records, now));
        }
        return Ok(EXIT_OK);
    }
    for r in &records {
        let mut v = serde_json::to_value(r)?;
        if let Some(state) = hgl_ai_usage::stale(r, now) {
            v["state"] = serde_json::json!(state.word());
        }
        if let Some(bs) = v["buckets"].as_array_mut() {
            for (b, rb) in bs.iter_mut().zip(&r.buckets) {
                b["hours_to_reset"] =
                    serde_json::json!(hgl_ai_usage::hours_to(rb.resets_at.as_deref(), now));
            }
        }
        println!("{v}");
    }
    Ok(EXIT_OK)
}
