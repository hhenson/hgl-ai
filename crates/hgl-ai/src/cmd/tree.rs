//! `hgl-ai tree list [--stale] [--local]`, `hgl-ai tree remove SEAT REPO ISSUE
//! [--review]`, `hgl-ai tree forget --host H SEAT REPO ISSUE [--review]` and
//! `hgl-ai tree set-branch TREE BRANCH` (docs/protocol.md §5).

use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{GhCli, GhLaunch};
use hgl_ai_gh::forge::tree_state::{self, PullState};
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use hgl_ai_bridge::lock::{FileLock, TURN_LOCK};
use hgl_ai_bus::{Bus, read_credential};
use hgl_ai_config::Config;
use hgl_ai_proto::{Seat, TaskKey, TreeRecord};
use hgl_ai_tree::stale::{self, human_age, human_bytes};
use hgl_ai_tree::{Git, IsClosed, Trees};

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// List task trees: every host's from `HGL_TREES`, or this host's with --local.
    List(ListArgs),
    /// Remove a tree as the bridge does on `landed`: salvage uncommitted or unpushed
    /// work to `<work_root>/salvage/`, remove the worktree, its branch and directory,
    /// and deregister it. An already missing directory only deregisters its record.
    /// Refused while a turn runs in it.
    Remove(RemoveArgs),
    /// Deregister an exact tree record on a retired host, without touching a directory.
    /// Requires the hub administrator credential and refuses a host with a live bridge.
    Forget(ForgetArgs),
    /// Register the clean checkout's pushed branch, or restore a clean detached
    /// checkout to its registered branch at origin. Refused while a turn runs in it.
    SetBranch(SetBranchArgs),
}

#[derive(clap::Args)]
struct SetBranchArgs {
    /// The tree's key, as `tree list` prints it: `<host>.<seat>.<repo>-<issue>`.
    tree: String,
    /// The checked-out branch, or the registered branch for detached recovery.
    branch: String,
}

#[derive(clap::Args)]
struct ListArgs {
    /// Only trees older than `stale_after` or whose issue (pull request, for a review
    /// tree) is closed; closed-ness is asked of the forge serving it.
    #[arg(long)]
    stale: bool,
    /// Scan this host's `work_root` instead of reading `HGL_TREES`.
    #[arg(long)]
    local: bool,
}

#[derive(clap::Args)]
struct RemoveArgs {
    seat: Seat,
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    issue: u64,
    /// The reviewer's tree `<repo>-<pr>-review`.
    #[arg(long)]
    review: bool,
}

#[derive(clap::Args)]
struct ForgetArgs {
    /// The retired host whose exact record is deregistered.
    #[arg(long, value_name = "H")]
    host: String,
    seat: Seat,
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    issue: u64,
    /// The reviewer's tree `<repo>-<pr>-review`.
    #[arg(long)]
    review: bool,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::List(a) => list(ctx, a).await,
        Cmd::Remove(a) => remove(ctx, a).await,
        Cmd::Forget(a) => forget(ctx, a).await,
        Cmd::SetBranch(a) => set_branch(ctx, a).await,
    }
}

async fn list(ctx: &Ctx, a: ListArgs) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let records: Vec<TreeRecord> = if a.local {
        let trees = Trees::new(&cfg, Git::default())?;
        tokio::task::spawn_blocking(move || trees.list())
            .await??
            .into_iter()
            .map(|t| t.record)
            .collect()
    } else {
        Bus::connect(&cfg).await?.trees().await?
    };
    let now = chrono::Utc::now();
    let rows: Vec<(TreeRecord, Option<String>)> = if a.stale {
        let closed = GhClosed::new(&cfg, GhLaunch::Operator);
        let after = cfg.stale_after();
        let s = tokio::task::spawn_blocking(move || stale::stale(&records, now, after, &closed))
            .await?;
        s.into_iter()
            .map(|s| (s.reason(), s.record))
            .map(|(why, r)| (r, Some(why)))
            .collect()
    } else {
        records.into_iter().map(|r| (r, None)).collect()
    };
    if ctx.json {
        let v: Vec<serde_json::Value> = rows
            .iter()
            .map(|(r, why)| {
                let mut j = serde_json::to_value(r).unwrap_or_default();
                j["age_secs"] = stale::age(r, now).map(|d| d.as_secs()).into();
                if let Some(w) = why {
                    j["stale"] = w.clone().into();
                }
                j
            })
            .collect();
        println!("{}", serde_json::Value::Array(v));
        return Ok(EXIT_OK);
    }
    for (r, why) in &rows {
        let age = stale::age(r, now)
            .map(human_age)
            .unwrap_or_else(|| "?".into());
        let mut line = format!(
            "{} {age} {} {}",
            r.key(),
            human_bytes(r.size_bytes),
            r.branch.as_deref().unwrap_or("-")
        );
        if let Some(c) = r.class {
            line.push_str(&format!(" class={c}"));
        }
        if let Some(w) = why {
            line.push(' ');
            line.push_str(w);
        }
        println!("{line} {}", r.path);
    }
    if rows.is_empty() {
        eprintln!("no trees");
    }
    Ok(EXIT_OK)
}

async fn remove(ctx: &Ctx, a: RemoveArgs) -> anyhow::Result<i32> {
    let _config = super::client::relabel::guard_client(ctx)?;
    let cfg = ctx.load_config()?;
    let trees = Arc::new(Trees::new(&cfg, Git::default())?);
    let task = TaskKey {
        repo: a.repo.clone(),
        issue: a.issue,
    };
    let dir = trees.layout().task_dir(&a.seat, &task, a.review)?;
    let lock = dir.join(TURN_LOCK);
    let held = match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => match FileLock::turn_patiently(&lock).await? {
            Some(l) => Some(l),
            None => bail!(
                "a turn is running in {} (its turn lock is held); stop the bridge or wait",
                dir.display()
            ),
        },
        Ok(_) => bail!("{} is not a task directory", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let key = hgl_ai_proto::tree_key(&cfg.host, &a.seat, &task, a.review);
    let _registry = FileLock::registry(trees.layout().root(), &key).await?;
    // Local salvage is available even when the hub cannot be reached.
    let hub = Bus::connect(&cfg).await;
    let removed = if let Some(held) = held {
        let lock_id = held.id().context("reading the held turn lock identity")?;
        let defer = match &hub {
            Ok(bus) => match hgl_ai_build::orphan::stop_tree_runs(bus, &cfg, &a.seat, &dir).await {
                Ok(()) => false,
                Err(hgl_ai_build::store::StoreError::Bus(error)) => {
                    eprintln!("hgl-ai: local build reconciliation deferred: {error}");
                    true
                }
                Err(error) => return Err(error.into()),
            },
            Err(_) => true,
        };
        if defer {
            hgl_ai_build::orphan::retain_tree_runs(&cfg, &a.seat, &dir)
                .context("retaining local build evidence before removal")?;
        }
        let (seat, review, task) = (a.seat.clone(), a.review, task.clone());
        tokio::task::spawn_blocking(move || {
            let _held = held;
            trees.remove_guarded(&seat, &task, review, lock_id)
        })
        .await??
    } else {
        None
    };
    let Some(rm) = removed else {
        let bus = hub?;
        let Some(entry) = bus.tree_entry(&key).await? else {
            eprintln!("no tree at {} and no registration {key}", dir.display());
            return Ok(EXIT_FAIL);
        };
        let rec = entry.record;
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => bail!("a tree appeared at {}; retry removal", dir.display()),
            Err(e) => return Err(e.into()),
        }
        ensure!(
            rec.key() == key,
            "tree record at {key} names {}; not deregistered",
            rec.key()
        );
        bus.tree_del_at(&key, entry.revision).await?;
        if ctx.json {
            println!(
                "{}",
                serde_json::json!({
                    "key": key,
                    "dir": dir,
                    "branch": rec.branch,
                    "local_branch": null,
                    "freed_bytes": 0,
                    "salvage": null,
                    "deregistered": true,
                })
            );
        } else {
            println!("deregistered {key}; no tree at {}", dir.display());
        }
        return Ok(EXIT_OK);
    };
    let deregistered = match hub {
        Ok(bus) => bus.tree_del(&rm.key).await.map_err(anyhow::Error::from),
        Err(e) => Err(anyhow::Error::from(e).context("local build reconciliation deferred")),
    };
    if let Err(e) = &deregistered {
        eprintln!(
            "hgl-ai: removed, but {} is still registered in HGL_TREES: {e:#}",
            rm.key
        );
    }
    if ctx.json {
        let j = serde_json::json!({
            "key": rm.key,
            "dir": rm.dir,
            "branch": rm.branch,
            "local_branch": rm.local_branch,
            "freed_bytes": rm.freed_bytes,
            "salvage": rm.salvage,
            "deregistered": deregistered.is_ok(),
        });
        println!("{j}");
    } else {
        let salvage = rm
            .salvage
            .as_ref()
            .map_or("none".to_string(), |p| p.display().to_string());
        println!(
            "removed {} (freed {}); salvage: {salvage}",
            rm.dir.display(),
            human_bytes(rm.freed_bytes)
        );
    }
    Ok(EXIT_OK)
}

async fn forget(ctx: &Ctx, a: ForgetArgs) -> anyhow::Result<i32> {
    let _config = super::client::relabel::guard_client(ctx)?;
    let cfg = ctx.load_config()?;
    ensure!(
        a.host != cfg.host,
        "{} is this host; use `tree remove` so a live directory is salvaged and removed",
        a.host
    );
    let cred = read_credential(&cfg.token_file()?)?;
    let bus = Bus::connect_with(&cfg.hub.url, cred).await?;
    bus.require_hub_admin().await.map_err(|e| {
        anyhow::anyhow!(
            "tree forget needs the hub administrator credential \
             (HGL_AI_HUB_CREDENTIAL): a hub user of role `admin`: {e}"
        )
    })?;
    ensure!(
        !bus.hosts().await?.iter().any(|h| h.host == a.host),
        "host {} has a live bridge; run `tree remove` there",
        a.host
    );
    let task = TaskKey {
        repo: a.repo,
        issue: a.issue,
    };
    let key = hgl_ai_proto::tree_key(&a.host, &a.seat, &task, a.review);
    let Some(entry) = bus.tree_entry(&key).await? else {
        bail!("no tree {key} in HGL_TREES (see `hgl-ai tree list`)");
    };
    ensure!(
        entry.record.key() == key,
        "tree record at {key} names {}; not deregistered",
        entry.record.key()
    );
    bus.tree_del_at(&key, entry.revision).await?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "key": key, "deregistered": true })
        );
    } else {
        println!("deregistered {key}");
    }
    Ok(EXIT_OK)
}

async fn set_branch(ctx: &Ctx, a: SetBranchArgs) -> anyhow::Result<i32> {
    let _config = super::client::relabel::guard_client(ctx)?;
    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    let Some(rec) = bus.trees().await?.into_iter().find(|r| r.key() == a.tree) else {
        bail!("no tree {} in HGL_TREES (see `hgl-ai tree list`)", a.tree);
    };
    if rec.host != cfg.host {
        bail!("{} is on host {}; run this there", a.tree, rec.host);
    }
    let trees = Arc::new(Trees::new(&cfg, Git::default())?);
    let dir = trees.layout().task_dir(&rec.seat, &rec.task, rec.review)?;
    let lock = dir.join(TURN_LOCK);
    ensure!(dir.is_dir(), "tree directory is missing");
    let _held = FileLock::turn_patiently(&lock).await?.ok_or_else(|| {
        anyhow::anyhow!(
            "a turn is running in {} (its turn lock is held); stop the bridge or wait",
            dir.display()
        )
    })?;
    let _registry = FileLock::registry(trees.layout().root(), &a.tree).await?;
    let expected = a.tree.clone();
    let (t2, d2, branch) = (trees.clone(), dir.clone(), a.branch.clone());
    let file = tokio::task::spawn_blocking(move || {
        let mut file = hgl_ai_tree::read_task(&d2)?;
        if t2.record(&d2, &file, 0).key() != expected {
            return Err(hgl_ai_tree::TreeError::Invalid(
                "task.json names a different tree".into(),
            ));
        }
        t2.set_branch(&d2, &mut file, &branch)?;
        Ok::<_, hgl_ai_tree::TreeError>(file)
    })
    .await??;
    let record = trees.record(&dir, &file, rec.size_bytes);
    if rec != record {
        bus.tree_put(&record).await?;
    }
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "key": a.tree, "branch": a.branch })
        );
    } else {
        println!("{} is on branch {}", a.tree, a.branch);
    }
    Ok(EXIT_OK)
}

/// Closed state and pull requests from the forge serving each repository, through the port
/// (hgl-ai#1224): a GitHub-served repository on its own credential, another forge's asking
/// GitHub nothing. `None` when the forge cannot tell: the tree is kept.
pub struct GhClosed {
    cfg: Config,
    settings: Option<Settings>,
    launch: GhLaunch,
    rt: tokio::runtime::Handle,
}

impl GhClosed {
    pub fn new(cfg: &Config, launch: GhLaunch) -> Self {
        GhClosed {
            cfg: cfg.clone(),
            settings: Settings::for_task_reads(cfg).ok(),
            launch,
            rt: tokio::runtime::Handle::current(),
        }
    }

    /// `f` on `repo`'s executor, on a blocking thread of the runtime.
    fn ask<T>(
        &self,
        repo: &str,
        f: impl AsyncFnOnce(&GhCli, &Settings) -> hgl_ai_gh::Result<T>,
    ) -> Option<T> {
        let s = self.settings.as_ref()?;
        let gh = super::gh::repo_gh(&self.cfg, s, repo, self.launch).ok()?;
        self.rt
            .block_on(f(&gh, s))
            .map_err(|e| tracing::debug!(repo, error = %e, "the forge cannot tell"))
            .ok()
    }
}

impl IsClosed for GhClosed {
    fn is_closed(&self, repo: &str, number: u64, pull_request: bool) -> Option<bool> {
        self.ask(repo, async |gh, s| {
            tree_state::is_closed(gh, s, repo, number, pull_request).await
        })
    }
}

/// The forge's pull requests, for the clean-only removal (hgl-ai#538).
impl hgl_ai_tree::clean::GitHubPulls for GhClosed {
    fn pulls_with(&self, repo: &str, sha: &str) -> Option<Vec<hgl_ai_tree::clean::Pull>> {
        let pulls = self.ask(repo, async |gh, s| {
            tree_state::merged_pulls_holding(gh, s, repo, sha).await
        })?;
        Some(
            pulls
                .into_iter()
                .map(|p| hgl_ai_tree::clean::Pull {
                    number: p.number,
                    merged: true,
                    head: p.head,
                })
                .collect(),
        )
    }

    fn pr_state(&self, repo: &str, pr: u64) -> Option<hgl_ai_tree::clean::PrState> {
        use hgl_ai_tree::clean::PrState;
        let state = self.ask(repo, async |gh, s| {
            tree_state::pull_state(gh, s, repo, pr).await
        })?;
        Some(match state {
            PullState::Open => PrState::Open,
            PullState::Merged { head } => PrState::Merged { head },
            PullState::Closed => PrState::Closed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_tree::clean::GitHubPulls;

    /// A repository whose credential cannot be read has no answer, and nothing is run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_credential_cannot_tell() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::new("h");
        cfg.github.token_file = Some(d.path().join("missing.token").display().to_string());
        let closed = GhClosed::new(&cfg, GhLaunch::Unattended);
        let head = "1".repeat(40);
        let got = tokio::task::spawn_blocking(move || {
            (
                closed.is_closed("r", 1, false),
                closed.pulls_with("r", &head),
                closed.pr_state("r", 1),
            )
        })
        .await
        .unwrap();
        assert_eq!(got, (None, None, None));
    }
}
