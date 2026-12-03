//! `hgl-ai work checkpoint --message-file F` and `hgl-ai work status` (docs/protocol.md
//! PROTO-28, hgl-ai#498): the bridge's commit and push of the running turn's tree, under its
//! work lock. Run inside an implementor turn (`HGL_AI_TASK_DIR`) on a host whose
//! `[bridge] work` is `assist` or `bridge`.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use hgl_ai_proto::redact::single_line;
use hgl_ai_tree::work::{self, MAX_MESSAGE, Rules};
use hgl_ai_tree::{Git, TaskFile, Trees};

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Commit every change in `src/` now with the message in F and push the branch
    /// (fast-forward only). Refused, naming the lines: an empty message, an unresolved
    /// conflict, a hygiene or size hit.
    Checkpoint {
        #[arg(long)]
        message_file: PathBuf,
    },
    /// The branch, HEAD, origin's head, an operation in progress, the changed files and
    /// what the last step held.
    Status,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    if !cfg.bridge.work.bridge_commits() {
        bail!(
            "the bridge does not commit on this host ([bridge] work = \"agent\"): commit and push yourself"
        );
    }
    let trees = Trees::new(&cfg, Git::default())?;
    let (dir, file) = this_tree(&trees)?;
    match args.cmd {
        Cmd::Checkpoint { message_file } => {
            let text = read_message(&message_file)?;
            let mut rules = Rules::new(&cfg)?;
            // The namespace every process of the turn is visible from: the bridge's, which
            // it gives the turn. This command's own may be a sandbox's (PROTO-28).
            rules.pid_ns = std::env::var(work::PIDNS_ENV).ok();
            let done = tokio::task::spawn_blocking(move || {
                trees.work_checkpoint(&dir, &file, &text, &rules)
            })
            .await??;
            match done {
                Ok(d) => {
                    match &d.commit {
                        Some(c) => println!("committed {c}"),
                        None => println!("nothing to commit"),
                    }
                    if d.pushed {
                        println!("pushed {}", d.head);
                    } else {
                        println!("origin has {}", d.head);
                    }
                    Ok(EXIT_OK)
                }
                Err(refused) => {
                    eprintln!("{refused}");
                    Ok(EXIT_FAIL)
                }
            }
        }
        Cmd::Status => {
            let s = tokio::task::spawn_blocking(move || trees.work_status(&dir, &file)).await??;
            println!("branch: {} (local {})", s.branch, s.local);
            println!(
                "checked out: {}",
                s.on.as_deref().unwrap_or("(detached HEAD)")
            );
            println!("head: {}", s.head);
            match &s.pushed {
                Ok(Some(p)) => println!("pushed head: {p}"),
                Ok(None) => println!("pushed head: (not on origin)"),
                Err(e) => println!("pushed head: unknown ({e})"),
            }
            if let Some(op) = s.operation {
                println!("in progress: {op}");
            }
            if let Some(p) = &s.record.pending {
                println!("push owed: {p}");
            }
            if let Some(h) = &s.record.held {
                println!("held: {h}");
            }
            if s.changed.items.is_empty() {
                println!("changed: none");
            } else {
                println!("changed: {}", s.changed);
            }
            Ok(EXIT_OK)
        }
    }
}

/// The running turn's tree: `HGL_AI_TASK_DIR`, an implementor tree at its own path.
fn this_tree(trees: &Trees) -> anyhow::Result<(PathBuf, TaskFile)> {
    let dir = work::task_dir_from_env()?;
    let file = hgl_ai_tree::read_task(&dir)?;
    if file.review || file.branch.is_none() {
        bail!("a review tree: the bridge commits only in implementor trees");
    }
    let own = trees
        .layout()
        .task_dir(&file.seat, &file.task(), false)?
        .canonicalize()
        .context("the task directory")?;
    if own != dir.canonicalize().context("HGL_AI_TASK_DIR")? {
        bail!(
            "HGL_AI_TASK_DIR is not this host's tree of {} for {}",
            file.task(),
            file.seat
        );
    }
    Ok((dir, file))
}

fn read_message(p: &Path) -> anyhow::Result<String> {
    let f = std::fs::File::open(p)
        .with_context(|| format!("reading {}", single_line(&p.display().to_string(), 300)))?;
    let mut buf = Vec::new();
    f.take(MAX_MESSAGE as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_MESSAGE {
        bail!("the message file is over {MAX_MESSAGE} bytes");
    }
    String::from_utf8(buf).context("the message is not UTF-8")
}
