use std::time::Duration;

use hgl_ai_bridge::proc::Limits;
use hgl_ai_bus::Bus;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::{Settings, exec::ReadOnly};
use hgl_ai_proto::{
    Seat,
    precheck::{MODEL_TIMEOUT, ModelStatus, RunId, RunReply},
};
use hgl_ai_roles::precheck::model;

use crate::cmd::{Ctx, EXIT_OK, gh};

mod evaluate;
use evaluate::Request;
pub(crate) use evaluate::{Model, Reply, RunStatus, Runner};

#[derive(clap::Args)]
pub(super) struct Args {
    repo: String,
    pr: u64,
    head: String,
    /// Read the PR and rules without calling models or recording results.
    #[arg(long)]
    dry_run: bool,
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let models = resolve_models(&cfg)?;
    let report = if models.is_empty() {
        evaluate::Report {
            dry_run: args.dry_run,
            ..Default::default()
        }
    } else {
        let bus = Bus::connect(&cfg).await?;
        let settings = Settings::from_config(&cfg).map_err(gh::lift)?;
        let client = ReadOnly(gh::configured_gh(&cfg, GhLaunch::Operator)?);
        let runner = ConfiguredRunner::new(&cfg);
        evaluate::evaluate(
            &client,
            &bus,
            &settings,
            &Request {
                repo: &args.repo,
                pr: args.pr,
                head: &args.head,
                dry_run: args.dry_run,
            },
            &models,
            &runner,
        )
        .await?
    };
    if ctx.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(EXIT_OK)
}

fn resolve_models(cfg: &hgl_ai_config::Config) -> anyhow::Result<Vec<Model>> {
    if !cfg.precheck.models.is_empty() {
        crate::cmd::client::require_legacy_mode(cfg)?;
    }
    cfg.precheck
        .models
        .iter()
        .map(|seat| {
            Ok(Model {
                seat: seat.clone(),
                binding: cfg.precheck_binding(seat)?,
            })
        })
        .collect()
}

mod coordinator;
pub(crate) use coordinator::Coordinator;
mod remote;
use remote::RemoteRunner;

pub(crate) struct ConfiguredRunner {
    local: Vec<Seat>,
    mem_bytes: u64,
    cpus: Option<u32>,
}

impl ConfiguredRunner {
    pub(crate) fn new(cfg: &hgl_ai_config::Config) -> Self {
        Self {
            local: cfg.seats.iter().map(|seat| seat.name.clone()).collect(),
            mem_bytes: cfg.limits.memcap_gb.saturating_mul(1 << 30),
            cpus: cfg.limits.turn_cpus,
        }
    }
}

impl Runner for ConfiguredRunner {
    async fn run(
        &self,
        bus: &Bus,
        id: &RunId,
        model: &Model,
        prompt: &str,
    ) -> anyhow::Result<Reply> {
        if !self.local.contains(&model.seat) {
            return RemoteRunner::new().run(bus, id, model, prompt).await;
        }
        let (_shutdown, stopped) = tokio::sync::watch::channel(false);
        let run = model::run(
            model.binding.runtime.as_str().as_ref(),
            &model.binding,
            prompt,
            Limits {
                mem_bytes: self.mem_bytes,
                cpus: self.cpus,
                deadline: tokio::time::Instant::now() + MODEL_TIMEOUT,
                kill_grace: Duration::from_secs(2),
                max_line: 0,
                method: None,
            },
            stopped,
            "",
            model::Login::Inherited,
        )
        .await;
        Ok(run.reply.into())
    }
}

impl From<RunReply> for Reply {
    fn from(reply: RunReply) -> Self {
        Self {
            status: match reply.status {
                ModelStatus::Complete => evaluate::RunStatus::Complete,
                ModelStatus::Failed => evaluate::RunStatus::Failed,
                ModelStatus::TimedOut => evaluate::RunStatus::TimedOut,
            },
            text: reply.text,
            tokens: reply.tokens,
        }
    }
}
