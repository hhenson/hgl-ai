//! `hgl-ai gh`: GitHub services and gates (crates/gh). Gates exit 3 with one line when they
//! are not satisfied; every command has `--dry-run`, which reads GitHub and changes nothing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_bus::Bus;
use hgl_ai_gh::builds::{ahead, at_ready, seat as seat_gate};
use hgl_ai_gh::exec::{GhCli, GhLaunch, ReadOnly};
use hgl_ai_gh::gate::GateBuilds;
use hgl_ai_gh::gate::{Kind, Opts};
use hgl_ai_gh::land::{LandOpts, Landing};
use hgl_ai_gh::{Settings, batch, coord, land, lock, pins, release, tap, tier, verdict};
use hgl_ai_proto::Seat;

use super::{Ctx, EXIT_OK, NotReady};

mod bump;
mod crossing;
pub(super) use crossing::serve_landings;
pub(crate) use crossing::{review_recipe_helper, stage_review};
mod pr;
mod release_back;

fn duration(s: &str) -> Result<Duration, String> {
    hgl_ai_config::parse_duration(s).ok_or_else(|| format!("{s:?}: use 30s, 90m, 2h or 3d"))
}

#[derive(clap::Args)]
pub struct Args {
    // Boxed: the command enum in main.rs stays small.
    #[command(subcommand)]
    cmd: Box<Cmd>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Inspect or migrate the repository's configured work labels.
    Labels {
        #[command(subcommand)]
        cmd: LabelsCmd,
    },
    /// Recommend an available implementor for an open issue (does not reserve or assign).
    PickWorker {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        issue: u64,
        /// The picker is always read-only.
        #[arg(long = "dry-run")]
        _dry_run: bool,
    },
    /// Read a pull request's records (`timeline`).
    Pr {
        #[command(subcommand)]
        cmd: pr::PrCmd,
    },
    /// Request a bot review using the controller’s own GitHub sign-in.
    Bot {
        #[command(subcommand)]
        cmd: BotCmd,
    },
    /// The coordinator service: pull requests, `hold`, alerts, backlog, metrics and triage intake.
    Coord {
        #[command(subcommand)]
        cmd: CoordCmd,
    },
    /// Compute the minimum review tier and deciding paths for an exact pull request head.
    Tier(TierArgs),
    /// Run the hub's mechanical pre-check rules at an exact head.
    Precheck(PrecheckArgs),
    /// Merge a pull request at HEAD if every gate holds (one attempt).
    MergeIfClean(GateArgs),
    /// Private entry of the owner-installed fixed-command helper.
    #[command(hide = true)]
    ApproveAndMerge {
        repo: String,
        pr: u64,
        head: String,
        main: String,
    },
    /// Land a pull request: the gate until it decides, then `main`, `landed.log`, notes and pins.
    /// A pull request an earlier attempt merged has the steps it left finished.
    Land(LandArgs),
    /// Release a landing lease after proving its process is gone on this installation.
    ReleaseStaleLand {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Fixed recovery operation of the installed helper.
    #[command(hide = true)]
    ReleaseStaleLocal {
        repo: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Read the installed helper's train opt-in for doctor.
    #[command(hide = true)]
    CheckTrainLocal { repo: String },
    /// Open or rebuild a draft for batch review.
    Batch {
        #[arg(long, global = true)]
        dry_run: bool,
        #[command(subcommand)]
        cmd: BatchCmd,
    },
    /// Advance the landing train, land its front, or inspect or drop a car.
    Train {
        /// Repository to advance.
        repo: Option<String>,
        #[arg(long, global = true)]
        dry_run: bool,
        #[command(subcommand)]
        cmd: Option<TrainCmd>,
    },
    /// The wrapper's submodule pins.
    Pins {
        #[command(subcommand)]
        cmd: PinsCmd,
    },
    /// Workflow runs of a release.
    Release {
        #[command(subcommand)]
        cmd: ReleaseCmd,
    },
    /// Build a release-back commit and record preview from the working fork (`--dry-run`).
    ReleaseBack(release_back::Args),
    /// Run one full-history release pass per [release.repos] entry on each release-back tick.
    ReleaseBackWatch {
        /// Mint release and fleet tokens before each fresh tick using this service configuration.
        #[arg(long, value_name = "FILE")]
        apps: Option<std::path::PathBuf>,
        /// Check all working-fork candidate mappings and both App grants, then exit before subscribing.
        #[arg(long, requires = "apps")]
        verify_credentials: bool,
        /// Refresh source and separate tap grants for manual publication, then exit.
        #[arg(long, requires = "apps", conflicts_with = "verify_credentials")]
        refresh_tap: bool,
    },
    /// Serve one release-scoped fleet token on the connected systemd socket.
    ReleaseBackFleetToken {
        /// Install a single-repository publication grant instead of serving the watcher socket.
        #[arg(long, value_name = "REPO", value_parser = crate::cmd::repo_arg)]
        publication: Option<String>,
        #[arg(long, value_name = "FILE")]
        apps: std::path::PathBuf,
    },
    /// Run an owner-authorised release from the imported release.toml, or preview it.
    Bump(bump::Args),
    /// The Homebrew tap.
    Tap {
        #[command(subcommand)]
        cmd: TapCmd,
    },
    /// Approve an exact head: one GitHub comment, then an `approved` note to the author.
    Approve(VerdictArgs),
    /// Send findings back on an exact head: one GitHub comment, then a `sendback` note.
    Sendback(VerdictArgs),
    /// Record the architect's design sign-off at an exact head.
    Signoff(SignoffArgs),
}

impl Cmd {
    /// The repository a repository command acts on.
    fn repo(&self) -> Option<&str> {
        match self {
            Cmd::Labels {
                cmd: LabelsCmd::Show { repo, .. } | LabelsCmd::Migrate { repo, .. },
            }
            | Cmd::PickWorker { repo, .. } => Some(repo),
            Cmd::Tier(a) => Some(&a.repo),
            Cmd::Precheck(a) => Some(&a.repo),
            Cmd::Approve(v) | Cmd::Sendback(v) => Some(&v.repo),
            Cmd::Signoff(v) => Some(&v.repo),
            _ => None,
        }
    }
}

#[derive(clap::Subcommand)]
enum LabelsCmd {
    /// Show the work label names to write in this repository.
    Show {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        #[arg(long = "dry-run")]
        _dry_run: bool,
    },
    /// Preview in-place GitHub label renames. Pass --apply to perform them.
    Migrate {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(clap::Subcommand)]
enum TrainCmd {
    /// Show each car and its gate result.
    Status { repo: String },
    /// Remove a car and mark following cars for rebuild.
    Drop { repo: String, pr: u64 },
    /// Show the admission preference, or apply it to waiting train cars.
    Order {
        repo: String,
        #[command(subcommand)]
        cmd: OrderCmd,
    },
}

#[derive(clap::Subcommand)]
enum OrderCmd {
    Show,
    Set {
        prs: Vec<u64>,
    },
    Move {
        pr: u64,
        #[arg(long)]
        before: u64,
    },
    Remove {
        pr: u64,
    },
}

#[derive(clap::Subcommand)]
enum BatchCmd {
    /// Merge three to five tier 2 candidates into a draft PR for review.
    Open {
        repo: String,
        #[arg(required = true, value_name = "PR@HEAD", num_args = 3..=5)]
        members: Vec<batch::MemberHead>,
        /// Include clean heads by exception and record the reason in decisions.log.
        #[arg(long, value_name = "REASON")]
        with_clean: Option<String>,
    },
    /// Send back a member with findings at its exact head and rebuild the draft.
    Drop {
        repo: String,
        batch: u64,
        #[arg(value_name = "PR@HEAD")]
        member: batch::MemberHead,
    },
}

impl BatchCmd {
    async fn run<G: hgl_ai_gh::exec::Gh>(
        self,
        gh: &G,
        s: &Settings,
        bus: &Bus,
        dry_run: bool,
    ) -> anyhow::Result<(String, batch::Batch)> {
        match self {
            Self::Open {
                repo,
                members,
                with_clean,
            } => {
                let batch = batch::open(gh, s, bus, &repo, members, with_clean.as_deref(), dry_run)
                    .await
                    .map_err(batch_error)?;
                Ok((repo, batch))
            }
            Self::Drop {
                repo,
                batch,
                member,
            } => {
                let batch = batch::drop(gh, s, bus, &repo, batch, &member, dry_run)
                    .await
                    .map_err(batch_error)?;
                Ok((repo, batch))
            }
        }
    }
}

#[derive(clap::Subcommand)]
enum BotCmd {
    /// Process pending bot reviews from the coordinator table, repeatedly.
    Run {
        /// Process one table and exit.
        #[arg(long)]
        once: bool,
        /// Time between passes (default: 5m).
        #[arg(long, value_parser = duration, default_value = "5m")]
        interval: Duration,
        #[arg(long)]
        dry_run: bool,
    },
    /// Request one review per exact head.
    Request {
        #[arg(value_parser = crate::cmd::repo_arg)]
        repo: String,
        pr: u64,
        head: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Args)]
struct TierArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    /// The full 40-character head to classify.
    head: String,
    /// Read-only, as with a regular tier check.
    #[arg(long = "dry-run")]
    _dry_run: bool,
}

#[derive(clap::Args)]
struct PrecheckArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    head: String,
    /// The pre-check always reads only.
    #[arg(long = "dry-run")]
    _dry_run: bool,
}

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("text").required(true).args(["body", "body_file"]))]
struct VerdictArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    /// The full 40-character head the verdict is for.
    head: String,
    /// Seat to send to (default: the author's, from the trees, branch or Ready comment).
    #[arg(long = "to")]
    to: Vec<Seat>,
    /// The task's issue (default: the tree registered for the PR head branch, else PR).
    #[arg(long)]
    issue: Option<u64>,
    /// The body as text. A body that is only a path to an existing file is refused: pass
    /// the text itself, or read a file with `--body-file`.
    #[arg(long)]
    body: Option<String>,
    /// A file with the body; `-` reads standard input.
    #[arg(long)]
    body_file: Option<PathBuf>,
    /// Sendback only: the class the task moves up to after its second sendback for the
    /// same finding (ROLE-15).
    #[arg(long, value_name = "CLASS")]
    class: Option<hgl_ai_proto::TaskClass>,
    /// Send the note only (the comment is already on GitHub).
    #[arg(long)]
    no_comment: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Args)]
struct SignoffArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    head: String,
    /// Sign-off evidence as Markdown. `-` reads standard input.
    #[arg(long)]
    body_file: PathBuf,
    #[arg(long)]
    dry_run: bool,
}

impl VerdictArgs {
    /// The body from `--body` (literal text) or `--body-file` (`-` reads standard input).
    /// Reading a file is explicit: a literal body that is only the name of an existing
    /// file is refused, because it is almost always a file meant for `--body-file`.
    fn body(&self) -> anyhow::Result<String> {
        self.body_from(Path::new(""))
    }

    fn body_from(&self, base: &Path) -> anyhow::Result<String> {
        match (&self.body, &self.body_file) {
            (Some(b), _) => {
                if let Some(path) = existing_path(b, base) {
                    anyhow::bail!(
                        "--body is the path of an existing file ({}): it is posted literally. \
                         Pass the text itself, or read the file with --body-file {} \
                         (or --body-file - for standard input)",
                        path.display(),
                        path.display()
                    );
                }
                Ok(b.clone())
            }
            (None, Some(p)) if p.as_os_str() == "-" => {
                Ok(std::io::read_to_string(std::io::stdin())?)
            }
            (None, Some(p)) => std::fs::read_to_string(p)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", p.display())),
            (None, None) => anyhow::bail!("give --body or --body-file"),
        }
    }
}

/// The path `body` names when the whole body is one line and that line names an existing
/// file or directory. Relative names resolve against `base`; production passes the working
/// directory, and the tests pass a temporary one.
fn existing_path(body: &str, base: &Path) -> Option<PathBuf> {
    let line = body.trim();
    if line.is_empty() || line.contains('\n') {
        return None;
    }
    let path = base.join(line);
    path.exists().then_some(path)
}

#[derive(Clone, Copy, clap::Subcommand)]
enum CoordCmd {
    /// Check PRs at least 5 minutes apart. Run backlog and intake every 15 minutes.
    Run {
        /// One round of each, then exit.
        #[arg(long)]
        once: bool,
        /// Print the planned state writes and notes.
        #[arg(long)]
        dry_run: bool,
        /// Default: `github.coord_interval`.
        #[arg(long, value_parser = duration)]
        interval: Option<Duration>,
    },
}

#[derive(clap::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GateArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    pr: u64,
    /// The full 40-character head the merge is for.
    head: String,
    #[arg(long, hide = true)]
    triaged: bool,
    /// The flagged added lines of HEAD were read and hold no real local path.
    #[arg(long)]
    hygiene_read: bool,
    /// Report BEHIND instead of bringing the branch up to date.
    #[arg(long)]
    no_update: bool,
    /// Say what it would do; change nothing.
    #[arg(long)]
    dry_run: bool,
    /// The issue the pull request closes (its worktrees get the `landed` note).
    #[arg(long)]
    closes: Option<u64>,
    /// What `main` gained, one clause (default: the pull request's title).
    #[arg(long)]
    what: Option<String>,
    /// Seat to tell besides `all` (default: found from the trees, branch or Ready comment).
    #[arg(long = "seat")]
    seats: Vec<Seat>,
    /// Post no GitHub comment for the `landed` note.
    #[arg(long)]
    no_comment: bool,
    /// How long to wait for the landing lock (2h for direct land, 0s otherwise).
    #[arg(long, value_parser = duration)]
    lock_wait: Option<Duration>,
}

impl GateArgs {
    fn opts(&self) -> LandOpts {
        LandOpts {
            gate: Opts {
                pinned_main: None,
                checked_ask: None,
                train: false,
                hygiene_read: self.hygiene_read,
                no_update: self.no_update,
                closes: self.closes,
                tool_made: false,
                merge_until: None,
                // The landing sets it from its options.
                after: Default::default(),
                // The controller's commands.
                by: hgl_ai_gh::intent::Lander::Controller,
            },
            closes: self.closes,
            what: self.what.clone(),
            seats: self.seats.clone(),
            comment: !self.no_comment,
            lock_wait: self.lock_wait.unwrap_or(Duration::ZERO),
            ..LandOpts::default()
        }
    }
}

#[derive(clap::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LandArgs {
    #[command(flatten)]
    gate: GateArgs,
    /// Give up after this long.
    #[arg(long, value_parser = duration, default_value = "50m")]
    timeout: Duration,
    /// Between gate attempts.
    #[arg(long, value_parser = duration, default_value = "4m")]
    interval: Duration,
    /// Do not raise the wrapper's pins after the merge.
    #[arg(long)]
    no_pins: bool,
    /// Lines appended to a pin commit's message (attribution).
    #[arg(long)]
    trailer: Option<String>,
    /// Lines appended to a pin pull request's body.
    #[arg(long)]
    footer: Option<String>,
}

#[derive(clap::Subcommand)]
enum PinsCmd {
    /// Raise the pins to what they follow, through a pin pull request.
    Sync {
        /// What the followed repository's main gained, one clause.
        #[arg(long, default_value = "")]
        what: String,
        #[arg(long)]
        trailer: Option<String>,
        #[arg(long)]
        footer: Option<String>,
        #[arg(long, value_parser = duration, default_value = "25m")]
        timeout: Duration,
        #[arg(long, value_parser = duration, default_value = "90s")]
        interval: Duration,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Subcommand)]
enum ReleaseCmd {
    /// Validate and import a checked-in release.toml to the hub as an admin.
    Import(bump::ImportArgs),
    /// FORGE-17: release back the recorded version, tag its release commit with the owner's
    /// credential and verify its runs, assets and tap there.
    Publish(release_back::PublishArgs),
    /// FORGE-17: the owner records a version that cannot pass as never published.
    Supersede(release_back::SupersedeArgs),
    /// Hold the landing lock while every workflow run on SHA finishes; exit 0 when all are green.
    Watch {
        sha: String,
        /// Default: `github.release.repo`.
        #[arg(long, value_parser = crate::cmd::repo_arg)]
        repo: Option<String>,
        /// Default: `github.release.event`.
        #[arg(long)]
        event: Option<String>,
        /// Default: `github.release.timeout`.
        #[arg(long, value_parser = duration)]
        timeout: Option<Duration>,
        #[arg(long, value_parser = duration, default_value = "60s")]
        interval: Duration,
        #[arg(long, value_parser = duration, default_value = "2h")]
        lock_wait: Duration,
        /// Read the runs once; take no lock.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Subcommand)]
enum TapCmd {
    /// Render `Formula/hgl-ai.rb` for a release from its `.sha256` files (needs no configuration).
    Formula {
        #[arg(long)]
        version: String,
        /// Directory holding `hgl-ai-VERSION-<target>.tar.gz.sha256`.
        #[arg(long)]
        checksums: PathBuf,
        /// `owner/name` whose releases hold the archives.
        #[arg(long, default_value = tap::this_repository())]
        repo: String,
        /// A template other than the built-in one.
        #[arg(long)]
        template: Option<PathBuf>,
        /// Write here instead of standard output.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Check a tap pull request's formula against the rendered one (FORGE-12; needs no
    /// configuration). Prints `exact` or `stanza`; anything else fails.
    Check {
        /// The formula rendered from the tagged template and the published digests.
        #[arg(long)]
        rendered: PathBuf,
        /// The formula found on the tap pull request.
        #[arg(long)]
        found: PathBuf,
        /// The published bottle, when the found formula carries a bottle stanza.
        #[arg(long)]
        bottle: Option<PathBuf>,
        #[arg(long, default_value = "arm64_tahoe")]
        bottle_tag: String,
        /// The text the stanza follows.
        #[arg(long, default_value = "  license \"MIT\"\n\n")]
        anchor: String,
    },
}

/// The hub for a dry run, which only reads it (local build verdicts, review receipts, a
/// landing's record); without one the gate says what it could not read.
async fn dry_run_bus(cfg: &hgl_ai_config::Config, unread: &str) -> Option<Bus> {
    match Bus::connect(cfg).await {
        Ok(b) => Some(b),
        Err(e) => {
            eprintln!("dry run without the hub ({e}): {unread} not read");
            None
        }
    }
}

/// `gh` with the coordinator's token where configured, checked signed in: every command
/// that uses it reads GitHub, so say so clearly when `gh` cannot.
pub(crate) async fn gh_client(
    cfg: &hgl_ai_config::Config,
    launch: GhLaunch,
) -> anyhow::Result<GhCli> {
    let gh = configured_gh(cfg, launch)?;
    hgl_ai_gh::exec::check_auth(&gh).await.map_err(lift)?;
    Ok(gh)
}

/// [`repo_gh`], and for a GitHub-served repository checked signed in on its host: the
/// sign-in is asked only where GitHub is (hgl-ai#1220, #1738).
pub(crate) async fn repo_gh_checked(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    repo: &str,
    launch: GhLaunch,
) -> anyhow::Result<GhCli> {
    let gh = repo_gh(cfg, s, repo, launch)?;
    if s.github_serves(repo) {
        let host = github_host(s, repo)?;
        hgl_ai_gh::exec::check_auth_on(&gh, &host)
            .await
            .map_err(|e| sign_in_refused(cfg, repo, e))?;
    }
    Ok(gh)
}

/// A configuration with no `[forge]` table resolves every repository to GitHub. That is a
/// valid GitHub setup, and on a forge-served fleet the wrong route: a sign-in refusal keeps
/// its own cause and remedy and names the table as a possible cause (hgl-ai#1894).
fn sign_in_refused(cfg: &hgl_ai_config::Config, repo: &str, e: hgl_ai_gh::Error) -> anyhow::Error {
    match e {
        hgl_ai_gh::Error::Auth(m) if cfg.forge.is_none() => lift(hgl_ai_gh::Error::Auth(format!(
            "{m}. {repo} resolves to GitHub because this configuration has no `[forge]` table; \
             if another forge serves {repo}, give the configuration a `[forge]` default profile \
             for it instead"
        ))),
        e => lift(e),
    }
}

pub(super) fn configured_gh(
    cfg: &hgl_ai_config::Config,
    launch: GhLaunch,
) -> anyhow::Result<GhCli> {
    let gh = GhCli {
        launch,
        merge_token_file: cfg.github.merge_token_file.clone(),
        ..GhCli::default()
    };
    Ok(match &cfg.github.token_file {
        Some(p) => gh
            .with_token_file(&hgl_ai_config::expand(p)?)
            .map_err(lift)?,
        None => gh,
    })
}

/// The `gh` executor of a command on `repo` (hgl-ai#1220). A GitHub-served repository's
/// carries that repository's credential (its profile token, else `[github] token_file`),
/// bound to the host of its profile's API. A repository another forge serves asks GitHub
/// nothing: its executor opens no GitHub credential file and refuses every `gh` run,
/// before any ambient credential is looked for.
pub(super) fn repo_gh(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    repo: &str,
    launch: GhLaunch,
) -> anyhow::Result<GhCli> {
    s.ensure_not_tap(repo).map_err(lift)?;
    let mut gh = GhCli::for_repo(s, repo, launch).map_err(lift)?;
    if s.github_serves(repo) {
        gh.merge_token_file = cfg.github.merge_token_file.clone();
    }
    Ok(gh)
}

/// The `gh` host of a GitHub-served repository: its profile's API host (the public host for
/// the public API).
fn github_host(s: &Settings, repo: &str) -> anyhow::Result<String> {
    Ok(hgl_ai_gh::exec::host_for_resolved(&s.resolved_repo(repo))
        .map_err(lift)?
        .to_owned())
}

/// The forge and the gate as the coordinator's gate builds at Ready reach them (hgl-ai#1741).
struct AtReady<'a> {
    ahead: tokio::sync::Mutex<ahead::Coordinator>,
    gh: &'a GhCli,
    s: &'a Settings,
}

impl at_ready::Ports for AtReady<'_> {
    async fn ahead(&self, bus: &Bus, sender: &Seat) -> Vec<String> {
        let mut deferred = Vec::new();
        let mut coordinator = self.ahead.lock().await;
        for repo in self.s.repos.iter().filter(|r| self.s.gate_ahead(r)) {
            let result = async {
                // A merged or closed PR left in the persisted order holds every
                // manual gate until the projection is rebuilt (hgl-ai#2463). Read
                // nothing from the forge while a hold is active.
                if hgl_ai_gh::guard::hold_now(bus).await?.is_none()
                    && let Err(e) =
                        hgl_ai_gh::train::prune_order(self.gh, self.s, bus, repo, None).await
                    && !matches!(
                        e,
                        hgl_ai_gh::Error::Held { .. } | hgl_ai_gh::Error::Locked(_)
                    )
                {
                    tracing::warn!(repo, "prune stale train order: {e}");
                }
                let forge = hgl_ai_gh::forge::for_repo(self.gh, self.s, repo)?;
                let forge = hgl_ai_gh::forge::Guarded::new(
                    &forge,
                    hgl_ai_gh::guard::Guard::new(Some(bus), None),
                );
                coordinator.look(&forge, self.s, bus, sender, repo).await
            }
            .await;
            if let Err(e) = result {
                tracing::warn!(repo, "gate builds ahead: {e}");
                deferred.push(repo.clone());
            }
        }
        deferred
    }

    /// A seat's gate asks left past their keep are swept while no one asks (hgl-ai#2471).
    async fn idle(&self, bus: &Bus) -> hgl_ai_gh::Result<()> {
        seat_gate::sweep(bus, chrono::Utc::now().timestamp()).await
    }

    async fn pull(&self, repo: &str, pr: u64) -> hgl_ai_gh::Result<at_ready::Pull> {
        let p = hgl_ai_gh::gate::fetch_pr(self.gh, self.s, repo, pr).await?;
        Ok(at_ready::Pull {
            open: !p.merged && p.state == "open",
            head: p.head,
        })
    }

    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> hgl_ai_gh::Result<(String, Vec<(String, hgl_ai_gh::builds::VerdictState)>)> {
        let (_, main, states) =
            hgl_ai_gh::builds::gate(self.gh, self.s, bus, builds, repo, pr, Some(head)).await?;
        Ok((main, states))
    }
}

/// The gates that seats ask for (hgl-ai#2471): a seat holds no forge credential, so the
/// coordinator reads the forge and starts the builds as its own seat does for a Ready.
struct SeatGates<'a> {
    gh: &'a GhCli,
    s: &'a Settings,
    /// The builds asked for every seat, sent from the coordinator's seat: a gate asked
    /// again attaches to the one it started, and no seat's name is kept (a fabricated
    /// one grows nothing).
    builds: GateBuilds,
}

impl<'a> SeatGates<'a> {
    fn new(gh: &'a GhCli, s: &'a Settings, sender: Seat) -> Self {
        Self {
            gh,
            s,
            builds: GateBuilds::new(sender, "a seat, through the coordinator"),
        }
    }
}

impl seat_gate::Gate for SeatGates<'_> {
    async fn round(
        &self,
        bus: &Bus,
        _seat: &Seat,
        ask: &seat_gate::Ask,
    ) -> hgl_ai_gh::Result<seat_gate::Round> {
        // A repository the configuration names, spelt as it names it: the forge, the
        // locks and the verdict keys are made from this text.
        if !self.s.repos.iter().any(|r| r == &ask.repo) {
            return Err(hgl_ai_gh::Error::Invalid(format!(
                "{} is no repository of this coordinator",
                ask.repo
            )));
        }
        super::build::gate_round(
            self.gh,
            self.s,
            bus,
            &self.builds,
            &ask.repo,
            Some(ask.pr),
            &[],
            &mut ahead::Queue::default(),
        )
        .await
    }
}

/// The gate builds a landing asks for (BUILD-15), sent as this seat (the controller), else
/// this host.
pub(crate) fn gate_builds(
    cfg: &hgl_ai_config::Config,
) -> anyhow::Result<std::sync::Arc<GateBuilds>> {
    let me = std::env::var("HGL_AI_SEAT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.host.clone());
    Ok(std::sync::Arc::new(GateBuilds::new(
        hgl_ai_proto::Seat::new(me.clone())?,
        me,
    )))
}

/// A bus error stays a bus error, so an unreachable hub exits 10.
pub(crate) fn lift(e: hgl_ai_gh::Error) -> anyhow::Error {
    match e {
        hgl_ai_gh::Error::Bus(b) => b.into(),
        hgl_ai_gh::Error::Locked(m)
        | hgl_ai_gh::Error::LeaseLost(m)
        | hgl_ai_gh::Error::LandingStopped(m) => NotReady(m).into(),
        e @ hgl_ai_gh::Error::Held { .. } => NotReady(e.to_string()).into(),
        other => other.into(),
    }
}

// GitHub error text and response fields are untrusted; never echo them from the bot loop.
fn bot_error(e: hgl_ai_gh::Error) -> anyhow::Error {
    match e {
        hgl_ai_gh::Error::Bus(b) => b.into(),
        hgl_ai_gh::Error::Locked(_)
        | hgl_ai_gh::Error::LeaseLost(_)
        | hgl_ai_gh::Error::Held { .. } => NotReady("bot request deferred".into()).into(),
        _ => anyhow::anyhow!("bot request failed; check GitHub access and the PR state"),
    }
}

// Train errors may contain untrusted GitHub bodies, branch names, or logs.
fn train_error(e: hgl_ai_gh::Error) -> anyhow::Error {
    match e {
        hgl_ai_gh::Error::Bus(b) => b.into(),
        hgl_ai_gh::Error::Locked(_) | hgl_ai_gh::Error::LeaseLost(_) => {
            NotReady("train deferred; check its status".into()).into()
        }
        hgl_ai_gh::Error::Held { .. } => {
            NotReady("train deferred; GitHub is on hold".into()).into()
        }
        hgl_ai_gh::Error::Train(classified) => anyhow::anyhow!("{classified}"),
        hgl_ai_gh::Error::RateLimited(_) => {
            anyhow::anyhow!("train operation failed: GitHub API rate limit reached")
        }
        hgl_ai_gh::Error::GraphqlReserve(_) => {
            anyhow::anyhow!("train operation failed: GitHub GraphQL reserve reached")
        }
        hgl_ai_gh::Error::Auth(_) => {
            anyhow::anyhow!("train operation failed: GitHub authentication failed")
        }
        _ => anyhow::anyhow!("train operation failed; check the gate and repository state"),
    }
}

/// One train pass per opted-in repository. Each pass can hand off only its front.
fn coordinator_train_repos(settings: &Settings) -> impl Iterator<Item = &str> {
    settings
        .repos
        .iter()
        .map(String::as_str)
        .filter(|repo| settings.train_allowed(repo) && settings.coordinator_lands(repo))
}

fn coordinator_train_settings(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
) -> anyhow::Result<Settings> {
    let mut settings = s.clone();
    settings.landing_host_id = Some(crossing::landing_host_id(cfg)?);
    Ok(settings)
}

async fn coordinator_train_round(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    bus: &Bus,
) {
    let builds = match gate_builds(cfg) {
        Ok(builds) => builds,
        Err(_) => {
            tracing::warn!("train builds unavailable");
            return;
        }
    };
    let settings = match coordinator_train_settings(cfg, s) {
        Ok(settings) => settings,
        Err(_) => {
            tracing::warn!("train landing identity unavailable");
            return;
        }
    };
    for repo in coordinator_train_repos(&settings) {
        let url = cfg.github.clone_url_for(repo);
        match hgl_ai_gh::train::step_coordinator(gh, &settings, bus, repo, &url, Some(&builds))
            .await
        {
            Ok(pass) => {
                if let Some(front) = pass.front {
                    match Box::pin(crossing::run(
                        ctx,
                        cfg,
                        &settings,
                        gh,
                        crossing::Operation::TrainFront(front),
                    ))
                    .await
                    {
                        Ok(EXIT_OK) => {}
                        _ => tracing::warn!("train front landing deferred for {repo}"),
                    }
                }
            }
            Err(e) => tracing::warn!("train pass deferred for {repo}: {}", train_error(e)),
        }
    }
}

/// A GitHub write a command makes, for the turn record (hgl-ai#728): only mutating
/// commands, and only when they are not a dry run.
struct GhAudit {
    op: &'static str,
    repo: String,
    issue: u64,
    head: Option<String>,
}

fn audit_gh(cmd: &Cmd) -> Option<GhAudit> {
    let a = |op, repo: &str, issue: u64, head: Option<&str>| {
        Some(GhAudit {
            op,
            repo: repo.to_string(),
            issue,
            head: head.map(String::from),
        })
    };
    match cmd {
        Cmd::Approve(v) | Cmd::Sendback(v) if !v.dry_run && !v.no_comment => {
            a("comment", &v.repo, v.pr, Some(&v.head))
        }
        Cmd::Signoff(v) if !v.dry_run => a("comment", &v.repo, v.pr, Some(&v.head)),
        Cmd::Land(l) if !l.gate.dry_run => a("merge", &l.gate.repo, l.gate.pr, Some(&l.gate.head)),
        Cmd::MergeIfClean(g) if !g.dry_run => a("merge", &g.repo, g.pr, Some(&g.head)),
        Cmd::ApproveAndMerge { repo, pr, head, .. } => a("merge", repo, *pr, Some(head)),
        Cmd::Batch { dry_run, cmd } if !*dry_run => match cmd {
            BatchCmd::Open { repo, .. } => a("batch", repo, 0, None),
            BatchCmd::Drop { repo, .. } => a("batch", repo, 0, None),
        },
        Cmd::Train {
            dry_run,
            cmd: Some(cmd),
            ..
        } if !*dry_run => match cmd {
            TrainCmd::Drop { repo, pr } => a("train", repo, *pr, None),
            TrainCmd::Order { repo, .. } => a("train", repo, 0, None),
            TrainCmd::Status { .. } => None,
        },
        Cmd::Labels {
            cmd: LabelsCmd::Migrate { repo, apply, .. },
        } if *apply => a("label", repo, 0, None),
        Cmd::Bot {
            cmd:
                BotCmd::Request {
                    repo,
                    pr,
                    head,
                    dry_run,
                },
        } if !*dry_run => a("review-request", repo, *pr, Some(head)),
        Cmd::Pins {
            cmd: PinsCmd::Sync { dry_run: false, .. },
        } => a("pins", "", 0, None),
        // Bump and release import are dispatched before `run_github`; their audit happens
        // where they run (see `run`).
        _ => None,
    }
}

/// Whether a dispatched mutating command wrote and so earns its turn-record action.
fn recorded(result: &anyhow::Result<i32>, dry_run: bool) -> bool {
    !dry_run && result.as_ref().is_ok_and(|code| *code == EXIT_OK)
}

fn batch_error(e: hgl_ai_gh::Error) -> anyhow::Error {
    use hgl_ai_gh::Error;
    match e {
        Error::Bus(b) => b.into(),
        Error::Invalid(msg) => NotReady(msg).into(),
        e @ Error::Held { .. } => lift(e),
        Error::Locked(_) | Error::LeaseLost(_) => {
            NotReady("batch deferred; retry the operation".into()).into()
        }
        _ => anyhow::anyhow!("batch operation failed; check GitHub access and repository state"),
    }
}

pub fn run(
    ctx: &Ctx,
    args: Args,
) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<i32>> + '_>> {
    // Landing helpers never poll the coordinator watchdog or the general command
    // dispatcher. Each has a large frame even when its other arms are inactive.
    match *args.cmd {
        Cmd::Coord {
            cmd:
                mode @ CoordCmd::Run {
                    once,
                    dry_run: false,
                    interval,
                },
        } => Box::pin(run_coordinator(ctx, mode, once, interval)),
        cmd @ (Cmd::Land(_) | Cmd::MergeIfClean(_) | Cmd::ApproveAndMerge { .. }) => {
            Box::pin(run_landing(ctx, cmd))
        }
        // Bump and import do not pass through `run_github`: record their write here.
        Cmd::Pr { cmd } => Box::pin(pr::run(ctx, cmd)),
        Cmd::Bump(args) => {
            let dry_run = args.dry_run;
            let repo = args
                .release
                .as_deref()
                .and_then(|selector| selector.split(':').next())
                .map(String::from);
            Box::pin(async move {
                let result = Box::pin(bump::run(ctx, args)).await;
                if recorded(&result, dry_run) {
                    super::audit::github("release", repo.as_deref().unwrap_or(""), 0, None);
                }
                result
            })
        }
        Cmd::Release {
            cmd: ReleaseCmd::Import(args),
        } => {
            let dry_run = args.dry_run;
            let repo = args.repo.split(':').next().unwrap_or("").to_string();
            Box::pin(async move {
                let result = Box::pin(bump::import(ctx, args)).await;
                if recorded(&result, dry_run) {
                    super::audit::github("release", &repo, 0, None);
                }
                result
            })
        }
        Cmd::Release {
            cmd: ReleaseCmd::Publish(args),
        } => {
            let repo = args.repo.clone();
            Box::pin(async move {
                let result = Box::pin(release_back::publish(ctx, args)).await;
                if recorded(&result, false) {
                    super::audit::github("release-publish", &repo, 0, None);
                }
                result
            })
        }
        Cmd::Release {
            cmd: ReleaseCmd::Supersede(args),
        } => {
            let repo = args.repo.clone();
            Box::pin(async move {
                let result = Box::pin(release_back::supersede(ctx, args)).await;
                if recorded(&result, false) {
                    super::audit::github("release-supersede", &repo, 0, None);
                }
                result
            })
        }
        Cmd::ReleaseBack(args) => {
            let dry_run = args.dry_run;
            let repo = args.repo.clone();
            Box::pin(async move {
                let result = Box::pin(release_back::run(ctx, args)).await;
                if recorded(&result, dry_run) {
                    super::audit::github("release-back", &repo, 0, None);
                }
                result
            })
        }
        Cmd::ReleaseBackWatch {
            apps,
            verify_credentials,
            refresh_tap,
        } => Box::pin(release_back::watch(
            ctx,
            apps,
            verify_credentials,
            refresh_tap,
        )),
        Cmd::ReleaseBackFleetToken { apps, publication } => {
            Box::pin(release_back::fleet_token(ctx, apps, publication))
        }
        _ => Box::pin(run_github(ctx, args)),
    }
}

async fn run_coordinator(
    ctx: &Ctx,
    mode: CoordCmd,
    once: bool,
    interval: Option<Duration>,
) -> anyhow::Result<i32> {
    use hgl_ai_gh::disk_watch;
    use hgl_ai_gh::tasks::inbox_watch;

    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    let controller = cfg.controller()?;
    let sender = Seat::new(cfg.github.coord_seat.clone())?;
    let threshold = cfg.controller_inbox_overdue();
    let disk_limits = disk_watch::Limits {
        default_min: cfg.limits.min_free_gb,
        every: cfg.disk_alert_every(),
    };
    let settings = Settings::from_config(&cfg)?;
    if once {
        if let Err(e) = disk_watch::check(&bus, &sender, &disk_limits).await {
            tracing::warn!("disk watch: {e}");
        }
        hgl_ai_gh::power::reconcile(&bus, &settings, chrono::Utc::now().timestamp())
            .await
            .map_err(lift)?;
        Box::pin(hgl_ai_gh::power::reoffer::sweep(&bus, &sender))
            .await
            .map_err(lift)?;
        let checked = inbox_watch::check(&bus, &controller, &sender, threshold).await;
        if let Err(e) = super::sequence::round(&cfg, &bus, &settings, &sender).await {
            tracing::warn!("sequence responder: {e}");
        }
        let args = Args {
            cmd: Box::new(Cmd::Coord { cmd: mode }),
        };
        let result = Box::pin(run_github(ctx, args)).await?;
        checked.map_err(lift)?;
        return Ok(result);
    }
    // The watchdog's connection and schedule survive a GitHub auth failure.
    let retry = interval
        .unwrap_or(duration(&cfg.github.coord_interval).expect("validated"))
        .max(coord::MIN_INTERVAL);
    let github = async {
        loop {
            let args = Args {
                cmd: Box::new(Cmd::Coord { cmd: mode }),
            };
            let _ = Box::pin(run_github(ctx, args)).await;
            tracing::warn!("GitHub coordinator round stopped. Check GitHub access.");
            tokio::time::sleep(retry).await;
        }
    };
    let policy = cfg.node_policy();
    let hub = policy
        .main_node
        .then_some((cfg.host.as_str(), policy.portable));
    let serving = async {
        tokio::select! {
            r = github => r,
            () = coord::watch_harvest(&bus, &settings) => Ok(EXIT_OK),
            () = coord::watch_fleet_health(&bus, &settings, &cfg.fleet, cfg.turn_timeout()) => Ok(EXIT_OK),
            () = hgl_ai_gh::power::run(&bus, &settings, hub) => Ok(EXIT_OK),
            () = inbox_watch::run(&bus, &controller, &sender, threshold) => Ok(EXIT_OK),
            () = disk_watch::run(&bus, &sender, &disk_limits) => Ok(EXIT_OK),
            // A failed watch restarts the coordinator instead of serving without wakeups.
            r = super::sequence::serve(&cfg, &bus, &settings, &sender) => r,
        }
    };
    // A replaced binary: the round and checks in progress finish, then a restart
    // (hgl-ai#1136).
    let mut replaced = hgl_ai_bus::upgrade::watch_binary();
    let stop = hgl_ai_bus::upgrade::fired(&mut replaced);
    Box::pin(hgl_ai_bus::upgrade::until_stopped(
        hgl_ai_bus::upgrade::work(),
        serving,
        stop,
    ))
    .await
    .unwrap_or(Ok(hgl_ai_bus::upgrade::EXIT_RESTART))
}

async fn run_landing(ctx: &Ctx, cmd: Cmd) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let mut s = Settings::from_config(&cfg)?;
    let takes_lock = match &cmd {
        Cmd::Land(a) => !a.gate.dry_run && !cfg.github.landing_via_sudo,
        Cmd::MergeIfClean(g) => !g.dry_run && !cfg.github.landing_via_sudo,
        Cmd::ApproveAndMerge { .. } => true,
        _ => unreachable!("landing command"),
    };
    if takes_lock {
        s.landing_host_id = Some(crossing::landing_host_id(&cfg)?);
    }
    let audit = audit_gh(&cmd);
    let result = match cmd {
        Cmd::MergeIfClean(a) => {
            let gh = repo_gh(&cfg, &s, &a.repo, GhLaunch::Operator)?;
            Box::pin(crossing::run(
                ctx,
                &cfg,
                &s,
                &gh,
                crossing::Operation::Once(a),
            ))
            .await
        }
        Cmd::Land(a) => {
            let gh = repo_gh(&cfg, &s, &a.gate.repo, GhLaunch::Operator)?;
            Box::pin(crossing::run(
                ctx,
                &cfg,
                &s,
                &gh,
                crossing::Operation::Land(a),
            ))
            .await
        }
        Cmd::ApproveAndMerge {
            repo,
            pr,
            head,
            main,
        } => match Box::pin(crossing::receive(&cfg, &mut s, &repo, pr, &head, &main)).await {
            Ok(code) => Ok(code),
            Err(e) => {
                eprintln!("{}", land::status_line(&e.to_string()));
                Ok(super::exit_code_for(&e))
            }
        },
        _ => unreachable!("landing command"),
    };
    if recorded(&result, false)
        && let Some(a) = audit
    {
        super::audit::github(a.op, &a.repo, a.issue, a.head.as_deref());
    }
    result
}

async fn run_github(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let audit = audit_gh(&args.cmd);
    let result = Box::pin(run_github_inner(ctx, args)).await;
    if recorded(&result, false)
        && let Some(a) = audit
    {
        super::audit::github(a.op, &a.repo, a.issue, a.head.as_deref());
    }
    result
}

async fn run_github_inner(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    if let Cmd::Tap {
        cmd:
            TapCmd::Formula {
                version,
                checksums,
                repo,
                template,
                out,
            },
    } = args.cmd.as_ref()
    {
        return formula(
            version,
            checksums,
            repo,
            template.as_deref(),
            out.as_deref(),
        );
    }
    if let Cmd::Tap {
        cmd:
            TapCmd::Check {
                rendered,
                found,
                bottle,
                bottle_tag,
                anchor,
            },
    } = args.cmd.as_ref()
    {
        return tap_check(rendered, found, bottle.as_deref(), bottle_tag, anchor);
    }
    let cfg = ctx.load_config()?;
    let s = Settings::from_config(&cfg)?;
    // Train and release watch bypass repo_gh. Reject overrides before
    // authentication or opening a hub connection, even for read-only commands.
    match args.cmd.as_ref() {
        Cmd::Train {
            cmd:
                Some(
                    TrainCmd::Status { repo }
                    | TrainCmd::Drop { repo, .. }
                    | TrainCmd::Order { repo, .. },
                ),
            ..
        }
        | Cmd::Train {
            repo: Some(repo), ..
        } => s.ensure_not_tap(repo).map_err(lift)?,
        Cmd::Release {
            cmd: ReleaseCmd::Watch { repo, .. },
        } => s
            .ensure_not_tap(repo.as_deref().unwrap_or(&s.release.repo))
            .map_err(lift)?,
        _ => {}
    }
    if let Cmd::Labels {
        cmd: LabelsCmd::Show { repo, .. },
    } = args.cmd.as_ref()
    {
        anyhow::ensure!(s.repos.contains(repo), "expected a configured repository");
        let labels = s.work_labels(repo);
        let names =
            hgl_ai_config::WorkLabel::ALL.map(|kind| (kind.default_name(), labels.name(kind)));
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string(&std::collections::BTreeMap::from(names))?
            );
        } else {
            for (kind, name) in names {
                println!("{kind}\t{name}");
            }
        }
        return Ok(EXIT_OK);
    }
    if let Cmd::CheckTrainLocal { repo } = args.cmd.as_ref() {
        return Ok(if s.train_allowed(repo) {
            EXIT_OK
        } else {
            super::EXIT_NOT_READY
        });
    }
    if let Cmd::ReleaseStaleLand { repo, dry_run } = args.cmd.as_ref() {
        return crossing::release_stale(ctx, &cfg, repo, *dry_run).await;
    }
    if let Cmd::ReleaseStaleLocal { repo, dry_run } = args.cmd.as_ref() {
        return crossing::release_delegated(ctx, &cfg, repo, *dry_run).await;
    }
    let gh = match args.cmd.as_ref() {
        // A full or unread repository must refuse before any forge request.
        Cmd::PickWorker { .. } => GhCli::no_github(),
        // Bot requests use the owner's gh login, including when polling the queue.
        Cmd::Bot { .. } => GhCli {
            launch: GhLaunch::Operator,
            ..GhCli::default()
        },
        // The coordinator delivers durable alerts even when GitHub auth fails.
        Cmd::Coord { .. } => configured_gh(&cfg, GhLaunch::Unattended)?,
        // Landing preflight precedes even `gh auth status`.
        Cmd::Train { .. } | Cmd::Batch { .. } | Cmd::Pins { .. } => {
            configured_gh(&cfg, GhLaunch::Operator)?
        }
        // The repository's own credential; the GitHub sign-in is checked only where GitHub
        // is asked (hgl-ai#1220).
        cmd => match cmd.repo() {
            Some(repo) => repo_gh_checked(&cfg, &s, repo, GhLaunch::Operator).await?,
            None => gh_client(&cfg, GhLaunch::Operator).await?,
        },
    };
    match *args.cmd {
        Cmd::Labels {
            cmd: LabelsCmd::Show { .. },
        } => unreachable!("handled before GitHub authentication"),
        Cmd::Pr { .. } => unreachable!("handled before GitHub authentication"),
        Cmd::Labels {
            cmd: LabelsCmd::Migrate { repo, apply, .. },
        } => {
            let plan = hgl_ai_gh::labels::migrate(&gh, &s, &repo, apply)
                .await
                .map_err(lift)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&plan)?);
            } else if plan.is_empty() {
                println!("No legacy labels to rename.");
            } else {
                let action = if apply { "renamed" } else { "would rename" };
                for rename in plan {
                    println!("{action} {} -> {}", rename.from, rename.to);
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::PickWorker { repo, issue, .. } => {
            let bus = Bus::connect(&cfg).await?;
            let dispatch = hgl_ai_gh::cap::Dispatch::new(&s, &bus, GhLaunch::Operator);
            let result = hgl_ai_gh::routing::worker::recommend_with(
                &dispatch.adapters(),
                &bus,
                &cfg,
                &s,
                &repo,
                issue,
            )
            .await
            .map_err(lift)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                if let Some(cap) = &result.cap {
                    println!("{cap}");
                }
                for why in result.candidates.iter().filter_map(|c| c.holds.as_ref()) {
                    println!("{why}");
                }
                if let Some(seat) = &result.seat {
                    println!(
                        "{seat}: {} (snapshot; recheck before assigning)",
                        result.reason
                    );
                } else if result.reason.starts_with("cap ") {
                    println!("{}", result.reason);
                } else {
                    println!("none: {}", result.reason);
                }
            }
            Ok(if result.seat.is_some() { EXIT_OK } else { 3 })
        }
        Cmd::Bot {
            cmd:
                BotCmd::Run {
                    once,
                    interval,
                    dry_run,
                },
        } => {
            if interval.is_zero() {
                anyhow::bail!("interval must be positive");
            }
            if s.review_bot.is_empty() {
                return Ok(EXIT_OK);
            }
            let bus = Bus::connect(&cfg).await?;
            loop {
                let results = match hgl_ai_gh::bot_request::pass(&gh, &s, &bus, dry_run).await {
                    Ok(results) => results,
                    Err(hgl_ai_gh::Error::Locked(_)) if !once => {
                        eprintln!("bot requests deferred while GitHub is on hold");
                        tokio::time::sleep(interval).await;
                        continue;
                    }
                    Err(e) => return Err(bot_error(e)),
                };
                let mut failed = false;
                for (repo, pr, head, result) in results {
                    match result {
                        Ok(hgl_ai_gh::bot_request::Request::Needed) => {
                            println!("would request bot review of {repo}#{pr} at {head}")
                        }
                        Ok(
                            hgl_ai_gh::bot_request::Request::Recorded(_)
                            | hgl_ai_gh::bot_request::Request::Already,
                        ) => println!("{repo}#{pr} at {head}: already requested or reviewed"),
                        Ok(hgl_ai_gh::bot_request::Request::Posted) => {
                            println!("{repo}#{pr} at {head}: requested bot review")
                        }
                        Ok(hgl_ai_gh::bot_request::Request::Refused(_)) => {
                            println!("{repo}#{pr}: request refused because the PR changed")
                        }
                        Err(_) => {
                            eprintln!("{repo}#{pr}: bot request failed");
                            failed = true;
                        }
                    }
                }
                if once {
                    return if failed {
                        Err(NotReady("one or more bot requests failed".into()).into())
                    } else {
                        Ok(EXIT_OK)
                    };
                }
                tokio::time::sleep(interval).await;
            }
        }
        Cmd::Bot {
            cmd:
                BotCmd::Request {
                    repo,
                    pr,
                    head,
                    dry_run,
                },
        } => {
            use hgl_ai_gh::bot_request::{self, Request};
            if s.review_bot.is_empty() {
                return Err(NotReady("review bot is disabled".into()).into());
            }
            let outcome = if dry_run {
                bot_request::verify_owner(&gh, &s, &repo)
                    .await
                    .map_err(bot_error)?;
                bot_request::check(&ReadOnly(gh), &s, &repo, pr, &head)
                    .await
                    .map_err(bot_error)?
            } else {
                let bus = Bus::connect(&cfg).await?;
                bot_request::request(&gh, &s, &bus, &repo, pr, &head)
                    .await
                    .map_err(bot_error)?
            };
            match outcome {
                Request::Needed => println!("would request bot review of {repo}#{pr} at {head}"),
                Request::Already | Request::Recorded(_) => {
                    println!("{repo}#{pr} at {head}: already requested or reviewed")
                }
                Request::Posted => println!("{repo}#{pr} at {head}: requested bot review"),
                Request::Refused(reason) => return Err(NotReady(reason).into()),
            }
            Ok(EXIT_OK)
        }
        Cmd::Precheck(a) => {
            let bus = Bus::connect(&cfg).await?;
            let r = hgl_ai_gh::precheck::evaluate(&ReadOnly(gh), &s, &bus, &a.repo, a.pr, &a.head)
                .await
                .map_err(lift)?;
            println!("{}", serde_json::to_string(&r)?);
            Ok(if r.findings.is_empty() { EXIT_OK } else { 3 })
        }
        Cmd::Tier(a) => {
            let r = tier::evaluate(&ReadOnly(gh), &s, &a.repo, a.pr, &a.head)
                .await
                .map_err(lift)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                println!("{} #{} at {} tier-{}", a.repo, a.pr, r.head, r.tier);
                for path in r.paths {
                    println!("  {path:?}");
                }
                if r.risk_high {
                    println!("  risk-high on the PR or an associated issue");
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Coord {
            cmd:
                CoordCmd::Run {
                    once,
                    dry_run,
                    interval,
                },
        } => {
            let mut interval = interval.unwrap_or(s.coord_interval);
            if interval < coord::MIN_INTERVAL {
                eprintln!("interval {interval:?} is below the 5 minute minimum; using 5m");
                interval = coord::MIN_INTERVAL;
            }
            let o = coord::CoordOpts {
                once,
                dry_run,
                interval,
            };
            let mut out = hgl_ai_output::stdout();
            if dry_run {
                Box::pin(coord::run(&ReadOnly(gh), &s, None, &o, &mut out))
                    .await
                    .map_err(lift)?;
            } else {
                let bus = Bus::connect(&cfg).await?;
                let judgement = super::precheck::judgement::Coordinator::new(&cfg)?;
                let round = Box::pin(coord::run_with_hook(
                    &gh,
                    &s,
                    Some(&bus),
                    &o,
                    &mut out,
                    &judgement,
                    || coordinator_train_round(ctx, &cfg, &s, &gh, &bus),
                ));
                if once {
                    round.await.map_err(lift)?;
                    judgement.shadow_pass(&gh, &bus, &s).await?;
                    let sender = gate_builds(&cfg)?.sender.clone();
                    let ports = AtReady {
                        gh: &gh,
                        s: &s,
                        ahead: Default::default(),
                    };
                    if let Err(e) = at_ready::look(&ports, &bus, &s, &sender, &at_ready::Wall).await
                    {
                        tracing::warn!("gate builds at Ready: {e}");
                    }
                    let seats = SeatGates::new(&gh, &s, sender.clone());
                    if let Err(e) =
                        seat_gate::look(&bus, &seats, chrono::Utc::now().timestamp()).await
                    {
                        tracing::warn!("seat gate asks: {e}");
                    }
                } else {
                    // Beside the rounds, every few seconds: each task's last note, and each
                    // Ready's gate builds (hgl-ai#1741).
                    let sender = gate_builds(&cfg)?.sender.clone();
                    let ports = AtReady {
                        gh: &gh,
                        s: &s,
                        ahead: Default::default(),
                    };
                    let seats = SeatGates::new(&gh, &s, sender.clone());
                    let routing = hgl_ai_gh::routing::Coordinator::new(&gh, &s, &bus, &judgement);
                    let notes_read = tokio::sync::Notify::new();
                    tokio::select! {
                        r = seat_gate::serve(&bus, &seats) => r.map_err(lift)?,
                        r = round => r.map_err(lift)?,
                        () = hgl_ai_gh::tasks::run(&bus, &notes_read) => {}
                        () = judgement.shadow_worker(&gh,&bus,&s) => {}
                        () = Box::pin(routing.watch_readys(&notes_read)) => {}
                        () = at_ready::watch(&ports, &bus, &s, &sender) => {}
                    }
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::ReleaseStaleLand { .. }
        | Cmd::ReleaseStaleLocal { .. }
        | Cmd::CheckTrainLocal { .. } => {
            unreachable!("handled before GitHub auth")
        }
        Cmd::Batch { dry_run, cmd } => {
            let me = std::env::var("HGL_AI_SEAT").ok();
            if !dry_run && me.as_deref() != Some(s.controller.as_str()) {
                return Err(NotReady("batch writes require the controller seat".into()).into());
            }
            let bus = Bus::connect(&cfg).await?;
            let (repo, batch) = if dry_run {
                cmd.run(&ReadOnly(gh), &s, &bus, true).await
            } else {
                cmd.run(&gh, &s, &bus, false).await
            }?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "dry_run": dry_run, "batch": batch.id, "repo": repo,
                        "main": batch.main, "tip": batch.tip, "members": batch.members,
                        "draft_pr": batch.draft_pr, "omitted": batch.omitted,
                        "carry_candidate": batch.carry_candidate(),
                        "reviewer_families": batch.reviewer_families,
                        "small": batch.small.iter().map(|(pr, lines)| serde_json::json!({"pr": pr, "lines": lines})).collect::<Vec<_>>(),
                    })
                );
            } else {
                let draft = batch
                    .draft_pr
                    .map(|pr| format!(" draft #{pr}"))
                    .unwrap_or_default();
                let prefix = if dry_run { "would prepare " } else { "" };
                println!(
                    "{prefix}{}{draft} at {} from {}",
                    batch.title(),
                    batch.tip,
                    batch.main
                );
                if !batch.omitted.is_empty() {
                    println!("omitted PRs {:?}", batch.omitted);
                }
                if !batch.dropped.is_empty() {
                    if batch.carry_candidate() {
                        println!("clean verdicts can carry after CI passes on this tip");
                    } else {
                        println!("a fresh review or another drop is required for this tip");
                    }
                }
                let families = batch
                    .reviewer_families
                    .iter()
                    .map(|f| f.as_str())
                    .collect::<Vec<_>>();
                println!("independent reviewer families {}", families.join(", "));
                for line in batch.small_notes() {
                    println!("{line}");
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Land(_) | Cmd::MergeIfClean(_) | Cmd::ApproveAndMerge { .. } => {
            unreachable!("dispatched as landing commands")
        }
        Cmd::Train { repo, dry_run, cmd } => {
            if repo.is_some() && cmd.is_some() {
                anyhow::bail!("give a repository or train subcommand, not both");
            }
            let bus = Bus::connect(&cfg).await?;
            match cmd {
                None => {
                    let repo = repo
                        .ok_or_else(|| anyhow::anyhow!("give a repository or train subcommand"))?;
                    let url = cfg.github.clone_url_for(&repo);
                    let mut s = s;
                    let pass = if dry_run {
                        hgl_ai_gh::train::step(
                            &ReadOnly(gh.clone()),
                            &s,
                            &bus,
                            &repo,
                            &url,
                            true,
                            None,
                        )
                        .await
                    } else {
                        s.landing_host_id = Some(crossing::landing_host_id(&cfg)?);
                        let builds = gate_builds(&cfg)?;
                        hgl_ai_gh::train::step(&gh, &s, &bus, &repo, &url, false, Some(&builds))
                            .await
                    }
                    .map_err(train_error)?;
                    if pass.lines.is_empty() && pass.front.is_none() {
                        println!("{repo}: train is empty");
                    }
                    for line in pass.lines {
                        println!("{line}");
                    }
                    if let Some(front) = pass.front {
                        return Box::pin(crossing::run(
                            ctx,
                            &cfg,
                            &s,
                            &gh,
                            crossing::Operation::TrainFront(front),
                        ))
                        .await;
                    }
                }
                Some(TrainCmd::Status { repo }) => {
                    use tracing::Instrument;
                    let lines = Box::pin(hgl_ai_gh::train::status(&ReadOnly(gh), &s, &bus, &repo))
                        .instrument(
                            tracing::info_span!(target: "hgl_ai_gh::budget", "train_status", repo),
                        )
                        .await
                        .map_err(train_error)?;
                    if lines.is_empty() {
                        println!("{repo}: train is empty");
                    }
                    for line in lines {
                        println!("{line}");
                    }
                }
                Some(TrainCmd::Drop { repo, pr }) => {
                    let url = cfg.github.clone_url_for(&repo);
                    let dropped = if dry_run {
                        hgl_ai_gh::train::drop_car(&ReadOnly(gh), &s, &bus, &repo, pr, &url, true)
                            .await
                    } else {
                        let mut s = s;
                        s.landing_host_id = Some(crossing::landing_host_id(&cfg)?);
                        hgl_ai_gh::train::drop_car(&gh, &s, &bus, &repo, pr, &url, false).await
                    }
                    .map_err(train_error)?;
                    if !dropped {
                        return Err(NotReady(format!("{repo}#{pr} is not in the train")).into());
                    }
                    println!(
                        "{} {repo}#{pr}; following cars require rebuild",
                        if dry_run { "would drop" } else { "dropped" }
                    );
                }
                Some(TrainCmd::Order { repo, cmd }) => {
                    use hgl_ai_gh::train::{OrderEdit, edit_order, preferred_order};
                    let order = match cmd {
                        OrderCmd::Show => preferred_order(&bus, &repo).await.map_err(lift)?,
                        _ if dry_run => anyhow::bail!("order edits do not support dry-run"),
                        OrderCmd::Set { prs } => {
                            edit_order(&gh, &s, &bus, &repo, OrderEdit::Set(prs))
                                .await
                                .map_err(lift)?
                        }
                        OrderCmd::Move { pr, before } => {
                            edit_order(&gh, &s, &bus, &repo, OrderEdit::Move { pr, before })
                                .await
                                .map_err(lift)?
                        }
                        OrderCmd::Remove { pr } => {
                            edit_order(&gh, &s, &bus, &repo, OrderEdit::Remove(pr))
                                .await
                                .map_err(lift)?
                        }
                    };
                    println!(
                        "{}",
                        order
                            .iter()
                            .map(u64::to_string)
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Pins {
            cmd:
                PinsCmd::Sync {
                    what,
                    trailer,
                    footer,
                    timeout,
                    interval,
                    dry_run,
                },
        } => {
            let o = pins::PinOpts {
                what,
                trailer,
                footer,
                timeout,
                interval,
            };
            let r = if dry_run {
                // Read only: the hub for pin landings left unfinished after their merge.
                let bus = dry_run_bus(&cfg, "unfinished pin landings are").await;
                pins::sync(&ReadOnly(gh), &s, bus.as_ref(), &o, true).await
            } else {
                let bus = Bus::connect(&cfg).await?;
                pins::sync(&gh, &s, Some(&bus), &o, false).await
            }
            .map_err(lift)?;
            if !r.ok() {
                return Err(NotReady(r.line()).into());
            }
            println!("{}", r.line());
            Ok(EXIT_OK)
        }
        Cmd::Bump(_)
        | Cmd::ReleaseBack(_)
        | Cmd::ReleaseBackWatch { .. }
        | Cmd::ReleaseBackFleetToken { .. }
        | Cmd::Release {
            cmd: ReleaseCmd::Import(_) | ReleaseCmd::Publish(_) | ReleaseCmd::Supersede(_),
        } => {
            unreachable!("release planning command")
        }
        Cmd::Release {
            cmd:
                ReleaseCmd::Watch {
                    sha,
                    repo,
                    event,
                    timeout,
                    interval,
                    lock_wait,
                    dry_run,
                },
        } => {
            let o = release::WatchOpts {
                repo: repo.unwrap_or_else(|| s.release.repo.clone()),
                event: event.unwrap_or_else(|| s.release.event.clone()),
                timeout: timeout.unwrap_or(s.release_timeout),
                interval,
                lock_wait,
                dry_run,
            };
            let (text, green) = if dry_run {
                release::watch(&ReadOnly(gh), &s, None, &lock::HubLocks, &sha, &o).await
            } else {
                let bus = Bus::connect(&cfg).await?;
                release::watch(&gh, &s, Some(&bus), &lock::HubLocks, &sha, &o).await
            }
            .map_err(lift)?;
            print!("{text}");
            if green {
                Ok(EXIT_OK)
            } else {
                Err(NotReady(release::verdict_line(false, &sha)).into())
            }
        }
        Cmd::Tap { .. } => unreachable!("handled before the configuration is read"),
        Cmd::Approve(a) => verdict(&cfg, &s, gh, a, hgl_ai_proto::Kind::Approved).await,
        Cmd::Sendback(a) => verdict(&cfg, &s, gh, a, hgl_ai_proto::Kind::Sendback).await,
        Cmd::Signoff(a) => signoff(&cfg, &s, gh, a).await,
    }
}

async fn signoff(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: GhCli,
    a: SignoffArgs,
) -> anyhow::Result<i32> {
    let caller = std::env::var("HGL_AI_SEAT").unwrap_or_default();
    let seat = cfg
        .seat(&caller)
        .filter(|seat| seat.role == hgl_ai_proto::Role::Architect)
        .ok_or_else(|| NotReady("sign-off requires the architect role".into()))?;
    let read = |reader: &mut dyn std::io::Read| {
        super::note::read_bounded(reader, "sign-off body", 32 * 1024)
    };
    let evidence = if a.body_file.as_os_str() == "-" {
        read(&mut std::io::stdin().lock())?
    } else {
        read(&mut std::fs::File::open(a.body_file)?)?
    };
    let bus = Bus::connect(cfg).await?;
    let request = verdict::SignoffRequest {
        repo: &a.repo,
        pr: a.pr,
        head: &a.head,
        seat: &seat.name,
        evidence: &evidence,
        dry_run: a.dry_run,
    };
    match verdict::signoff(&gh, s, &bus, request)
        .await
        .map_err(lift)?
    {
        verdict::VerdictOutcome::Sent(line) | verdict::VerdictOutcome::Would(line) => {
            println!("{line}");
            Ok(EXIT_OK)
        }
        verdict::VerdictOutcome::Refused(line) => Err(NotReady(line).into()),
    }
}

async fn verdict(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: GhCli,
    a: VerdictArgs,
    kind: hgl_ai_proto::Kind,
) -> anyhow::Result<i32> {
    let o = verdict::VerdictOpts {
        kind,
        to: a.to.clone(),
        issue: a.issue,
        body: a.body()?,
        class: a.class,
        comment: !a.no_comment,
        dry_run: a.dry_run,
    };
    let r = if a.dry_run {
        verdict::verdict(&ReadOnly(gh), s, None, &a.repo, a.pr, &a.head, &o).await
    } else {
        let bus = Bus::connect(cfg).await?;
        verdict::verdict(&gh, s, Some(&bus), &a.repo, a.pr, &a.head, &o).await
    }
    .map_err(lift)?;
    match r {
        verdict::VerdictOutcome::Sent(l) | verdict::VerdictOutcome::Would(l) => {
            println!("{l}");
            Ok(EXIT_OK)
        }
        verdict::VerdictOutcome::Refused(l) => Err(NotReady(l).into()),
    }
}

/// Print a gate's result; a gate that is not satisfied is exit 3 with its line.
fn report(ctx: &Ctx, l: Landing) -> anyhow::Result<i32> {
    let o = &l.outcome;
    if ctx.json {
        let mut v = o.to_json();
        v["after"] = serde_json::json!(l.after);
        println!("{v}");
    } else if o.satisfied() {
        println!("{}", o.line);
        for a in &l.after {
            println!("  {a}");
        }
    }
    if o.satisfied() {
        Ok(EXIT_OK)
    } else {
        Err(NotReady(not_ready_line(&l, ctx.json)).into())
    }
}

/// The line of a gate that is not satisfied (exit 3). A `PARTIAL` also gives, outside
/// `--json` (where `after` holds them), the lines of the steps done before the one that
/// failed and what the retry still owes.
fn not_ready_line(l: &Landing, json: bool) -> String {
    let o = &l.outcome;
    match o.kind() {
        Kind::Updated => format!("{} (CI runs on the update first)", o.line),
        Kind::Partial if !json => std::iter::once(o.line.clone())
            .chain(l.after.iter().map(|a| format!("  {a}")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => o.line.clone(),
    }
}

fn formula(
    version: &str,
    checksums: &std::path::Path,
    repo: &str,
    template: Option<&std::path::Path>,
    out: Option<&std::path::Path>,
) -> anyhow::Result<i32> {
    let tmpl = match template {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", p.display()))?,
        None => tap::TEMPLATE.to_string(),
    };
    let sums = tap::read_checksums(checksums, version)?;
    let text = tap::render_formula(&tmpl, repo, version, &sums)?;
    match out {
        Some(p) => {
            std::fs::write(p, text).map_err(|e| anyhow::anyhow!("writing {}: {e}", p.display()))?
        }
        None => print!("{text}"),
    }
    Ok(EXIT_OK)
}

fn tap_check(
    rendered: &std::path::Path,
    found: &std::path::Path,
    bottle: Option<&std::path::Path>,
    bottle_tag: &str,
    anchor: &str,
) -> anyhow::Result<i32> {
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p).map_err(|e| anyhow::anyhow!("reading {}: {e}", p.display()))
    };
    let sha = match bottle {
        Some(p) => {
            Some(tap::sha256_hex(&std::fs::read(p).map_err(|e| {
                anyhow::anyhow!("reading {}: {e}", p.display())
            })?))
        }
        None => None,
    };
    let state = tap::check_formula(
        &read(rendered)?,
        &read(found)?,
        anchor,
        bottle_tag,
        sha.as_deref(),
    )?;
    println!(
        "{}",
        match state {
            tap::TapFormula::Exact => "exact",
            tap::TapFormula::Stanza => "stanza",
        }
    );
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tap_overrides_fail_before_authentication_or_hub_access() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.tap.repo = "packages".into();
        cfg.save(&path).unwrap();
        let ctx = Ctx {
            config_path: Some(path),
            json: false,
        };
        for command in [
            "train packages",
            "train status Packages",
            "train drop packages 7",
            "train order packages show",
            "train order packages set 7",
            "release watch SHA --repo packages --dry-run",
            "bump packages --dry-run",
        ] {
            let argv = ["hgl-ai", "gh"]
                .into_iter()
                .chain(command.split_whitespace());
            let crate::Command::Gh(args) = crate::Cli::try_parse_from(argv).unwrap().command else {
                unreachable!()
            };
            let err = run(&ctx, args).await.unwrap_err();
            assert!(
                err.to_string().contains("publication target"),
                "{command}: {err:#}"
            );
        }
    }

    /// A fleet of `alpha` on Forgejo and `beta` on GitHub (hgl-ai#1220).
    fn mixed_fleet(
        github_token: &Path,
        github_profile_token: Option<&Path>,
    ) -> hgl_ai_config::Config {
        let mut cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "github"
[forge.profiles.github]
provider = "github"
owner = "acme"
web_base = "https://github.com"
api_base = "https://api.github.com"
clone_url = "https://github.com/{owner}/{repo}.git"
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
[forge.repos.alpha]
profile = "local"
[github]
repos = ["alpha", "beta"]
branch_prefix = "codex/"
wrapper = "beta"
[github.profile_tokens]
local = "/nonexistent/local.token"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        cfg.github.token_file = Some(github_token.display().to_string());
        if let Some(file) = github_profile_token {
            cfg.github
                .profile_tokens
                .insert("github".into(), file.display().to_string());
        }
        cfg
    }

    fn secret(dir: &Path, name: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    /// A `gh` that is signed in nowhere.
    struct SignedOut;

    impl hgl_ai_gh::exec::Gh for SignedOut {
        async fn exec(
            &self,
            _args: Vec<String>,
            _stdin: Option<Vec<u8>>,
        ) -> hgl_ai_gh::Result<hgl_ai_gh::exec::Output> {
            Ok(hgl_ai_gh::exec::Output {
                ok: false,
                stdout: String::new(),
                stderr: "You are not logged into any GitHub hosts. To log in, run: gh auth login"
                    .into(),
            })
        }
    }

    /// A `gh` that cannot be run.
    struct Missing;

    impl hgl_ai_gh::exec::Gh for Missing {
        async fn exec(
            &self,
            _args: Vec<String>,
            _stdin: Option<Vec<u8>>,
        ) -> hgl_ai_gh::Result<hgl_ai_gh::exec::Output> {
            Err(hgl_ai_gh::Error::Invalid("no such file".into()))
        }
    }

    /// [`repo_gh_checked`]'s sign-in check with `gh`.
    async fn signed_in(
        cfg: &hgl_ai_config::Config,
        s: &Settings,
        repo: &str,
        gh: &impl hgl_ai_gh::exec::Gh,
    ) -> anyhow::Result<()> {
        if !s.github_serves(repo) {
            return Ok(());
        }
        let host = github_host(s, repo)?;
        hgl_ai_gh::exec::check_auth_on(gh, &host)
            .await
            .map_err(|e| sign_in_refused(cfg, repo, e))
    }

    /// hgl-ai#1894: with no `[forge]` table a repository resolves to GitHub by default. A
    /// refusal keeps its own cause and remedy (signed out, or `gh` not runnable) and names
    /// the table as a possible cause. With the table, a repository it sends to GitHub is
    /// refused as before, and one on another forge asks `gh` nothing.
    #[tokio::test]
    async fn a_sign_in_refusal_keeps_its_remedy_and_names_a_missing_forge_table() {
        let dir = tempfile::tempdir().unwrap();
        let fleet = secret(dir.path(), "fleet.token", "fleet-gh");
        let mut legacy = hgl_ai_config::Config::new("test");
        assert!(legacy.forge.is_none());
        legacy.github.repos = vec!["alpha".into()];
        legacy.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        let s = Settings::from_config(&legacy).unwrap();
        let e = signed_in(&legacy, &s, "alpha", &SignedOut)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("is not signed in to github.com"), "{e}");
        assert!(e.contains("gh auth login"), "{e}");
        assert!(e.contains("no `[forge]` table"), "{e}");
        assert!(e.contains("if another forge serves alpha"), "{e}");
        let e = signed_in(&legacy, &s, "alpha", &Missing)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot run the GitHub CLI"), "{e}");
        assert!(!e.contains("not signed in"), "{e}");
        assert!(e.contains("no `[forge]` table"), "{e}");

        let cfg = mixed_fleet(&fleet, None);
        let s = Settings::from_config(&cfg).unwrap();
        let e = signed_in(&cfg, &s, "beta", &SignedOut)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("gh auth login"), "{e}");
        assert!(!e.contains("[forge]"), "{e}");
        signed_in(&cfg, &s, "alpha", &SignedOut).await.unwrap();
    }

    #[test]
    fn a_repository_command_carries_only_its_own_credential() {
        let dir = tempfile::tempdir().unwrap();
        // A Forgejo repository opens no GitHub file: a missing one does not stop it, and its
        // executor refuses every `gh` run.
        let missing = dir.path().join("missing.token");
        let cfg = mixed_fleet(&missing, None);
        let s = Settings::from_config(&cfg).unwrap();
        let alpha = repo_gh(&cfg, &s, "alpha", GhLaunch::Operator).unwrap();
        assert!(alpha.token.is_none() && alpha.merge_token_file.is_none());
        assert!(matches!(alpha.launch, GhLaunch::NoGithub));
        assert!(repo_gh(&cfg, &s, "beta", GhLaunch::Operator).is_err());

        // A GitHub repository: its profile token, else `[github] token_file`.
        let fleet = secret(dir.path(), "fleet.token", "fleet-gh");
        let cfg = mixed_fleet(&fleet, None);
        let s = Settings::from_config(&cfg).unwrap();
        let beta = repo_gh(&cfg, &s, "beta", GhLaunch::Operator).unwrap();
        assert_eq!(beta.token.as_deref(), Some("fleet-gh"));
        assert!(repo_gh(&cfg, &s, &s.tap.repo, GhLaunch::Operator).is_err());
        let own = secret(dir.path(), "own.token", "profile-gh");
        let cfg = mixed_fleet(&fleet, Some(&own));
        let s = Settings::from_config(&cfg).unwrap();
        let beta = repo_gh(&cfg, &s, "beta", GhLaunch::Operator).unwrap();
        assert_eq!(beta.token.as_deref(), Some("profile-gh"));
        assert_eq!(beta.token_host.as_deref(), Some("github.com"));
        assert!(matches!(beta.launch, GhLaunch::Operator));
    }

    #[test]
    fn a_second_github_host_binds_the_profile_token_and_its_sign_in_check() {
        let dir = tempfile::tempdir().unwrap();
        let own = secret(dir.path(), "ghe.token", "ghe-token");
        let mut cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "ghe"
[forge.profiles.ghe]
provider = "github"
owner = "acme"
web_base = "https://ghe.example"
api_base = "https://ghe.example/api/v3"
clone_url = "https://ghe.example/{owner}/{repo}.git"
[github]
repos = ["beta"]
branch_prefix = "codex/"
wrapper = "beta"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        cfg.github
            .profile_tokens
            .insert("ghe".into(), own.display().to_string());
        let s = Settings::from_config(&cfg).unwrap();
        assert_eq!(github_host(&s, "beta").unwrap(), "ghe.example");
        let beta = repo_gh(&cfg, &s, "beta", GhLaunch::Operator).unwrap();
        assert_eq!(beta.token.as_deref(), Some("ghe-token"));
        assert_eq!(beta.token_host.as_deref(), Some("ghe.example"));
    }

    #[test]
    fn coordinator_train_holder_identifies_client_with_delegated_landing() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.paths.data_dir = dir.path().to_string_lossy().into_owned();
        for delegated in [false, true] {
            cfg.github.landing_via_sudo = delegated;
            let settings = Settings::from_config(&cfg).unwrap();
            let settings = coordinator_train_settings(&cfg, &settings).unwrap();
            let id = crossing::landing_host_id(&cfg).unwrap();
            assert_eq!(settings.landing_host_id.as_deref(), Some(id.as_str()));
            assert!(hgl_ai_gh::lock::holder(&settings, "train").ends_with(&format!(") id {id}")));
        }
    }

    #[test]
    fn coordinator_train_requires_both_repository_opt_ins() {
        let mut default_cfg = hgl_ai_config::Config::new("test");
        default_cfg.github.repos.push("hgl-ai".into());
        let default = Settings::from_config(&default_cfg).unwrap();
        assert!(default.train_allowed("hgl-ai"));
        assert!(!default.coordinator_lands("hgl-ai"));
        assert!(!coordinator_train_repos(&default).any(|repo| repo == "hgl-ai"));
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
        cfg.github.gate.clear();
        cfg.github.gate.entry("alpha".into()).or_default().train = true;
        cfg.github
            .gate
            .entry("beta".into())
            .or_default()
            .coordinator_lands = true;
        let both = cfg.github.gate.entry("gamma".into()).or_default();
        both.train = true;
        both.coordinator_lands = true;
        let settings = Settings::from_config(&cfg).unwrap();
        assert!(settings.train_allowed("alpha"));
        assert_eq!(
            coordinator_train_repos(&settings).collect::<Vec<_>>(),
            ["gamma"]
        );
    }

    #[test]
    fn batch_hold_is_not_ready_and_reports_until() {
        let error = batch_error(hgl_ai_gh::Error::Held {
            until: "2026-11-30T00:00:00Z".into(),
            before: "batch operation".into(),
        });
        assert_eq!(
            error.downcast_ref::<NotReady>().unwrap().0,
            "hold until 2026-11-30T00:00:00Z; stopped before batch operation"
        );
    }

    #[test]
    fn batch_inherits_global_json_and_dry_run_reaches_subcommand() {
        use clap::Parser;
        let member = format!("1@{}", "a".repeat(40));
        for args in [
            vec![
                "test",
                "--json",
                "gh",
                "batch",
                "--dry-run",
                "drop",
                "hgl-ai",
                "1",
                &member,
            ],
            vec![
                "test",
                "gh",
                "batch",
                "drop",
                "hgl-ai",
                "1",
                &member,
                "--json",
                "--dry-run",
            ],
        ] {
            let parsed = crate::Cli::try_parse_from(args).unwrap();
            assert!(parsed.json);
            let crate::Command::Gh(args) = parsed.command else {
                panic!("expected a GitHub command")
            };
            assert!(matches!(
                *args.cmd,
                Cmd::Batch {
                    dry_run: true,
                    cmd: BatchCmd::Drop { .. }
                }
            ));
        }
    }

    #[test]
    fn wrapped_hub_disconnect_maps_to_exit_ten() {
        let error = hgl_ai_bus::BusError::Unreachable {
            url: "hub".into(),
            reason: "offline".into(),
        };
        let lifted = lift(hgl_ai_gh::Error::Bus(error));
        assert_eq!(
            crate::cmd::exit_code_for(&lifted),
            crate::cmd::EXIT_UNREACHABLE
        );
    }

    #[test]
    fn train_order_errors_keep_retry_and_hub_exit_codes() {
        let locked = lift(hgl_ai_gh::Error::Locked("busy".into()));
        assert_eq!(crate::cmd::exit_code_for(&locked), 3);
        let unreachable = lift(hgl_ai_gh::Error::Bus(hgl_ai_bus::BusError::Unreachable {
            url: "hub".into(),
            reason: "offline".into(),
        }));
        assert_eq!(crate::cmd::exit_code_for(&unreachable), 10);
    }

    #[test]
    fn train_dry_run_applies_before_and_after_subcommands() {
        use clap::Parser;
        #[derive(Parser)]
        struct Root {
            #[command(flatten)]
            args: Args,
        }
        for argv in [
            vec!["test", "train", "--dry-run", "drop", "alpha", "7"],
            vec!["test", "train", "drop", "alpha", "7", "--dry-run"],
        ] {
            let parsed = Root::try_parse_from(argv).unwrap();
            assert!(matches!(
                *parsed.args.cmd,
                Cmd::Train {
                    dry_run: true,
                    cmd: Some(TrainCmd::Drop { .. }),
                    ..
                }
            ));
        }
        let parsed = Root::try_parse_from(["test", "train", "alpha", "--dry-run"]).unwrap();
        assert!(matches!(
            *parsed.args.cmd,
            Cmd::Train {
                dry_run: true,
                cmd: None,
                ..
            }
        ));
        assert!(Root::try_parse_from(["test", "train", "status", "alpha", "--dry-run"]).is_ok());
    }

    #[test]
    fn train_order_commands_parse_owner_syntax() {
        use clap::Parser;
        #[derive(Parser)]
        struct Root {
            #[command(flatten)]
            args: Args,
        }
        for args in [
            vec!["test", "train", "order", "alpha", "show"],
            vec!["test", "train", "order", "alpha", "set", "3", "7"],
            vec![
                "test", "train", "order", "alpha", "move", "7", "--before", "3",
            ],
            vec!["test", "train", "order", "alpha", "remove", "7"],
        ] {
            let parsed = Root::try_parse_from(args).unwrap();
            assert!(matches!(
                *parsed.args.cmd,
                Cmd::Train {
                    cmd: Some(TrainCmd::Order { .. }),
                    ..
                }
            ));
        }
    }

    #[test]
    fn train_error_does_not_echo_untrusted_command_or_log() {
        let error = hgl_ai_gh::Error::Command {
            args: "branch-secret".into(),
            msg: "log-secret\nother-secret".into(),
            http_status: None,
        };
        let shown = train_error(error).to_string();
        assert!(!shown.contains("secret"));
        assert!(shown.len() < 200);
    }

    #[test]
    fn train_error_surfaces_classified_reason_safely() {
        let cases = [
            (
                hgl_ai_gh::Error::Train(hgl_ai_gh::train::ClassifiedError::for_pr(
                    "reset",
                    1962,
                    "no push access",
                )),
                "reset of #1962 refused: no push access",
            ),
            (
                hgl_ai_gh::Error::Train(hgl_ai_gh::train::ClassifiedError::for_pr(
                    "reset",
                    1962,
                    "lease mismatch",
                )),
                "reset of #1962 refused: lease mismatch",
            ),
            (
                hgl_ai_gh::Error::Train(hgl_ai_gh::train::ClassifiedError::for_pr(
                    "reset",
                    1962,
                    "workflow scope required",
                )),
                "reset of #1962 refused: workflow scope required",
            ),
            (
                hgl_ai_gh::Error::RateLimited("secret-body".into()),
                "train operation failed: GitHub API rate limit reached",
            ),
            (
                hgl_ai_gh::Error::Auth("secret-token".into()),
                "train operation failed: GitHub authentication failed",
            ),
        ];
        for (error, expected) in cases {
            let shown = train_error(error).to_string();
            assert_eq!(shown, expected);
            assert!(!shown.contains("secret"));
        }
    }

    /// hgl-ai#133: a `PARTIAL` at the command line keeps the lines of the steps done.
    #[test]
    fn a_partial_keeps_its_lines() {
        let outcome = hgl_ai_gh::gate::Outcome::new(
            Kind::Partial,
            "alpha #7 is merged at 01e99ea5, but the comment is not done (x); run the same command again to finish PARTIAL".into(),
            false,
            "",
        );
        let l = Landing {
            outcome,
            after: vec!["recorded alpha #7".into(), "the pins are not raised".into()],
        };
        assert_eq!(
            not_ready_line(&l, false),
            format!(
                "{}\n  recorded alpha #7\n  the pins are not raised",
                l.outcome.line
            )
        );
        assert_eq!(
            not_ready_line(&l, true),
            l.outcome.line,
            "--json has `after`"
        );
    }

    /// hgl-ai#728 r13: a dry run writes nothing, so it earns no turn-record action.
    #[test]
    fn only_a_dispatched_write_is_recorded() {
        assert!(recorded(&Ok(EXIT_OK), false));
        assert!(!recorded(&Ok(EXIT_OK), true), "a dry run");
        assert!(!recorded(&Ok(4), false), "a failed gate");
        assert!(!recorded(&Err(anyhow::anyhow!("failed")), false));
        // Bump and import are dispatched before `run_github`; their audit is there, so
        // this second one must not record them again.
        assert!(audit_gh(&Cmd::Bump(bump::Args::for_test(false))).is_none());
        assert!(
            audit_gh(&Cmd::Release {
                cmd: ReleaseCmd::Import(bump::ImportArgs {
                    repo: "alpha".into(),
                    file: "release.toml".into(),
                    dry_run: false,
                }),
            })
            .is_none()
        );
        assert!(
            audit_gh(&Cmd::ReleaseBack(release_back::Args {
                repo: "alpha".into(),
                history: hgl_ai_gh::release_back::History::Full,
                dry_run: true,
                write_baseline: None,
                once: false,
            }))
            .is_none()
        );
    }

    #[test]
    fn release_back_units_invoke_scoped_commands_under_separate_users() {
        use clap::Parser;
        let watch = include_str!("../../../../packaging/release-back/hgl-release.service");
        let fleet = include_str!("../../../../packaging/release-back/hgl-fleet-mint@.service");
        let socket = include_str!("../../../../packaging/release-back/hgl-fleet-mint.socket");
        fn field<'a>(unit: &'a str, prefix: &str) -> &'a str {
            unit.lines().find_map(|s| s.strip_prefix(prefix)).unwrap()
        }
        let command = |unit| {
            let argv = field(unit, "ExecStart=").split_whitespace();
            let crate::Command::Gh(args) = crate::Cli::try_parse_from(argv).unwrap().command else {
                panic!("expected gh service");
            };
            *args.cmd
        };
        let Cmd::ReleaseBackWatch {
            apps: Some(watch_apps),
            verify_credentials: false,
            refresh_tap: false,
        } = command(watch)
        else {
            panic!("watcher must mint on delivery");
        };
        let Cmd::ReleaseBackFleetToken {
            apps: fleet_apps,
            publication: None,
        } = command(fleet)
        else {
            panic!("signer must serve the scoped fleet token");
        };
        assert_eq!(watch_apps, fleet_apps);
        assert_ne!(field(watch, "User="), field(fleet, "User="));
        assert_eq!(field(socket, "SocketUser="), field(watch, "User="));
        assert_eq!(field(socket, "SocketMode="), "0600");
        assert_eq!(field(fleet, "StandardInput="), "socket");
    }

    #[test]
    fn tap_only_renders_and_checks_local_files() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(
                ["hgl-ai", "gh", "tap"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["release", "1.2.3"]).is_err());
        assert!(parse(&["formula", "--version", "2026.12.1", "--checksums", "sums"]).is_ok());
        assert!(parse(&["check", "--rendered", "expected", "--found", "actual"]).is_ok());
    }

    #[test]
    fn release_back_cli_parses_default_full_and_squash() {
        use clap::Parser;
        use hgl_ai_gh::release_back::History;
        let parsed = crate::Cli::try_parse_from(["hgl-ai", "gh", "release-back-watch"]).unwrap();
        let crate::Command::Gh(args) = parsed.command else {
            panic!("expected gh command");
        };
        assert!(matches!(
            *args.cmd,
            Cmd::ReleaseBackWatch {
                apps: None,
                verify_credentials: false,
                refresh_tap: false
            }
        ));

        let refresh = ["hgl-ai", "gh", "release-back-watch", "--refresh-tap"];
        assert!(crate::Cli::try_parse_from(refresh).is_err());
        assert!(
            crate::Cli::try_parse_from(refresh.into_iter().chain(["--apps", "apps.toml"])).is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(refresh.into_iter().chain([
                "--apps",
                "apps.toml",
                "--verify-credentials"
            ]))
            .is_err()
        );

        for (argv, expected_history, expected_dry_run) in [
            (
                vec!["hgl-ai", "gh", "release-back", "alpha", "--dry-run"],
                History::Full,
                true,
            ),
            (
                vec![
                    "hgl-ai",
                    "gh",
                    "release-back",
                    "alpha",
                    "--history",
                    "full",
                    "--dry-run",
                ],
                History::Full,
                true,
            ),
            (
                vec![
                    "hgl-ai",
                    "gh",
                    "release-back",
                    "alpha",
                    "--history",
                    "squash",
                    "--dry-run",
                ],
                History::Squash,
                true,
            ),
            (
                vec![
                    "hgl-ai",
                    "--json",
                    "gh",
                    "release-back",
                    "alpha",
                    "--dry-run",
                ],
                History::Full,
                true,
            ),
        ] {
            let parsed = crate::Cli::try_parse_from(argv).unwrap();
            let crate::Command::Gh(args) = parsed.command else {
                panic!("expected gh command");
            };
            let Cmd::ReleaseBack(rb) = *args.cmd else {
                panic!("expected release-back command");
            };
            assert_eq!(rb.repo, "alpha");
            assert_eq!(rb.history, expected_history);
            assert_eq!(rb.dry_run, expected_dry_run);
            assert!(rb.write_baseline.is_none());
        }

        let sha = "a".repeat(40);
        let parsed = crate::Cli::try_parse_from([
            "hgl-ai",
            "gh",
            "release-back",
            "alpha",
            "--write-baseline",
            &sha,
        ])
        .unwrap();
        let crate::Command::Gh(args) = parsed.command else {
            panic!("expected gh command");
        };
        let Cmd::ReleaseBack(rb) = *args.cmd else {
            panic!("expected release-back command");
        };
        assert_eq!(rb.write_baseline.as_deref(), Some(sha.as_str()));
        assert!(!rb.dry_run);

        assert!(
            crate::Cli::try_parse_from([
                "hgl-ai",
                "gh",
                "release-back",
                "alpha",
                "--dry-run",
                "--write-baseline",
                &sha,
            ])
            .is_err(),
            "--dry-run and --write-baseline must be mutually exclusive"
        );
    }

    fn verdict_args(body: Option<&str>, body_file: Option<&Path>) -> VerdictArgs {
        VerdictArgs {
            repo: "alpha".into(),
            pr: 7,
            head: "1f461fa77bba922fe81383df4c475feb58b7c233".into(),
            to: Vec::new(),
            issue: None,
            body: body.map(str::to_string),
            body_file: body_file.map(Path::to_path_buf),
            class: None,
            no_comment: false,
            dry_run: true,
        }
    }

    /// hgl-ai#1074: a `--body` that is only a relative path to an existing file is
    /// refused with the option that reads it. `--body-file` reads the same path
    /// explicitly; a normal one-line body, a multi-line body and a missing path pass
    /// through as text.
    #[test]
    fn a_literal_body_that_is_a_file_path_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("review.md");
        std::fs::write(&file, "Findings: one at src/lib.rs:10\n").unwrap();
        let refused = verdict_args(Some("review.md"), None)
            .body_from(d.path())
            .unwrap_err()
            .to_string();
        assert!(refused.contains("--body-file"), "{refused}");
        assert!(refused.contains("review.md"), "{refused}");
        assert_eq!(
            verdict_args(None, Some(&file)).body_from(d.path()).unwrap(),
            "Findings: one at src/lib.rs:10\n"
        );
        for body in [
            "One finding at src/lib.rs:10",
            "review.md\nand a second line",
            "missing.md",
        ] {
            assert_eq!(
                verdict_args(Some(body), None).body_from(d.path()).unwrap(),
                body
            );
        }
    }
}
