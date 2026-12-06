//! Back-tests (hgl-ai#1212): replay recorded fleet history to a model binding without
//! letting it act, and score its answers against what the fleet decided.
//!
//! `archive` copies the hub's note history and turn records (kept 14 days) to local
//! files; `corpus` builds role items from that archive and forge reads; `run` replays
//! items through the pre-check model runner (no tools, no forge or hub writes) and
//! appends each answer; `score` compares answers with the recorded reference. Only
//! `archive` and `corpus` read the hub or the forge, and nothing here writes to either.
//! Corpus and answer files hold forge text: keep them out of tracked files.

use std::path::PathBuf;

use anyhow::Context as _;
use hgl_ai_proto::Seat;

use crate::cmd::{Ctx, EXIT_OK};

mod archive;
mod corpus;
mod files;
#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;
mod replay;
mod score;
#[cfg(test)]
mod tests;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Copy the hub's note history and turn records into DIR, read only. The hub keeps
    /// both 14 days; run this at least weekly. Idempotent: a rerun adds what is new.
    Archive { dir: PathBuf },
    /// Build one role's corpus (JSON lines) from an archive and forge reads.
    Corpus {
        #[command(subcommand)]
        role: CorpusRole,
    },
    /// Replay corpus items to one model binding and append its answers. Items it has
    /// answered already are skipped, so a rerun resumes.
    Run {
        corpus: PathBuf,
        answers: PathBuf,
        /// A seat or `[precheck.bindings]` name; a binding no seat of this host runs is
        /// asked through the pre-check mailbox of the host that configures it.
        #[arg(long)]
        model: Seat,
        /// Replay at most this many new items.
        #[arg(long)]
        limit: Option<usize>,
        /// Print the prompts; call no model and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Score answers against the corpus: one markdown table per role (`--json`: the data).
    Score { corpus: PathBuf, answers: PathBuf },
}

#[derive(clap::Subcommand)]
enum CorpusRole {
    /// One item per issue: its first classed `assign` (the triage decision), the issue as
    /// the forge holds it, and the class a later ROLE-15 sendback moved it to.
    Triage {
        archive: PathBuf,
        out: PathBuf,
        /// Only decisions on or after this UTC date (YYYY-MM-DD).
        #[arg(long)]
        since: Option<chrono::NaiveDate>,
    },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Command::Archive { dir } => {
            let bus = hgl_ai_bus::Bus::connect(&ctx.load_config()?).await?;
            let counts = archive::update(&bus, &dir).await?;
            print(ctx, &counts, || {
                format!(
                    "notes: {} new, {} kept; turns: {} new, {} kept",
                    counts.notes_new, counts.notes, counts.turns_new, counts.turns
                )
            })?;
        }
        Command::Corpus {
            role:
                CorpusRole::Triage {
                    archive: dir,
                    out,
                    since,
                },
        } => {
            let cfg = ctx.load_config()?;
            let notes = archive::load_notes(&dir)?;
            let issues = corpus::ForgeIssues::new(&cfg)?;
            let since = since.map(|d| d.and_hms_opt(0, 0, 0).expect("midnight").and_utc());
            let (items, counts) = corpus::triage(&notes, since, &issues).await?;
            files::write_lines(&out, &items)?;
            print(ctx, &counts, || {
                format!(
                    "{} items from {} decisions ({} issues missing, {} pull requests skipped)",
                    counts.items, counts.decisions, counts.missing, counts.pull_requests
                )
            })?;
        }
        Command::Run {
            corpus,
            answers,
            model,
            limit,
            dry_run,
        } => {
            let cfg = ctx.load_config()?;
            let items: Vec<corpus::Item> = files::read_lines(&corpus)?;
            let binding = cfg
                .precheck_binding(&model)
                .with_context(|| format!("no usable model binding `{model}`"))?;
            let model = crate::cmd::precheck::judgement::Model {
                seat: model,
                binding,
            };
            let coord = Seat::new(cfg.github.coord_seat.as_str())
                .context("invalid `[github] coord_seat`")?;
            if dry_run {
                for item in replay::pending(&items, &[], &model.seat, limit) {
                    println!(
                        "--- {} ---\n{}",
                        item.id(),
                        replay::prompt(item, &model, &coord)
                    );
                }
                return Ok(EXIT_OK);
            }
            let mut log = files::AnswerLog::open(&answers)?;
            let bus = hgl_ai_bus::Bus::connect(&cfg).await?;
            let ask = replay::LiveAsk {
                bus: &bus,
                runner: crate::cmd::precheck::judgement::ConfiguredRunner::new(&cfg),
                model: &model,
            };
            let todo = replay::pending(&items, log.answers(), &model.seat, limit);
            let summary = replay::run(&todo, &model, &coord, &ask, |a| log.append(a)).await?;
            print(ctx, &summary, || {
                format!(
                    "{} replayed: {} complete, {} invalid, {} failed, {} timed out",
                    summary.replayed,
                    summary.complete,
                    summary.invalid,
                    summary.failed,
                    summary.timed_out
                )
            })?;
        }
        Command::Score { corpus, answers } => {
            let items: Vec<corpus::Item> = files::read_lines(&corpus)?;
            let answers = files::AnswerLog::read(&answers)?;
            let card = score::score(&items, &answers);
            if ctx.json {
                println!("{}", serde_json::to_string(&card)?);
            } else {
                print!("{}", score::markdown(&card));
            }
        }
    }
    Ok(EXIT_OK)
}

fn print<T: serde::Serialize>(
    ctx: &Ctx,
    value: &T,
    text: impl FnOnce() -> String,
) -> anyhow::Result<()> {
    if ctx.json {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", text());
    }
    Ok(())
}
