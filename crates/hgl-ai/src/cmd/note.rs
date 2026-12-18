//! `hgl-ai note`: send, wait for and peek at notes (docs/protocol.md §2, §4).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use hgl_ai_bridge::lock::{self, FileLock};
use hgl_ai_bus::holder;
use hgl_ai_bus::{Bus, BusError, Delivery, InboxInfo, Lease, MAX_NOTE_BYTES, StreamNote};
use hgl_ai_proto::{Kind, Note, NotePriority, Seat, TaskClass, TaskKey, seat_lock_key};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::{Ctx, EXIT_OK, NotReady};

mod resend;

/// How long `note peek` waits for a note.
const PEEK_WAIT: Duration = Duration::from_secs(1);
/// How often an interactive receive writes its seat lease again, well within the
/// `max_age` of `HGL_LOCKS` (docs/protocol.md §8).
const LEASE_REFRESH: Duration = Duration::from_secs(60);

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Send a note; prints `seq N` (`seq N duplicate` when the hub dropped a resend).
    Send(SendArgs),
    /// Block until notes arrive for SEAT, print them and acknowledge them.
    /// Exit status 3 when --timeout passes with no note.
    Wait(WaitArgs),
    /// Print the notes SEAT's inbox has not acknowledged, without taking or acknowledging
    /// them (a peek spends no delivery).
    Peek(PeekArgs),
    /// Inspect durable filters, ack floor and shadow start without changing consumer state.
    /// With no SEAT, check this host's configured seats and its configured screen.
    InboxInfo(InboxInfoArgs),
    /// Send notes again to their seats, as they were: those named with `--seat` and
    /// `--seq`, or every one a dead letter sent since `--since` names (notices written
    /// before hgl-ai#1023; a failed run now publishes a `failed` event instead). Each
    /// goes once; ticks, dead letters, broadcasts, notes from build addresses and notes of
    /// a task ended since are skipped.
    Resend(resend::ResendArgs),
}

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("body_source").required(true).args(["body", "body_file"]))]
struct SendArgs {
    /// Recipient seat, or `all`.
    #[arg(long, value_name = "SEAT")]
    to: Seat,
    /// Sending seat, outside a bridge turn (`HGL_AI_SEAT` when not given). Inside a turn
    /// the bridge sets the sender, and this is ignored with a warning.
    #[arg(long = "from", value_name = "SEAT")]
    from: Option<Seat>,
    /// assign, ready, blocked, question, answer, review, receipt, sendback,
    /// approved, landed, closed, done or note.
    #[arg(long)]
    kind: Kind,
    /// Priority for the next pending turn (normal or high).
    #[arg(long, default_value = "normal")]
    priority: NotePriority,
    /// Repository name, such as hgl-compiler.
    #[arg(long, value_name = "REPO", value_parser = crate::cmd::repo_arg)]
    repo: Option<String>,
    /// Issue or pull request number.
    #[arg(long, value_name = "N")]
    issue: Option<u64>,
    /// Full 40-character commit the note is about.
    #[arg(long, value_name = "SHA")]
    head: Option<String>,
    /// PR head branch for a verdict or landed note.
    #[arg(long, value_name = "BRANCH")]
    branch: Option<String>,
    /// Checkout base for `assign` or `review`; merge commit for `landed`.
    #[arg(long, value_name = "B")]
    base: Option<String>,
    /// Full diff predecessor for a stack delta review request.
    #[arg(long, value_name = "SHA")]
    review_base: Option<String>,
    /// Task class for `assign` (simple, standard, complex; docs/roles.md §3), or the class
    /// a `sendback` moves the task up to (ROLE-15).
    #[arg(long, value_name = "CLASS")]
    class: Option<TaskClass>,
    /// Record a repository exception in decisions.log for a landing fix only.
    /// Use 'landing general | current fault | concrete fix' or 'landing #N | current blocker | concrete fix'.
    #[arg(long, value_name = "REASON")]
    over_cap: Option<String>,
    /// Record a seat exception for a landing fix. Same reason format as --over-cap.
    #[arg(long, value_name = "REASON")]
    second_task: Option<String>,
    /// Markdown body.
    #[arg(long, value_name = "TEXT")]
    body: Option<String>,
    /// Read the body from FILE, or `-` for standard input.
    #[arg(long, value_name = "FILE")]
    body_file: Option<PathBuf>,
}

#[derive(clap::Args)]
struct WaitArgs {
    seat: Seat,
    /// Give up after this long (30s, 5m, 2h); default: wait without end.
    #[arg(long, value_name = "DUR", value_parser = duration)]
    timeout: Option<Duration>,
    /// Most notes to print at once.
    #[arg(long, value_name = "N", default_value_t = 10)]
    max: usize,
    /// Wait without the seat lease, even though a bridge serves the seat or holds it.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct PeekArgs {
    seat: Seat,
    #[arg(long, value_name = "N", default_value_t = 10)]
    max: usize,
    /// Peek without the seat lease, even though a bridge serves the seat or holds it.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct InboxInfoArgs {
    /// One seat's durable, or `screen` for the configured controller's shadow filters.
    #[arg(value_name = "SEAT")]
    seat: Option<Seat>,
}

pub(super) fn duration(s: &str) -> Result<Duration, String> {
    hgl_ai_config::parse_duration(s)
        .ok_or_else(|| format!("invalid duration {s:?}: use 30s, 5m, 2h or 3d"))
}

/// Read at most `limit` bytes of UTF-8 text; more is an error, never buffered.
pub(super) fn read_bounded(r: impl Read, what: &str, limit: usize) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    r.take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {what}"))?;
    if buf.len() > limit {
        bail!("{what} is over the {limit} byte limit");
    }
    String::from_utf8(buf).with_context(|| format!("{what} is not UTF-8"))
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Send(a) => send(ctx, a).await,
        Cmd::Wait(a) => {
            let wait = a.timeout.unwrap_or(Duration::MAX);
            receive(ctx, &a.seat, a.max, wait, a.force, true).await
        }
        Cmd::Peek(a) => receive(ctx, &a.seat, a.max, PEEK_WAIT, a.force, false).await,
        Cmd::InboxInfo(a) => inbox_info(ctx, a).await,
        Cmd::Resend(a) => resend::run(ctx, a).await,
    }
}

#[derive(serde::Serialize)]
struct InboxInfoReport {
    consumer: String,
    seat: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    controller: Option<String>,
    filter_subjects: Vec<String>,
    ack_floor: Option<u64>,
    max_ack_pending: Option<i64>,
    shadow_start: Option<u64>,
    b2c_present: bool,
    missing_b2c_subjects: Vec<String>,
    missing: bool,
    ready: bool,
}

async fn inbox_info(ctx: &Ctx, args: InboxInfoArgs) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let screen_controller = cfg.screen_controller()?;
    let mut targets = Vec::new();
    match args.seat {
        Some(seat) => {
            let controller = if seat.is_screen() {
                Some(screen_controller.ok_or_else(|| {
                    anyhow::anyhow!("screen inbox-info requires github.screen_intake")
                })?)
            } else {
                None
            };
            targets.push((seat, controller));
        }
        None => {
            targets.extend(cfg.seats.iter().map(|seat| (seat.name.clone(), None)));
            if let Some(controller) = screen_controller {
                targets.push((Seat::screen(), Some(controller)));
            }
        }
    }
    if targets.is_empty() {
        bail!("no configured seat inbox; pass SEAT to inspect one durable");
    }

    let bus = Bus::connect_inbox_info(&cfg).await?;
    let mut reports = Vec::new();
    for (seat, controller) in targets {
        match bus.inbox_info(&seat).await {
            Ok(info) => reports.push(inbox_info_report(seat, controller, info)),
            Err(BusError::ConsumerNotFound(_)) => {
                reports.push(missing_inbox_info_report(seat, controller));
            }
            Err(e) => return Err(e.into()),
        }
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        for report in &reports {
            let optional = |value: Option<u64>| {
                value.map_or_else(|| "-".to_string(), |value| value.to_string())
            };
            let ack_floor = optional(report.ack_floor);
            let max_ack_pending = report
                .max_ack_pending
                .map_or_else(|| "-".to_string(), |value| value.to_string());
            let shadow_start = optional(report.shadow_start);
            let controller = report
                .controller
                .as_deref()
                .map_or_else(String::new, |seat| format!(" controller={seat}"));
            let missing = if report.missing_b2c_subjects.is_empty() {
                "-".to_string()
            } else {
                report.missing_b2c_subjects.join(",")
            };
            println!(
                "{} seat={}{} ack_floor={} max_ack_pending={} shadow_start={} b2c={} ready={} missing={} missing_b2c={} filters={}",
                report.consumer,
                report.seat,
                controller,
                ack_floor,
                max_ack_pending,
                shadow_start,
                report.b2c_present,
                report.ready,
                report.missing,
                missing,
                report.filter_subjects.join(",")
            );
        }
    }
    let failed: Vec<_> = reports
        .iter()
        .filter(|report| !report.ready)
        .map(|report| report.consumer.as_str())
        .collect();
    if failed.is_empty() {
        Ok(EXIT_OK)
    } else {
        Err(NotReady(format!(
            "durable inbox verification failed for {}",
            failed.join(", ")
        ))
        .into())
    }
}

fn inbox_info_report(seat: Seat, controller: Option<Seat>, info: InboxInfo) -> InboxInfoReport {
    let filtered = controller.as_ref().unwrap_or(&seat);
    let required = [
        filtered.builder_subject(),
        filtered.build_recovery_subject(),
    ];
    let missing_b2c_subjects: Vec<_> = required
        .into_iter()
        .filter(|subject| !info.filter_subjects.contains(subject))
        .collect();
    let b2c_present = missing_b2c_subjects.is_empty();
    let ready = b2c_present && (!seat.is_screen() || info.shadow_ready(filtered));
    InboxInfoReport {
        consumer: info.consumer,
        seat: seat.to_string(),
        controller: controller.map(|seat| seat.to_string()),
        filter_subjects: info.filter_subjects,
        ack_floor: Some(info.ack_floor),
        max_ack_pending: Some(info.max_ack_pending),
        shadow_start: info.shadow_start,
        b2c_present,
        missing_b2c_subjects,
        missing: false,
        ready,
    }
}

fn missing_inbox_info_report(seat: Seat, controller: Option<Seat>) -> InboxInfoReport {
    let filtered = controller.as_ref().unwrap_or(&seat);
    let missing_b2c_subjects = vec![
        filtered.builder_subject(),
        filtered.build_recovery_subject(),
    ];
    InboxInfoReport {
        consumer: seat.consumer(),
        seat: seat.to_string(),
        controller: controller.map(|seat| seat.to_string()),
        filter_subjects: Vec::new(),
        ack_floor: None,
        max_ack_pending: None,
        shadow_start: None,
        b2c_present: false,
        missing_b2c_subjects,
        missing: true,
        ready: false,
    }
}

fn stamp_ready(note: &mut Note, task_dir: Option<&Path>) -> anyhow::Result<bool> {
    let Some(task_dir) = task_dir else {
        return Ok(false);
    };
    let task = match hgl_ai_tree::read_task(task_dir) {
        Err(hgl_ai_tree::TreeError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(false);
        }
        result => result.context("reading implementor task.json for Ready")?,
    };
    if task.seat != note.sender || note.repo.as_ref() != Some(&task.repo) {
        bail!("Ready sender and repository must match the implementor task.json");
    }
    let mut families = task.families;
    families.sort();
    families.dedup();
    note.ready_authors = Some(hgl_ai_proto::ReadyAuthors {
        task: hgl_ai_proto::TaskKey {
            repo: task.repo,
            issue: task.issue,
        },
        families,
    });
    Ok(true)
}

async fn check_retry_ready(
    gh: &impl hgl_ai_gh::exec::Gh,
    cfg: &hgl_ai_config::Config,
    note: &Note,
) -> anyhow::Result<()> {
    let Some(repo) = note.repo.as_deref().filter(|_| note.issue != 0) else {
        bail!("Ready without a task tree needs --repo and the open pull request number as --issue");
    };
    let settings = hgl_ai_gh::Settings::for_task_reads(cfg)?;
    let pr = hgl_ai_gh::gate::fetch_pr(gh, &settings, repo, note.issue)
        .await
        .map_err(|_| anyhow::anyhow!("could not verify the open pull request for Ready"))?;
    if pr.state != "open" {
        bail!("Ready without a task tree needs an open pull request");
    }
    Ok(())
}

/// The review task a receipt may name: the turn's own, then the other members of its
/// review set (hgl-ai#1769). Empty outside a review tree.
fn receipt_review_task(sender: &Seat, task_dir: &Path) -> anyhow::Result<Vec<TaskKey>> {
    let task = match hgl_ai_tree::read_task(task_dir) {
        Err(hgl_ai_tree::TreeError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(Vec::new());
        }
        result => result.context("reading review task.json for receipt")?,
    };
    if !task.review {
        return Ok(Vec::new());
    }
    if &task.seat != sender {
        bail!("receipt sender must match the reviewer assigned to this task");
    }
    let members = task.set.iter().map(|m| TaskKey {
        repo: task.repo.clone(),
        issue: m.pr,
    });
    Ok(std::iter::once(task.task()).chain(members).collect())
}

/// The bridge's private send endpoint for this turn and the turn's task record
/// (hgl-ai#475). `None` outside a bridge turn, where the sender and headers are arguments.
struct TurnSend {
    endpoint: String,
    token: String,
    routes_ready: bool,
    seat: Seat,
    task_dir: PathBuf,
    task: Option<hgl_ai_tree::TaskFile>,
}

impl TurnSend {
    fn detect() -> anyhow::Result<Option<TurnSend>> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        if var("HGL_AI_TURN").is_none() {
            return Ok(None);
        }
        let endpoint = var(hgl_ai_bridge::note_send::ENDPOINT_ENV).ok_or_else(|| {
            anyhow::anyhow!(
                "inside a bridge turn note send is routed through the bridge, but {} is not set; \
                 restart the bridge",
                hgl_ai_bridge::note_send::ENDPOINT_ENV
            )
        })?;
        let token = var(hgl_ai_bridge::note_send::TOKEN_ENV).ok_or_else(|| {
            anyhow::anyhow!(
                "inside a bridge turn note send needs the bridge's per-turn token; restart the \
                 bridge"
            )
        })?;
        let seat = var("HGL_AI_SEAT")
            .and_then(|seat| seat.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("inside a bridge turn HGL_AI_SEAT is not set"))?;
        let task_dir = var("HGL_AI_TASK_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("inside a bridge turn HGL_AI_TASK_DIR is not set"))?;
        // Controller turns are always inbox turns (hgl-ai#1944): never bind to a task file.
        let task = if var("HGL_AI_ROLE").as_deref() == Some(hgl_ai_proto::Role::Controller.as_str())
        {
            None
        } else {
            match hgl_ai_tree::read_task(&task_dir) {
                Ok(task) => Some(task),
                Err(hgl_ai_tree::TreeError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    None
                }
                Err(e) => return Err(e).context("reading the turn's task record"),
            }
        };
        Ok(Some(TurnSend {
            endpoint,
            token,
            routes_ready: var(hgl_ai_bridge::note_send::ROUTES_READY_ENV).as_deref() == Some("1"),
            seat,
            task_dir,
            task,
        }))
    }

    /// Where the implementor tree's `HEAD` is read: the checkout inside the task directory.
    fn checkout(&self) -> PathBuf {
        self.task_dir.join("src")
    }

    /// The repository and issue the bridge will stamp: the task record's in a task turn,
    /// the explicit arguments in a turn with no task.
    fn task_headers(&self, a: &SendArgs) -> (Option<String>, u64) {
        match &self.task {
            Some(task) => (Some(task.repo.clone()), task.issue),
            None => (a.repo.clone(), a.issue.unwrap_or(0)),
        }
    }

    /// The head the bridge will stamp, for the routing checks: the review's assigned head,
    /// the implementor tree's `HEAD`, or the explicit argument when the turn has no task.
    fn head(&self, kind: Kind, claim: Option<&str>) -> anyhow::Result<Option<String>> {
        let Some(task) = &self.task else {
            return Ok(claim.map(str::to_string));
        };
        if task.review {
            return Ok(task.head.clone());
        }
        let out = hgl_ai_tree::Git::default().output(&self.checkout(), ["rev-parse", "HEAD"]);
        match out {
            Ok(out) if out.ok => Ok(Some(out.stdout.trim().to_string())),
            other if kind.needs_head() => {
                let why = match other {
                    Ok(out) => out.stderr.trim().to_string(),
                    Err(e) => e.to_string(),
                };
                bail!(
                    "could not read the task tree HEAD: {}",
                    hgl_ai_proto::redact::single_line(&why, 300)
                )
            }
            _ => Ok(None),
        }
    }

    fn in_task_turn(&self) -> bool {
        self.task.is_some()
    }

    fn bridge_routes(&self, kind: Kind) -> bool {
        kind == Kind::Ready && self.in_task_turn() && self.routes_ready
    }
}

fn bind_delta(note: &mut Note, base: Option<String>) -> anyhow::Result<()> {
    if let Some(base) = base {
        hgl_ai_proto::check_head(&base)?;
        note.review
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("--review-base requires a typed review request"))?
            .review_base = Some(base);
    }
    Ok(())
}

/// The pre-send checks the sender makes: not to a sleeping seat, not for a task another
/// live tree holds, and high priority only from the controller or triage.
/// A `review` request carries its round, earlier head and findings, stamped here from the
/// pull request's history whoever sends it (hgl-ai#1798); the sender cannot set them.
async fn stamp_review(
    cfg: &hgl_ai_config::Config,
    bus: &Bus,
    note: &mut Note,
) -> anyhow::Result<()> {
    note.review = None;
    if note.kind != Kind::Review {
        return Ok(());
    }
    let settings = hgl_ai_gh::Settings::from_config(cfg)?;
    hgl_ai_gh::routing::stamp_review(bus, &settings, note).await?;
    Ok(())
}

async fn send_assignment(
    cfg: &hgl_ai_config::Config,
    bus: &Bus,
    note: &Note,
    over_cap: Option<&str>,
    second_task: Option<&str>,
    launch: hgl_ai_gh::exec::GhLaunch,
) -> anyhow::Result<hgl_ai_bus::SendReceipt> {
    let settings = hgl_ai_gh::Settings::from_config(cfg)?;
    let dispatch = hgl_ai_gh::cap::Dispatch::new(&settings, bus, launch);
    match Box::pin(
        dispatch.send(note, over_cap, second_task, async |position| {
            bus.send_with_id_after(note, &note.msg_id(), &position)
                .await
        }),
    )
    .await?
    {
        hgl_ai_gh::cap::Admission::Sent(receipt) => Ok(receipt),
        hgl_ai_gh::cap::Admission::Refused(why) => Err(NotReady(why).into()),
    }
}

pub(super) fn bridge_assignment<'a>(
    cfg: &'a hgl_ai_config::Config,
    bus: &'a Bus,
    note: &'a Note,
    draft: &'a hgl_ai_bridge::note_send::Draft,
) -> std::pin::Pin<Box<dyn Future<Output = Result<hgl_ai_bus::SendReceipt, String>> + Send + 'a>> {
    Box::pin(async move {
        send_assignment(
            cfg,
            bus,
            note,
            draft.over_cap.as_deref(),
            draft.second_task.as_deref(),
            hgl_ai_gh::exec::GhLaunch::Unattended,
        )
        .await
        .map_err(hgl_ai_bridge::note_send::refusal)
    })
}

async fn check_target(cfg: &hgl_ai_config::Config, bus: &Bus, note: &Note) -> anyhow::Result<()> {
    if note.priority == NotePriority::High {
        if note.sender == note.recipient {
            bail!("high priority cannot be sent to yourself");
        }
        let controller = cfg.controller()?;
        let local_triage = note.sender.as_str() == "triage"
            || cfg
                .seats
                .iter()
                .any(|s| s.name == note.sender && s.role == hgl_ai_proto::Role::Triage);
        let triage = if local_triage || note.sender == controller {
            local_triage
        } else {
            bus.hosts()
                .await?
                .iter()
                .flat_map(|h| &h.seats)
                .any(|s| s.seat == note.sender && s.role == hgl_ai_proto::Role::Triage)
        };
        if !note.may_prioritize(&controller, triage, &note.recipient) {
            bail!(
                "high priority is reserved for the controller and triage assignments, never self-sent"
            );
        }
    }
    if matches!(note.kind, Kind::Assign | Kind::Review) {
        let hosts = bus.hosts().await?;
        if hgl_ai_proto::HostRecord::sleeping_seat(&hosts, &note.recipient) {
            bail!("seat {} is asleep; select an awake host", note.recipient);
        }
    }
    Ok(())
}

/// The arguments the bridge overrides: `--from` in every turn, and `--repo`, `--issue`
/// and `--head` too in a task turn (hgl-ai#475).
fn ignored_headers(a: &SendArgs, task_turn: bool) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    if a.from.is_some() {
        ignored.push("--from");
    }
    if task_turn {
        if a.repo.is_some() {
            ignored.push("--repo");
        }
        if a.issue.is_some() {
            ignored.push("--issue");
        }
        if a.head.is_some() {
            ignored.push("--head");
        }
    }
    ignored
}

/// One warning per send, naming every dropped argument at once; `None` when quiet.
fn ignored_warning(ignored: &[&str], task_turn: bool) -> Option<String> {
    if ignored.is_empty() {
        return None;
    }
    let set = if task_turn {
        "the sender, repository, issue and head"
    } else {
        "the sender"
    };
    Some(format!(
        "warning: the bridge sets {set} in a turn; ignoring {}",
        ignored.join(", ")
    ))
}

/// The repository and PR a draft carries. `redirect` may fill a missing target for a
/// taskless receipt from its PROTO-19 body (and route the note to the coordinator), so
/// the draft must carry the normalized values, not the caller's original arguments
/// (hgl-ai#876 r5). A task turn keeps its claims: the bridge drops them and stamps.
fn draft_target(task_turn: bool, a: &SendArgs, note: &Note) -> (Option<String>, Option<u64>) {
    if task_turn {
        (a.repo.clone(), a.issue)
    } else {
        (
            note.repo.clone(),
            Some(note.issue).filter(|issue| *issue > 0),
        )
    }
}

fn send_output(ctx: &Ctx, seq: u64, duplicate: bool) {
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "seq": seq, "duplicate": duplicate })
        );
    } else if duplicate {
        println!("seq {seq} duplicate");
    } else {
        println!("seq {seq}");
    }
}

async fn send(ctx: &Ctx, mut a: SendArgs) -> anyhow::Result<i32> {
    if (a.over_cap.is_some() || a.second_task.is_some()) && a.kind != Kind::Assign {
        bail!("--over-cap and --second-task are only for assign");
    }
    let body = match (a.body.take(), a.body_file.take()) {
        (Some(b), _) => b,
        (None, Some(p)) if p.as_os_str() == "-" => {
            read_bounded(std::io::stdin().lock(), "standard input", MAX_NOTE_BYTES)?
        }
        (None, Some(p)) => {
            let f = std::fs::File::open(&p).with_context(|| format!("opening {}", p.display()))?;
            read_bounded(f, &p.display().to_string(), MAX_NOTE_BYTES)?
        }
        (None, None) => unreachable!("clap requires a body"),
    };
    match TurnSend::detect()? {
        Some(turn) => send_in_turn(ctx, a, turn, body).await,
        None => send_outside_turn(ctx, a, body).await,
    }
}

/// Inside a bridge turn the bridge stamps the sender, the task and the head and publishes;
/// the tool checks the target and submits the draft (hgl-ai#475).
async fn send_in_turn(ctx: &Ctx, a: SendArgs, turn: TurnSend, body: String) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let (repo, mut issue) = turn.task_headers(&a);
    let mut note = Note::new(turn.seat.clone(), a.to.clone(), a.kind, body.clone());
    note.priority = a.priority;
    note.branch = a.branch.clone();
    note.base = a.base.clone();
    note.class = a.class;
    note.repo = repo;
    note.issue = issue;
    note.head = turn.head(a.kind, a.head.as_deref())?;
    // A receipt for another member of the turn's review set (hgl-ai#1769): the bridge
    // stamps that member's pull request and head, so the checks here use them too.
    if a.kind == Kind::Receipt
        && let Some(member) = turn
            .task
            .as_ref()
            .filter(|task| task.review)
            .and_then(|task| task.set_member(&body))
    {
        issue = member.pr;
        note.issue = issue;
        note.head = Some(member.head.clone());
    }
    note.validate()?;
    note.check_send()?;
    // A Ready retried from the inbox (no task record) still needs its open pull request.
    let retry_ready = note.kind == Kind::Ready
        && std::env::var("HGL_AI_ROLE").as_deref() == Ok("implementor")
        && !turn.in_task_turn();
    if retry_ready {
        let gh = super::gh::configured_gh(&cfg, hgl_ai_gh::exec::GhLaunch::Operator)?;
        check_retry_ready(&gh, &cfg, &note).await?;
    }
    let review_task = if note.kind == Kind::Receipt {
        receipt_review_task(&note.sender, &turn.task_dir)?
    } else {
        Vec::new()
    };
    // A task Ready uses the bridge's checked destination for the whole turn.
    // Inbox sends and turns launched by older bridges still route here.
    if !turn.bridge_routes(note.kind) {
        hgl_ai_gh::routing::redirect(&cfg.github, &mut note, &review_task)?;
    }
    note.check_send()?;
    if note.priority == NotePriority::High || note.kind == Kind::Review {
        let bus = Bus::connect(&cfg).await?;
        check_target(&cfg, &bus, &note).await?;
        stamp_review(&cfg, &bus, &mut note).await?;
    }
    bind_delta(&mut note, a.review_base.clone())?;
    // The bridge answers the header itself; these task headers and the sender are dropped
    // with one warning per send, however many of them the caller passed.
    let ignored = ignored_headers(&a, turn.in_task_turn());
    if let Some(warning) = ignored_warning(&ignored, turn.in_task_turn()) {
        eprintln!("{warning}");
    }
    let (repo, issue) = draft_target(turn.in_task_turn(), &a, &note);
    let draft = hgl_ai_bridge::note_send::Draft {
        to: note.recipient.clone(),
        over_cap: a.over_cap,
        second_task: a.second_task,
        kind: note.kind,
        priority: note.priority,
        body,
        class: a.class,
        branch: a.branch,
        base: a.base,
        repo,
        issue,
        head: a.head,
        from: a.from,
        review: note.review.clone(),
    };
    let sent = hgl_ai_bridge::note_send::submit(&turn.endpoint, &turn.token, draft)
        .await
        .map_err(|msg| {
            if let Some(why) = msg.strip_prefix("not ready: ") {
                anyhow::Error::new(NotReady(why.to_owned()))
            } else {
                anyhow::Error::msg(msg)
            }
        })?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "seq": sent.seq,
                "duplicate": sent.duplicate,
                "repo": sent.note.repo,
                "issue": sent.note.issue,
                "head": sent.note.head,
                "main": sent.main,
                "family": sent.family,
                "model": sent.model,
                "runtime": sent.runtime,
                "comment_head": sent.comment_head(),
            })
        );
    } else {
        send_output(ctx, sent.seq, sent.duplicate);
        match sent.comment_head() {
            // The coordinator reads Ready only from this first line (hgl-ai#1905).
            Some(head) => {
                println!("post the pull request comment starting with these lines, as printed:");
                println!("{head}");
            }
            None => println!("stamped {}", sent.stamped()),
        }
    }
    super::audit::note(&sent.note);
    Ok(EXIT_OK)
}

/// Outside a turn the operator supplies and validates the sender and the target.
async fn send_outside_turn(ctx: &Ctx, a: SendArgs, body: String) -> anyhow::Result<i32> {
    let from = a
        .from
        .clone()
        .or_else(|| {
            std::env::var("HGL_AI_SEAT")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .ok_or_else(|| {
            anyhow::anyhow!("--from is required outside a bridge turn (or set HGL_AI_SEAT)")
        })?;
    if from.is_reserved() && !from.is_screen() {
        bail!(
            "--from {from}: `owner` and `console` speak only through the console (docs/owner.md, OWN-5)"
        );
    }
    if hgl_ai_proto::build::is_build_address(&from) {
        bail!(
            "--from {from}: `builder-*` and `r-*` are builders' and builds' addresses, never a sender here"
        );
    }
    let mut note = Note::new(from, a.to, a.kind, body);
    note.priority = a.priority;
    note.repo = a.repo;
    note.issue = a.issue.unwrap_or(0);
    note.head = a.head;
    note.branch = a.branch;
    note.base = a.base;
    note.class = a.class;
    note.validate()?;
    note.check_send()?;
    let task_dir = std::env::var_os("HGL_AI_TASK_DIR").filter(|dir| !dir.is_empty());
    let retry_ready = note.kind == Kind::Ready
        && std::env::var("HGL_AI_ROLE").as_deref() == Ok("implementor")
        && !stamp_ready(&mut note, task_dir.as_deref().map(Path::new))?;
    note.validate()?;
    let cfg = ctx.load_config()?;
    if retry_ready {
        let gh = super::gh::configured_gh(&cfg, hgl_ai_gh::exec::GhLaunch::Operator)?;
        check_retry_ready(&gh, &cfg, &note).await?;
    }
    let review_task = if note.kind == Kind::Receipt
        && let Some(dir) = task_dir
    {
        receipt_review_task(&note.sender, Path::new(&dir))?
    } else {
        Vec::new()
    };
    hgl_ai_gh::routing::redirect(&cfg.github, &mut note, &review_task)?;
    note.check_send()?;
    let bus = Bus::connect(&cfg).await?;
    stamp_review(&cfg, &bus, &mut note).await?;
    bind_delta(&mut note, a.review_base)?;
    note.validate()?;
    check_target(&cfg, &bus, &note).await?;
    Box::pin(super::land::check_note(&cfg, &note, Some(&bus))).await?;
    let r = if note.kind == Kind::Assign {
        Box::pin(send_assignment(
            &cfg,
            &bus,
            &note,
            a.over_cap.as_deref(),
            a.second_task.as_deref(),
            hgl_ai_gh::exec::GhLaunch::Operator,
        ))
        .await?
    } else {
        bus.send(&note).await?
    };
    if let Some(event) = hgl_ai_proto::Event::for_note(&note) {
        bus.publish_hub_event_best_effort(&event).await;
    }
    super::audit::note(&note);
    send_output(ctx, r.seq, r.duplicate);
    Ok(EXIT_OK)
}

/// `wait` (acknowledge after printing) and `peek` (read the stream; nothing is taken or
/// acknowledged). Either holds the seat's lock on this host, `<data_dir>/seats/<seat>.lock`,
/// and the seat lease `HGL_LOCKS/seat.<seat>` from before the first read until it returns
/// (PROTO-6), so a bridge started meanwhile does not serve the seat; `--force` goes
/// without both.
async fn receive(
    ctx: &Ctx,
    seat: &Seat,
    max: usize,
    wait: Duration,
    force: bool,
    ack: bool,
) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    // Caught from here on, so an interrupted receive still gives the lease up.
    let mut sigs = Interrupts::install();
    let key = seat_lock_key(seat);
    if force {
        eprintln!(
            "warning: --force: receiving for seat {seat} without its lock and lease {key}; a \
             bridge may serve the seat at the same time"
        );
        return receive_held(ctx, &bus, seat, max, wait, ack, None, &mut sigs).await;
    }
    served_by_bridge(&bus, seat).await?;
    let path = cfg.seat_lock_path(seat)?;
    let _flock = match FileLock::try_exclusive(&path)
        .with_context(|| format!("the seat lock {}", path.display()))?
    {
        Some(l) => l,
        None => bail!(
            "seat {seat} is served on this host by pid {} (it holds {}); a seat is served by a \
             bridge or interactively, never both (--force to override)",
            lock::holder(&path).map_or_else(|| "unknown".to_string(), |p| p.to_string()),
            path.display()
        ),
    };
    let what = if ack { "note wait" } else { "note peek" };
    let id = holder::host_id(&cfg.data_dir()?);
    let me = holder::holder(&cfg.host, &id, what);
    let mut lease = SeatLease::take(&bus, seat, &me, &cfg.host, &id).await?;
    // Checked again under the lease: a bridge that advertised the seat meanwhile.
    let r = match served_by_bridge(&bus, seat).await {
        Ok(()) => receive_held(ctx, &bus, seat, max, wait, ack, Some(&mut lease), &mut sigs).await,
        Err(e) => Err(e),
    };
    lease.release().await;
    r
}

/// Refuse a seat that a live host record lists as served by its bridge.
async fn served_by_bridge(bus: &Bus, seat: &Seat) -> anyhow::Result<()> {
    if let Some(host) = bus.bridge_host(seat).await? {
        bail!(
            "seat {seat} is served by the bridge on host {host}; a seat is served by a bridge \
             or interactively, never both (--force to override)"
        );
    }
    Ok(())
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

#[allow(clippy::too_many_arguments)]
async fn receive_held(
    ctx: &Ctx,
    bus: &Bus,
    seat: &Seat,
    max: usize,
    wait: Duration,
    ack: bool,
    lease: Option<&mut SeatLease>,
    sigs: &mut Interrupts,
) -> anyhow::Result<i32> {
    if !ack {
        // A peek reads the stream after the inbox's acknowledged floor: no delivery is spent.
        let got = tokio::select! {
            r = bus.peek(seat, max.max(1), wait) => r?,
            _ = lost(lease) => bail!(
                "the seat lease {} is no longer ours (it expired, another holder took it, or the hub did not \
             confirm it in time); \
                 stopped",
                seat_lock_key(seat)
            ),
            sig = sigs.recv() => return Ok(128 + sig),
        };
        if got.is_empty() {
            return Err(NotReady(format!("no note for {seat}")).into());
        }
        let mut out = hgl_ai_output::raw_stdout().lock();
        for n in &got {
            if let Err(e) = print_peeked(&mut out, n, ctx.json, seat) {
                if is_broken_pipe(&e) {
                    return Ok(EXIT_OK);
                }
                return Err(e).context("printing a note");
            }
        }
        return Ok(EXIT_OK);
    }
    let mut inbox = bus.inbox(seat).await?;
    let got = tokio::select! {
        r = inbox.fetch(max.max(1), wait) => r?,
        _ = lost(lease) => bail!(
            "the seat lease {} is no longer ours (it expired, another holder took it, or the hub did not \
             confirm it in time); \
             stopped waiting",
            seat_lock_key(seat)
        ),
        sig = sigs.recv() => return Ok(128 + sig),
    };
    if got.is_empty() {
        let within = if wait == Duration::MAX {
            String::new()
        } else {
            format!(" within {}", hgl_ai_cap::format_duration(wait))
        };
        return Err(NotReady(format!("no note for {seat}{within}")).into());
    }
    let mut out = hgl_ai_output::raw_stdout().lock();
    for (i, d) in got.iter().enumerate() {
        if let Err(e) = print_delivery(&mut out, d, ctx.json, seat) {
            // Not shown, so hand back this note and the rest at once.
            for rest in &got[i..] {
                let _ = rest.nak(Duration::ZERO).await;
            }
            if is_broken_pipe(&e) {
                return Ok(EXIT_OK);
            }
            return Err(e.context("printing a note"));
        }
        d.ack().await?;
    }
    Ok(EXIT_OK)
}

/// The seat lease of an interactive receive: written again every [`LEASE_REFRESH`] in the
/// background, released by [`SeatLease::release`] (or, dropped, in the background).
struct SeatLease {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    lost: watch::Receiver<bool>,
}

impl SeatLease {
    /// Take `seat.<seat>` as `me`; refused, naming the holder, when it is held. A holder of
    /// this host (label `host`, id `id`) whose process is gone, such as a `note wait` killed
    /// with SIGKILL, is taken over at once (PROTO-6): this receive holds the seat's lock here,
    /// so no live server of this host holds the lease.
    async fn take(
        bus: &Bus,
        seat: &Seat,
        me: &str,
        host: &str,
        id: &str,
    ) -> anyhow::Result<SeatLease> {
        let key = seat_lock_key(seat);
        let held = |holder: String, since: String| {
            anyhow::anyhow!(
                "seat {seat} is held by {holder} (lease {key} since {since}); a seat is served \
                 by a bridge or interactively, never both (--force to override)"
            )
        };
        let lease = match hgl_ai_bridge::take_seat_lease(bus, &key, me, host, id, |stale| {
            eprintln!("taking over the seat lease {key} from {stale}, which is gone");
        })
        .await
        {
            Ok(lease) => lease,
            Err(BusError::Held { holder, since, .. }) => return Err(held(holder, since)),
            Err(e) => return Err(e.into()),
        };
        let (lost_tx, lost) = watch::channel(false);
        let (stop, stopped) = oneshot::channel();
        // As a bridge keeps its lease (PROTO-6): refreshed well within `max_age`, and given
        // up as lost when the hub has not confirmed it for half of it.
        let max_age = bus
            .locks_max_age()
            .await
            .unwrap_or(hgl_ai_bus::LOCKS_MAX_AGE);
        let hgl_ai_bus::LeaseTiming { every, deadline } =
            hgl_ai_bus::LeaseTiming::of(max_age, LEASE_REFRESH);
        let task = tokio::spawn(keep_lease(lease, every, deadline, stopped, lost_tx));
        Ok(SeatLease {
            stop: Some(stop),
            task: Some(task),
            lost,
        })
    }

    /// Stop refreshing and delete the lease if it is still ours; returns once the hub answered.
    async fn release(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Resolves once a refresh found the lease no longer ours; never without a lease.
async fn lost(lease: Option<&mut SeatLease>) {
    if let Some(l) = lease
        && l.lost.wait_for(|lost| *lost).await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

async fn keep_lease(
    mut lease: Lease,
    every: Duration,
    deadline: Duration,
    mut stopped: oneshot::Receiver<()>,
    lost: watch::Sender<bool>,
) {
    let mut ok_at = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            _ = tokio::time::sleep(every) => {
                let failed = match tokio::time::timeout(every, lease.refresh()).await {
                    Ok(Ok(())) => {
                        ok_at = tokio::time::Instant::now();
                        continue;
                    }
                    Ok(Err(BusError::LeaseLost { .. })) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some(format!("no answer within {every:?}")),
                };
                if let Some(e) = &failed
                    && ok_at.elapsed() < deadline
                {
                    eprintln!("warning: refreshing the seat lease {}: {e}; trying again", lease.name());
                    continue;
                }
                lost.send_replace(true);
                // Keep the sender until told to stop, so the loss stays visible.
                let _ = stopped.await;
                return;
            }
        }
    }
    let name = lease.name().to_string();
    match lease.release().await {
        Ok(true) => {}
        Ok(false) => eprintln!("warning: the seat lease {name} was no longer ours at release"),
        Err(e) => eprintln!("warning: releasing the seat lease {name}: {e}; it expires on its own"),
    }
}

/// SIGINT, SIGTERM and SIGHUP, caught while a receive runs.
struct Interrupts([(i32, Option<Signal>); 3]);

impl Interrupts {
    fn install() -> Interrupts {
        let on = |k| signal(k).ok();
        // The numbers are the same on Linux and macOS.
        Interrupts([
            (2, on(SignalKind::interrupt())),
            (15, on(SignalKind::terminate())),
            (1, on(SignalKind::hangup())),
        ])
    }

    /// Resolves with the number of the first of them received.
    async fn recv(&mut self) -> i32 {
        async fn one(n: i32, s: &mut Option<Signal>) -> i32 {
            if let Some(s) = s
                && s.recv().await.is_some()
            {
                return n;
            }
            std::future::pending().await
        }
        let [(a, sa), (b, sb), (c, sc)] = &mut self.0;
        tokio::select! {
            n = one(*a, sa) => n,
            n = one(*b, sb) => n,
            n = one(*c, sc) => n,
        }
    }
}

/// A peeked note, printed as `wait` prints a delivery (no `delivered=`: none was spent).
fn print_peeked(
    out: &mut impl Write,
    n: &StreamNote,
    json: bool,
    seat: &Seat,
) -> anyhow::Result<()> {
    print_delivery(
        out,
        &Delivery::detached_with(
            n.seq,
            1,
            n.subject.clone(),
            n.msg_id.clone(),
            n.note.clone(),
        ),
        json,
        seat,
    )
}

fn print_delivery(
    out: &mut impl Write,
    d: &Delivery,
    json: bool,
    seat: &Seat,
) -> anyhow::Result<()> {
    if json {
        let mut v = serde_json::to_value(&d.note)?;
        v["seq"] = d.seq.into();
        v["delivered"] = d.delivered.into();
        writeln!(out, "{v}")?;
    } else {
        writeln!(out, "{}", header(d, seat))?;
        out.write_all(d.note.body.as_bytes())?;
        if !d.note.body.ends_with('\n') {
            writeln!(out)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// `--- seq=N from=S kind=K repo#issue head=SHA at STAMP`, with `to=all` for a
/// broadcast, `base=` and `class=` when set and `delivered=N` on a redelivery.
fn header(d: &Delivery, seat: &Seat) -> String {
    let n = &d.note;
    let mut h = format!("--- seq={} from={}", d.seq, n.sender);
    if &n.recipient != seat {
        h.push_str(&format!(" to={}", n.recipient));
    }
    h.push_str(&format!(" kind={}", n.kind));
    match (&n.repo, n.issue) {
        (Some(r), 0) => h.push_str(&format!(" {r}")),
        (Some(r), i) => h.push_str(&format!(" {r}#{i}")),
        (None, 0) => {}
        (None, i) => h.push_str(&format!(" #{i}")),
    }
    if let Some(x) = &n.head {
        h.push_str(&format!(" head={x}"));
    }
    if let Some(x) = &n.base {
        h.push_str(&format!(" base={x}"));
    }
    if let Some(x) = n.class {
        h.push_str(&format!(" class={x}"));
    }
    if let Some(source) = n.sendback_class {
        h.push_str(&format!(" sendback_class={source}"));
    }
    if n.priority != NotePriority::Normal {
        h.push_str(&format!(" priority={}", n.priority));
    }
    if d.delivered > 1 {
        h.push_str(&format!(" delivered={}", d.delivered));
    }
    h.push_str(&format!(" at {}", n.created_at));
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    #[test]
    fn inbox_info_requires_worker_readiness_and_reports_missing_consumers() {
        let w1 = seat("w1");
        let report = inbox_info_report(
            w1.clone(),
            None,
            InboxInfo {
                consumer: w1.consumer(),
                filter_subjects: vec![w1.builder_subject()],
                ack_floor: 17,
                max_ack_pending: -1,
                shadow_start: None,
            },
        );
        assert_eq!(report.ack_floor, Some(17));
        assert!(!report.b2c_present);
        assert!(!report.ready);
        assert_eq!(report.missing_b2c_subjects, [w1.build_recovery_subject()]);

        let controller = seat("tier-two");
        let info = InboxInfo {
            consumer: Seat::screen().consumer(),
            filter_subjects: vec![
                controller.subject(),
                controller.owner_subject(),
                controller.builder_subject(),
                controller.build_recovery_subject(),
            ],
            ack_floor: 23,
            max_ack_pending: 1,
            shadow_start: None,
        };
        let report = inbox_info_report(Seat::screen(), Some(controller.clone()), info.clone());
        assert!(report.b2c_present);
        assert!(!report.ready);
        let healthy = InboxInfo {
            shadow_start: Some(11),
            ..info
        };
        let report = inbox_info_report(Seat::screen(), Some(controller.clone()), healthy.clone());
        assert!(report.ready);

        for missing in [controller.subject(), controller.owner_subject()] {
            let mut broken = healthy.clone();
            broken.filter_subjects.retain(|subject| subject != &missing);
            let report = inbox_info_report(Seat::screen(), Some(controller.clone()), broken);
            assert!(report.b2c_present);
            assert!(!report.ready, "missing filter {missing}");
        }
        let report = inbox_info_report(
            Seat::screen(),
            Some(controller.clone()),
            InboxInfo {
                max_ack_pending: 2,
                ..healthy
            },
        );
        assert!(report.b2c_present);
        assert!(!report.ready);

        let w9 = seat("w9");
        let report = missing_inbox_info_report(w9.clone(), None);
        assert_eq!(report.consumer, w9.consumer());
        assert_eq!(report.ack_floor, None);
        assert_eq!(report.max_ack_pending, None);
        assert!(report.missing);
        assert!(!report.ready);
        assert_eq!(
            report.missing_b2c_subjects,
            [w9.builder_subject(), w9.build_recovery_subject()]
        );
    }

    #[test]
    fn headers() {
        let mut n = Note::new(seat("w4"), seat("claude"), Kind::Ready, "[codex] Ready");
        n.created_at = "20261127T041100Z".into();
        n.repo = Some("hgl-compiler".into());
        n.issue = 980;
        n.head = Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into());
        let d = Delivery::detached(12, 1, n.clone());
        assert_eq!(
            header(&d, &seat("claude")),
            "--- seq=12 from=w4 kind=ready hgl-compiler#980 head=8a5c3d264c2edbbdaa61530d810bff276c3eebba at 20261127T041100Z"
        );
        let mut b = Note::new(seat("claude"), Seat::broadcast(), Kind::Note, "drain");
        b.created_at = "20261127T041100Z".into();
        let d = Delivery::detached(13, 2, b);
        assert_eq!(
            header(&d, &seat("w1")),
            "--- seq=13 from=claude to=all kind=note delivered=2 at 20261127T041100Z"
        );
        let mut a = Note::new(seat("triage"), seat("w1"), Kind::Assign, "[claude] Assign");
        a.created_at = "20261127T041100Z".into();
        a.repo = Some("hgl-ai".into());
        a.issue = 17;
        a.class = Some(TaskClass::Simple);
        let d = Delivery::detached(14, 1, a.clone());
        let mut high = a;
        high.priority = NotePriority::High;
        assert!(header(&Delivery::detached(15, 1, high), &seat("w1")).contains(" priority=high "));
        assert_eq!(
            header(&d, &seat("w1")),
            "--- seq=14 from=triage kind=assign hgl-ai#17 class=simple at 20261127T041100Z"
        );
    }

    #[test]
    fn printing() {
        let mut n = Note::new(seat("w4"), seat("claude"), Kind::Note, "line one\nline two");
        n.created_at = "20261127T041100Z".into();
        let d = Delivery::detached(5, 1, n);
        let mut text = Vec::new();
        print_delivery(&mut text, &d, false, &seat("claude")).unwrap();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "--- seq=5 from=w4 kind=note at 20261127T041100Z\nline one\nline two\n"
        );
        let mut json = Vec::new();
        print_delivery(&mut json, &d, true, &seat("claude")).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            (
                v["seq"].as_u64(),
                v["delivered"].as_u64(),
                v["sender"].as_str()
            ),
            (Some(5), Some(1), Some("w4"))
        );
    }

    #[test]
    fn ready_is_stamped_from_the_implementor_task_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("task.json"),
            serde_json::json!({
                "seat": "w4", "repo": "alpha", "issue": 980,
                "base": "origin/main", "start": "a", "created_at": "x",
                "families": ["gpt", "claude", "gpt"],
            })
            .to_string(),
        )
        .unwrap();
        let mut note = Note::new(seat("w4"), seat("coord"), Kind::Ready, "[codex] Ready");
        note.repo = Some("alpha".into());
        note.issue = 7;
        note.head = Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into());
        assert!(stamp_ready(&mut note, Some(dir.path())).unwrap());
        note.validate().unwrap();
        let stamp = note.ready_authors.unwrap();
        assert_eq!(stamp.task.issue, 980);
        assert_eq!(
            stamp.families,
            [hgl_ai_proto::Family::Claude, hgl_ai_proto::Family::Gpt]
        );
    }

    #[tokio::test]
    async fn ready_without_a_task_tree_needs_an_open_pull_request() {
        use hgl_ai_gh::exec::{Gh, Output};
        use serde_json::json;

        struct PrReply(&'static str);
        impl Gh for PrReply {
            async fn exec(
                &self,
                args: Vec<String>,
                _: Option<Vec<u8>>,
            ) -> hgl_ai_gh::Result<Output> {
                assert!(args.iter().any(|arg| arg == "repos/test/alpha/pulls/981"));
                Ok(Output {
                    ok: true,
                    stdout: json!({
                        "number": 981, "state": self.0, "merged": false, "draft": false,
                        "mergeable": true, "mergeable_state": "clean", "merge_commit_sha": null,
                        "head": {"sha": "b".repeat(40), "ref": "work"},
                        "base": {"ref": "main"}
                    })
                    .to_string(),
                    ..Default::default()
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.owner = "test".into();
        cfg.github.coord_seat = "bad seat".into();
        cfg.github.repos = vec!["alpha".into()];
        let mut note = Note::new(
            seat("w4"),
            cfg.controller().unwrap(),
            Kind::Ready,
            "[codex] Ready",
        );
        note.repo = Some("alpha".into());
        note.issue = 981;
        note.head = Some("a".repeat(40));
        for task_dir in [None, Some(dir.path())] {
            assert!(!stamp_ready(&mut note, task_dir).unwrap());
            check_retry_ready(&PrReply("open"), &cfg, &note)
                .await
                .unwrap();
            hgl_ai_gh::routing::redirect(&cfg.github, &mut note, &[]).unwrap();
            assert_eq!(note.recipient, cfg.controller().unwrap());
            assert!(note.ready_authors.is_none());
            note.validate().unwrap();
        }
        assert!(
            check_retry_ready(&PrReply("closed"), &cfg, &note)
                .await
                .is_err()
        );
        cfg.github.review_pools.insert(
            "alpha".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![seat("r1")],
                ..Default::default()
            },
        );
        note.repo = Some("Alpha".into());
        assert!(hgl_ai_gh::routing::redirect(&cfg.github, &mut note, &[]).is_err());
        note.issue = 0;
        assert!(
            check_retry_ready(&PrReply("open"), &cfg, &note)
                .await
                .is_err()
        );
        std::fs::write(dir.path().join("task.json"), "{}").unwrap();
        assert!(stamp_ready(&mut note, Some(dir.path())).is_err());
    }

    fn send_args() -> SendArgs {
        SendArgs {
            to: seat("controller"),
            from: None,
            kind: Kind::Note,
            priority: NotePriority::Normal,
            repo: None,
            issue: None,
            head: None,
            branch: None,
            base: None,
            review_base: None,
            class: None,
            over_cap: None,
            second_task: None,
            body: Some("body".into()),
            body_file: None,
        }
    }

    #[test]
    fn legacy_task_headers_are_dropped_with_one_warning_per_send() {
        let mut a = send_args();
        a.from = Some(seat("w3"));
        a.repo = Some("claimed".into());
        a.issue = Some(9);
        a.head = Some("a".repeat(40));
        let ignored = ignored_headers(&a, true);
        assert_eq!(ignored, ["--from", "--repo", "--issue", "--head"]);
        let warning = ignored_warning(&ignored, true).unwrap();
        assert_eq!(warning.matches("warning:").count(), 1, "{warning}");
        assert!(
            warning.contains("ignoring --from, --repo, --issue, --head"),
            "{warning}"
        );
        // A send without legacy flags is quiet.
        let quiet = send_args();
        assert!(ignored_headers(&quiet, true).is_empty());
        assert!(ignored_warning(&[], true).is_none());
        // A turn with no task record keeps the explicit target; only the sender is dropped.
        let mut taskless = send_args();
        taskless.repo = Some("demo".into());
        taskless.issue = Some(7);
        taskless.head = Some("b".repeat(40));
        assert!(ignored_headers(&taskless, false).is_empty());
        taskless.from = Some(seat("w3"));
        assert_eq!(ignored_headers(&taskless, false), ["--from"]);
        assert!(
            ignored_warning(&["--from"], false)
                .unwrap()
                .contains("sets the sender")
        );
    }

    #[test]
    fn a_taskless_draft_carries_the_normalized_target() {
        let a = send_args();
        let mut note = Note::new(seat("r1"), seat("coord"), Kind::Receipt, "{}");
        note.repo = Some("demo".into());
        note.issue = 7;
        // `redirect` filled the target from the receipt body; the draft keeps it.
        assert_eq!(
            draft_target(false, &a, &note),
            (Some("demo".into()), Some(7))
        );
        // A note with no target carries none.
        let mut bare = note.clone();
        bare.repo = None;
        bare.issue = 0;
        assert_eq!(draft_target(false, &a, &bare), (None, None));
        // A task turn keeps the caller's claims; the bridge drops and stamps them.
        let mut claimed = send_args();
        claimed.repo = Some("claimed".into());
        claimed.issue = Some(9);
        assert_eq!(
            draft_target(true, &claimed, &note),
            (Some("claimed".into()), Some(9))
        );
    }

    #[test]
    fn the_turn_takes_its_target_from_the_task_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = send_args();
        a.repo = Some("claimed".into());
        a.issue = Some(9);
        let turn = TurnSend {
            endpoint: "127.0.0.1:1".into(),
            token: "token".into(),
            routes_ready: true,
            seat: seat("w1"),
            task_dir: dir.path().to_path_buf(),
            task: None,
        };
        assert_eq!(turn.task_headers(&a), (Some("claimed".into()), 9));
        assert!(!turn.in_task_turn());
        assert!(!turn.bridge_routes(Kind::Ready));
        let assigned = "c".repeat(40);
        let task: hgl_ai_tree::TaskFile = serde_json::from_value(serde_json::json!({
            "seat": "r1", "repo": "demo", "issue": 4, "review": true,
            "head": assigned, "branch": "review/pr", "base": "origin/main",
            "start": assigned, "created_at": "20261203T000000Z",
        }))
        .unwrap();
        let turn = TurnSend {
            task: Some(task),
            seat: seat("r1"),
            ..turn
        };
        assert_eq!(turn.task_headers(&a), (Some("demo".into()), 4));
        assert!(turn.in_task_turn());
        assert!(turn.bridge_routes(Kind::Ready));
        assert!(!turn.bridge_routes(Kind::Receipt));
        // The reviewer's head is the assigned one, never the merge tree's.
        assert_eq!(turn.head(Kind::Receipt, None).unwrap(), Some(assigned));
        let legacy = TurnSend {
            routes_ready: false,
            ..turn
        };
        assert!(!legacy.bridge_routes(Kind::Ready));
    }

    #[test]
    fn bounded_reads() {
        assert_eq!(read_bounded(&b"abc"[..], "x", 3).unwrap(), "abc");
        assert!(
            read_bounded(&b"abcd"[..], "x", 3)
                .unwrap_err()
                .to_string()
                .contains("limit")
        );
        assert!(read_bounded(&[0xff][..], "x", 3).is_err());
        assert!(duration("5m").is_ok());
        assert!(duration("5x").is_err());
    }
}
