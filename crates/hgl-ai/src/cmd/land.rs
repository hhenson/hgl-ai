//! `hgl-ai land`: the operator's open landing requests, and the Land prerequisites of one
//! pull request (`land check`, hgl-ai#1761).

use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::land::check as land_check;
use hgl_ai_gh::land::citations;
use hgl_ai_gh::land::owner;
use hgl_ai_gh::land::queue as land_queue;

use super::{Ctx, EXIT_OK, EXIT_UNREACHABLE};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Publish an owner instruction with the console credential. Never merges directly.
    Owner {
        #[command(subcommand)]
        action: OwnerAction,
    },
    /// Serve open Land asks for the repositories enabled in the lander configuration.
    Serve,
    /// List open Land asks, oldest first, with their age at the current head.
    Pending,
    /// Check builds against the live landing tree before a hand landing. With no build IDs
    /// and no `--tree`, find the gate's passes itself: refuse unless every required verdict
    /// has a confirmed pass of the head merged onto live main, naming that tree and the
    /// head's builds (hgl-ai#2553). `--tree` also runs that gate check on the same tree.
    VerifyBuilds {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        pr: u64,
        head: String,
        /// Full build IDs or unique six-hex suffixes, as cited in the Land ask.
        builds: Vec<String>,
        /// Require this validated tree. With no IDs, read the exact open Land ask.
        #[arg(long)]
        tree: Option<String>,
    },
    /// Check the Land prerequisites of REPO#PR at HEAD (default: its present head) and print
    /// one line for each: `holds`, `missing` or `fails`, with the record read. Reads only.
    /// Exit 0: all hold; 3: something is missing or a landing batch is required;
    /// 1: something fails; 10: the hub or the forge could not be read.
    Check {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        pr: u64,
        /// The full 40-hex head to check.
        head: Option<String>,
    },
}

#[derive(clap::Subcommand)]
enum OwnerAction {
    /// Attest the task and contributor for this exact merge. Does not authorize landing.
    Register(OwnerTarget),
    /// Authorize one protected landing against the registration sequence.
    Request {
        registration: u64,
        #[command(flatten)]
        target: OwnerTarget,
    },
    /// Withdraw the registration and any unsubmitted request.
    Withdraw {
        registration: u64,
        #[command(flatten)]
        target: OwnerTarget,
    },
}

#[derive(clap::Args)]
struct OwnerTarget {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    head: String,
    main: String,
    tree: String,
    #[arg(long)]
    task: u64,
    #[arg(long)]
    author: hgl_ai_proto::Seat,
    #[arg(long)]
    family: hgl_ai_proto::Family,
    #[arg(long)]
    by: String,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Owner { action } => {
            let (t, action) = match action {
                OwnerAction::Register(t) => (t, owner::Action::Register),
                OwnerAction::Request {
                    registration,
                    target,
                } => (target, owner::Action::Request(registration)),
                OwnerAction::Withdraw {
                    registration,
                    target,
                } => (target, owner::Action::Withdraw(registration)),
            };
            let cfg = ctx.load_config()?;
            let settings = Settings::from_config(&cfg)?;
            let bus = Bus::connect(&cfg).await?;
            let target = owner::Target {
                repo: t.repo,
                pr: t.pr,
                head: t.head,
                main: t.main,
                tree: t.tree,
                task: t.task,
                author: t.author,
                family: t.family,
            };
            let seq = owner::publish(&bus, &settings, t.by, target, action)
                .await
                .map_err(super::gh::lift)?;
            println!("{seq}");
            Ok(EXIT_OK)
        }
        Cmd::Serve => Box::pin(super::gh::serve_landings(ctx)).await,
        Cmd::Check { repo, pr, head } => {
            if let Some(head) = &head {
                hgl_ai_proto::check_head(head)
                    .map_err(|_| anyhow::anyhow!("HEAD must be a full 40-hex commit"))?;
            }
            anyhow::ensure!(pr > 0, "PR must be a pull request number");
            let cfg = ctx.load_config()?;
            let settings = Settings::from_config(&cfg)?;
            let bus = Bus::connect(&cfg).await?;
            let gh = super::gh::configured_gh(&cfg, GhLaunch::Operator)?;
            let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, &repo)
                .map_err(super::gh::lift)?
                .with_existing_findings(&bus);
            let forge = hgl_ai_gh::forge::Guarded::new(
                &forge,
                hgl_ai_gh::guard::Guard::new(Some(&bus), None),
            );
            let report = match land_check::check(
                &forge,
                &settings,
                &bus,
                &repo,
                pr,
                head.as_deref(),
            )
            .await
            {
                Ok(report) => report,
                Err(e) => {
                    eprintln!(
                        "hgl-ai: land check {repo}#{pr}: could not read: {}",
                        hgl_ai_gh::land::status_line(&e.to_string())
                    );
                    return Ok(EXIT_UNREACHABLE);
                }
            };
            if ctx.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                println!("{}", report.text());
            }
            Ok(report.outcome.exit_code())
        }
        Cmd::VerifyBuilds {
            repo,
            pr,
            head,
            builds,
            tree,
        } => {
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            if builds.is_empty() && tree.is_none() {
                let report = verify_landing(&cfg, &bus, &repo, pr, &head).await?;
                if ctx.json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    println!("{}", report.text());
                }
                return Ok(EXIT_OK);
            }
            let ids = if builds.is_empty() {
                let settings = Settings::from_config(&cfg)?;
                let ask = land_queue::history(&bus, &settings)
                    .await
                    .map_err(super::gh::lift)?
                    .into_iter()
                    .find(|a| {
                        a.repo == hgl_ai_proto::repo_key(&repo) && a.pr == pr && a.head == head
                    })
                    .ok_or_else(|| anyhow::anyhow!("no open Land ask at this head"))?;
                citations::citations(&ask.body)
            } else {
                builds.into_iter().collect()
            };
            let report = verify(&cfg, &bus, &repo, pr, &head, &ids).await?;
            let mut gate = None;
            if let Some(tree) = tree {
                hgl_ai_proto::check_head(&tree)
                    .map_err(|_| anyhow::anyhow!("expected a full tree ID"))?;
                anyhow::ensure!(
                    tree == report.tree,
                    "refused: main moved (validated {tree}, live {})",
                    report.tree
                );
                // The validated tree must also be the one every required gate passed.
                let checked = verify_landing(&cfg, &bus, &repo, pr, &head).await?;
                anyhow::ensure!(
                    checked.tree == tree && checked.main == report.main,
                    "refused: main moved (validated {tree} on {}, gate read {} on {})",
                    report.main,
                    checked.tree,
                    checked.main
                );
                gate = Some(checked);
            }
            if ctx.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                println!("{}", report.text());
                if let Some(gate) = gate {
                    println!("gate:\n{}", gate.text());
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Pending => {
            let cfg = ctx.load_config()?;
            let settings = Settings::from_config(&cfg)?;
            let bus = Bus::connect(&cfg).await?;
            let asks = land_queue::history(&bus, &settings)
                .await
                .map_err(super::gh::lift)?;
            let asks = if asks.is_empty() {
                Vec::new()
            } else {
                let gh = super::gh::configured_gh(&cfg, GhLaunch::Operator)?;
                land_queue::reconcile_pending(&bus, asks, chrono::Utc::now(), |repo| {
                    hgl_ai_gh::forge::for_repo(&gh, &settings, repo).map_err(Box::new)
                })
                .await
                .map_err(super::gh::lift)?
            };
            if ctx.json {
                println!("{}", serde_json::to_string(&asks)?);
            } else if asks.is_empty() {
                println!("No open Land asks.");
            } else {
                for ask in asks {
                    println!("{}", ask.line());
                }
            }
            Ok(EXIT_OK)
        }
    }
}

/// A controller turn submits drafts to the bridge. Check the actual stamped
/// note there, just before publication, including drafts from older clients.
pub(super) struct LandGuard(pub hgl_ai_config::Config);

impl hgl_ai_roles::LandCheck for LandGuard {
    fn check<'a>(
        &'a self,
        note: &'a hgl_ai_proto::Note,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            check_note(&self.0, note, None)
                .await
                .map_err(hgl_ai_bridge::note_send::refusal)
        })
    }
}

pub(super) async fn check_note(
    cfg: &hgl_ai_config::Config,
    note: &hgl_ai_proto::Note,
    bus: Option<&Bus>,
) -> anyhow::Result<()> {
    let Some(parsed) = citations::from_note(note, &cfg.controller()?).map_err(super::gh::lift)?
    else {
        return Ok(());
    };
    let settings = Settings::from_config(cfg)?;
    citations::check_builds_line(&settings, &parsed).map_err(super::gh::lift)?;
    let connection;
    let bus = match bus {
        Some(bus) => bus,
        None => {
            connection = Bus::connect(cfg).await?;
            &connection
        }
    };
    let gh = super::gh::repo_gh(cfg, &settings, &parsed.ask.repo, GhLaunch::Operator)?;
    let forge =
        hgl_ai_gh::forge::for_repo(&gh, &settings, &parsed.ask.repo).map_err(super::gh::lift)?;
    citations::guard_ask(&forge, &settings, bus, &parsed)
        .await
        .map_err(super::gh::lift)
}

async fn verify_landing(
    cfg: &hgl_ai_config::Config,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
) -> anyhow::Result<citations::Verified> {
    let settings = Settings::from_config(cfg)?;
    let gh = super::gh::repo_gh(cfg, &settings, repo, GhLaunch::Operator)?;
    let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, repo).map_err(super::gh::lift)?;
    let forge =
        hgl_ai_gh::forge::Guarded::new(&forge, hgl_ai_gh::guard::Guard::new(Some(bus), None));
    Box::pin(citations::verify_landing(
        &forge, &settings, bus, repo, pr, head,
    ))
    .await
    .map_err(super::gh::lift)
}

async fn verify(
    cfg: &hgl_ai_config::Config,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    ids: &BTreeSet<String>,
) -> anyhow::Result<citations::Verified> {
    let settings = Settings::from_config(cfg)?;
    let gh = super::gh::repo_gh(cfg, &settings, repo, GhLaunch::Operator)?;
    let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, repo).map_err(super::gh::lift)?;
    let forge =
        hgl_ai_gh::forge::Guarded::new(&forge, hgl_ai_gh::guard::Guard::new(Some(bus), None));
    Box::pin(citations::verify(
        &forge, &settings, bus, repo, pr, head, ids,
    ))
    .await
    .map_err(super::gh::lift)
}
