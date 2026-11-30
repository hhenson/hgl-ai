//! `hgl-ai builder`: the builder service of this host (and of the remotes it drives as a
//! proxy), the fleet's builders, and draining or retiring one (docs/build.md).

use std::sync::Arc;

use hgl_ai_build::service::{self, Settings, gate_key};
use hgl_ai_bus::Bus;
use hgl_ai_gh::exec::GhLaunch;
use tokio::sync::watch;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Take `build` jobs until SIGTERM or SIGINT (the user service runs this).
    Run {
        #[arg(long, hide = true)]
        require_seatbelt: bool,
    },
    /// The fleet's builders and their health.
    List,
    /// Take no new jobs on builder LABEL; running ones finish.
    Drain { label: String },
    /// Drain builder LABEL and drop it from the list until `resume`.
    Retire { label: String },
    /// Take jobs again.
    Resume { label: String },
}

/// GitHub's word on whether a pull request is merged or closed, which alone lets a builder
/// purge its verdict keys (BUILD-15). `None` (keys go by age only) where `gh` cannot read
/// GitHub here. Not asked while `HGL_STATE/hold` holds: it can wait.
async fn pr_ended(
    cfg: &hgl_ai_config::Config,
    bus: Arc<Bus>,
) -> Option<hgl_ai_build::store::PrEnded> {
    let s = match hgl_ai_gh::Settings::from_config(cfg) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!("GitHub settings ({e}): verdict keys go by age only");
            return None;
        }
    };
    let gh = match super::gh::gh_client(cfg, GhLaunch::Unattended).await {
        Ok(g) => Arc::new(g),
        Err(e) => {
            tracing::warn!("`gh` cannot read GitHub here ({e}): verdict keys go by age only");
            return None;
        }
    };
    Some(Arc::new(move |repo: String, pr: u64| {
        let (s, gh, bus) = (s.clone(), gh.clone(), bus.clone());
        Box::pin(async move {
            if let Ok(Some(h)) = bus.state_get("hold").await {
                return Err(format!("GitHub on hold until {}", h.value.trim()));
            }
            let p = hgl_ai_gh::gate::fetch_pr(gh.as_ref(), &s, &repo, pr)
                .await
                .map_err(|e| e.to_string())?;
            Ok(p.merged || p.state == "closed")
        })
    }))
}

/// Tell the controller about each `[[builder.remote]]` entry the lanes skipped. Once per
/// start; a note that cannot be sent is logged, and the builder serves on.
async fn alert_refused(bus: &Bus, cfg: &hgl_ai_config::Config) {
    let refused = service::refused_remotes(cfg);
    if refused.is_empty() {
        return;
    }
    let to = match hgl_ai_proto::Seat::new(cfg.github.controller.clone()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("no controller seat to alert ({e})");
            return;
        }
    };
    for (label, why) in refused {
        let sent = match service::refusal_note(&cfg.host, &to, &label, &why) {
            Ok(n) => bus.send(&n).await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = sent {
            tracing::warn!("alerting {to} that builder {label} is refused: {e}");
        }
    }
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    if matches!(
        args.cmd,
        Cmd::Run {
            require_seatbelt: true
        }
    ) {
        hgl_ai_seatbelt::probe::require(hgl_ai_seatbelt::Role::BuilderStep)?;
    }
    let cfg = ctx.load_config()?;
    // The builder's own hub user, where it has one: it alone writes the verdicts.
    let builder_cred =
        match (&args.cmd, &cfg.builder.credential) {
            (Cmd::Run { .. }, Some(p)) => {
                let path = hgl_ai_config::expand(p)?;
                Some(hgl_ai_bus::read_credential(&path)?.ok_or_else(|| {
                    anyhow::anyhow!("[builder] credential {}: empty", path.display())
                })?)
            }
            _ => None,
        };
    let bus = match &builder_cred {
        Some(c) => Bus::connect_with(&cfg.hub.url, Some(c.clone())).await?,
        None => Bus::connect(&cfg).await?,
    };
    match args.cmd {
        Cmd::Run { require_seatbelt } => {
            // A `builder` hub user writes verdicts; so does any client of a hub with one
            // shared token. A seat's user does not (docs/build.md BUILD-15). The hub, not
            // the file, says which: a bare NKey seed names no role.
            let token = match &builder_cred {
                Some(c) => c.is_token(),
                None => {
                    hgl_ai_bus::read_credential(&cfg.token_file()?)?.is_some_and(|c| c.is_token())
                }
            };
            let verdict_write_denial = if token {
                None
            } else {
                hgl_ai_build::store::verdict_write_denial(&bus, &cfg.host).await?
            };
            if let Some(reason) = &verdict_write_denial {
                tracing::warn!("gate builds will be reported not run: {reason}");
            }
            let lanes = service::configured_lanes(
                &cfg,
                service::ssh_program(),
                require_seatbelt,
                hgl_ai_build::exec::ssh::Conn::new,
            )?;
            // A refused entry is skipped, not fatal: the others serve (hgl-ai#555).
            alert_refused(&bus, &cfg).await;
            let github = cfg.github.clone();
            let bus = Arc::new(bus);
            let pr_ended = if verdict_write_denial.is_none() && cfg.builder.image_digest.is_none() {
                pr_ended(&cfg, bus.clone()).await
            } else {
                None
            };
            let settings = Settings {
                clone_url: Arc::new(move |r: &str| github.clone_url_for(r)),
                toolchains: cfg.builder.toolchains.clone(),
                heartbeat: service::HEARTBEAT,
                verdict_write_denial,
                pr_ended,
            };
            let (tx, rx) = watch::channel(false);
            tokio::spawn(async move {
                super::bridge::shutdown_signal().await;
                tracing::info!("stopping: cancelling running builds");
                let _ = tx.send(true);
            });
            service::serve(bus, lanes, settings, rx).await?;
        }
        Cmd::List => {
            for b in bus.builders().await? {
                if ctx.json {
                    println!("{}", serde_json::to_string(&b)?);
                    continue;
                }
                let via = b
                    .proxy
                    .as_deref()
                    .map(|p| format!(" via {p}"))
                    .unwrap_or_default();
                let health = if b.reachable {
                    "reachable".to_string()
                } else {
                    format!("unreachable ({})", b.reason.as_deref().unwrap_or("?"))
                };
                let free = b.free_gb.map(|g| format!(" free {g}G")).unwrap_or_default();
                let tools: Vec<String> = b
                    .toolchains
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect();
                println!(
                    "{} {} {}{via} {} {health} busy {}/{}{free}{}",
                    b.label,
                    b.platform,
                    b.executor,
                    b.state,
                    b.busy,
                    b.slots,
                    if tools.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", tools.join("; "))
                    }
                );
            }
        }
        Cmd::Drain { label } => {
            bus.state_put(&gate_key(&label), "drain").await?;
            println!("builder {label}: draining");
        }
        Cmd::Retire { label } => {
            bus.state_put(&gate_key(&label), "retire").await?;
            println!("builder {label}: retiring");
        }
        Cmd::Resume { label } => {
            bus.state_del(&gate_key(&label)).await?;
            println!("builder {label}: active");
        }
    }
    Ok(EXIT_OK)
}
