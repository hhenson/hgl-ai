//! Seat configuration and review publisher placement.

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context as _, bail};
use hgl_ai_config::{Binding, Config, CostClass, SeatConfig};
use hgl_ai_proto::{Family, Role, Runtime, Seat, Tier};

use super::{Ctx, EXIT_OK, client::relabel::guard_config_edit};

mod review;

const APPLY_SEAT_CHANGE: &str = "Running bridges reload seat edits automatically. Changes to the bridge role or other configuration may require `hgl-ai bridge handover`.";

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Add a seat to this host's configuration.
    Add(AddArgs),
    /// List the seats with their resolved models.
    List,
    /// Register an existing reviewer on a bridge in this review verifier's configuration.
    RegisterReview {
        name: Seat,
        #[arg(long)]
        host: String,
    },
    /// Remove a seat.
    Remove { name: Seat },
}

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("choice").required(true).args(["tier", "model"]))]
struct AddArgs {
    name: Seat,
    /// controller, architect, triage, implementor or reviewer.
    #[arg(long)]
    role: Role,
    /// claude, codex, agy or kimi.
    #[arg(long)]
    runtime: Runtime,
    /// Named profile for this seat.
    #[arg(long)]
    profile: Option<String>,
    /// frontier, balanced or fast; the model comes from `[models.<family>]`.
    /// Deprecated: pin `--model` instead (removed with `--role` in hgl-ai#1071).
    #[arg(long)]
    tier: Option<Tier>,
    /// claude, gpt or gemini (default: the runtime's own).
    #[arg(long, requires = "tier")]
    family: Option<Family>,
    /// Pin one model slug instead of a tier.
    #[arg(long, value_name = "SLUG")]
    model: Option<String>,
    /// Reasoning effort (the thinking level): low, medium, high, xhigh or max.
    #[arg(long, value_name = "E")]
    effort: Option<String>,
    /// What the seat's model costs the fleet: scarce or plentiful
    /// (design/components/seats.md).
    #[arg(long)]
    cost: Option<CostClass>,
    /// What is known about the seat, one line (repeatable), e.g. `careful`
    /// (design/components/seats.md).
    #[arg(long, value_name = "Q")]
    quality: Vec<String>,
    /// A binding to move to after a quota refusal, in order (repeatable):
    /// RUNTIME:FAMILY:TIER, optionally :EFFORT.
    #[arg(long, value_name = "RUNTIME:FAMILY:TIER", value_parser = fallback)]
    fallback: Vec<Binding>,
    /// A controller the bridge serves, a headless turn per batch of notes (OWN-7);
    /// without it a controller is interactive (`agent start`, `note wait`).
    #[arg(long)]
    headless: bool,
    /// Also register this reviewer in a trusted verifier's config (repeat for each verifier).
    #[arg(long, value_name = "FILE")]
    review_config: Vec<PathBuf>,
}

fn fallback(s: &str) -> Result<Binding, String> {
    let p: Vec<&str> = s.split(':').collect();
    if !(3..=4).contains(&p.len()) {
        return Err("expected RUNTIME:FAMILY:TIER or RUNTIME:FAMILY:TIER:EFFORT".into());
    }
    Ok(Binding {
        profile: None,
        runtime: p[0].parse().map_err(|e| format!("{e}"))?,
        family: Some(p[1].parse().map_err(|e| format!("{e}"))?),
        tier: Some(p[2].parse().map_err(|e| format!("{e}"))?),
        model: None,
        effort: p.get(3).map(|e| e.to_string()),
    })
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    run_with_seat_check(ctx, args, hgl_ai_bus::privilege::check_seats)
}

fn run_with_seat_check(
    ctx: &Ctx,
    args: Args,
    check_seats: impl FnOnce(&Config) -> hgl_ai_bus::Result<()>,
) -> anyhow::Result<i32> {
    let path = ctx.config_path()?;
    match args.cmd {
        Cmd::Add(a) => {
            if !a.review_config.is_empty() && a.role != Role::Reviewer {
                bail!("--review-config requires --role reviewer");
            }
            let seat = SeatConfig {
                name: a.name.clone(),
                role: a.role,
                binding: Binding {
                    profile: a.profile,
                    runtime: a.runtime,
                    family: a.family,
                    tier: a.tier,
                    model: a.model,
                    effort: a.effort,
                },
                cost: a.cost,
                qualities: a.quality,
                fallback: a.fallback,
                memcap_gb: None,
                headless: a.headless,
            };
            let _relabel = guard_config_edit(&path)?;
            let edit = review::lock_config(&path)?;
            let mut cfg = ctx.load_config()?;
            match cfg.seat(a.name.as_str()) {
                Some(existing) if !a.review_config.is_empty() && *existing == seat => {}
                Some(_) => bail!("seat {} exists; remove it first", a.name),
                None => {
                    cfg.seats.push(seat);
                    check_seats(&cfg)?;
                    cfg.validate()?;
                    let seat = cfg.seat(a.name.as_str()).expect("added");
                    if let Some(why) = seat
                        .binding
                        .profile
                        .as_deref()
                        .and_then(|name| hgl_ai_usage::auth::login_refusal(&cfg, name))
                    {
                        bail!("seat {}: {why}", a.name);
                    }
                    cfg.save(&path)
                        .with_context(|| format!("seat {}", a.name))?;
                    println!("added {}. {APPLY_SEAT_CHANGE}", describe(&cfg, seat));
                }
            }
            drop(edit);
            for verifier in &a.review_config {
                review::register(verifier, &cfg.host, &a.name).with_context(|| {
                    format!(
                        "seat {} is configured locally; registration in {} failed. Retry the same seat add command after correcting the verifier",
                        a.name, verifier.display()
                    )
                })?;
            }
            if a.role == Role::Reviewer && a.review_config.is_empty() {
                println!(
                    "For other review verifiers, run `hgl-ai --config FILE seat register-review {} --host {}` for each profile that needs this bridge placement.",
                    a.name, cfg.host
                );
            }
        }
        Cmd::List => {
            let cfg = ctx.load_config()?;
            if ctx.json {
                let v: Vec<serde_json::Value> = cfg.seats.iter().map(|s| json(&cfg, s)).collect();
                println!("{}", serde_json::Value::Array(v));
            } else {
                for s in &cfg.seats {
                    println!("{}", describe(&cfg, s));
                }
                if cfg.seats.is_empty() {
                    eprintln!("no seats; add one with `hgl-ai seat add`");
                }
            }
        }
        Cmd::Remove { name } => {
            let _relabel = guard_config_edit(&path)?;
            let _edit = review::lock_config(&path)?;
            let mut cfg = ctx.load_config()?;
            let before = cfg.seats.len();
            cfg.seats.retain(|s| s.name != name);
            if cfg.seats.len() == before {
                bail!("no seat {name}");
            }
            cfg.save(&path)?;
            println!("removed seat {name}. {APPLY_SEAT_CHANGE}");
        }
        Cmd::RegisterReview { name, host } => review::register(&path, &host, &name)?,
    }
    Ok(EXIT_OK)
}

fn binding(cfg: &Config, b: &Binding) -> String {
    match cfg.resolve(b) {
        Ok(r) => {
            let effort = r.effort.map(|e| format!(" effort {e}")).unwrap_or_default();
            let runtime = r
                .profile
                .as_ref()
                .map_or_else(|| r.runtime.to_string(), |p| format!("{}@{p}", r.runtime));
            format!("{} {}/{}{effort}", runtime, r.family, r.model)
        }
        Err(e) => format!("{} ({e})", b.runtime),
    }
}

/// `w1 implementor codex gpt/gpt-6.1-sol effort high; cost plentiful; qualities careful; fallback agy claude/claude-opus-5-5`
fn describe(cfg: &Config, s: &SeatConfig) -> String {
    let mut line = format!("{} {} {}", s.name, s.role, binding(cfg, &s.binding));
    if let Some(c) = s.cost {
        let _ = write!(line, "; cost {c}");
    }
    if !s.qualities.is_empty() {
        let _ = write!(line, "; qualities {}", s.qualities.join(", "));
    }
    if !s.fallback.is_empty() {
        let f: Vec<String> = s.fallback.iter().map(|b| binding(cfg, b)).collect();
        line.push_str("; fallback ");
        line.push_str(&f.join(", "));
    }
    line
}

fn json(cfg: &Config, s: &SeatConfig) -> serde_json::Value {
    let one = |b: &Binding| match cfg.resolve(b) {
        Ok(r) => {
            serde_json::json!({ "runtime": r.runtime, "profile": r.profile, "family": r.family, "model": r.model, "effort": r.effort })
        }
        Err(e) => serde_json::json!({ "runtime": b.runtime, "error": e }),
    };
    let mut v = one(&s.binding);
    v["seat"] = s.name.as_str().into();
    v["role"] = s.role.as_str().into();
    v["cost"] = s.cost.map(|c| c.to_string()).into();
    v["qualities"] = s.qualities.as_slice().into();
    v["fallback"] = s.fallback.iter().map(one).collect::<Vec<_>>().into();
    v["memcap_gb"] = s.memcap_gb.unwrap_or(cfg.limits.memcap_gb).into();
    v
}
