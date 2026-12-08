use anyhow::{Context as _, ensure};
use hgl_ai_bus::{Bus, BusError, Credential, MAX_VALUE_BYTES, read_credential};
use hgl_ai_gh::forge::forgejo::ForgejoForge;
use hgl_ai_gh::sequence::{Binding, Observation, Phase, Plan, Status, TaskSequence, Verdict};
use hgl_ai_gh::{Error, Settings};
use hgl_ai_install::users::Role as HubRole;
use hgl_ai_proto::{TaskKey, build::check_repo, redact::single_line, repo_key};

use super::{Ctx, EXIT_OK, NotReady, note::read_bounded};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args)]
struct Parent {
    #[arg(value_parser = parse_repo)]
    repo: String,
    /// The existing parent issue number.
    issue: u64,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Create a sequence or edit the unstarted tail.
    Register {
        #[command(flatten)]
        parent: Parent,
        /// JSON file with seat, priority {level, source}, and items [{id, instructions, related_issues?}].
        /// Use "-" for standard input.
        #[arg(long, value_name = "FILE")]
        plan: String,
        /// The revision read by status, or 0 on first registration.
        #[arg(long)]
        if_revision: u64,
    },
    /// Bind the current item, refresh its open PR's head, or adopt the next due item.
    Bind {
        #[command(flatten)]
        parent: Parent,
        item: String,
        pr: u64,
        head: String,
        #[arg(long)]
        if_revision: u64,
    },
    /// Show the current item, landing evidence, and whether a successor can start.
    Status(Parent),
}

fn parse_repo(repo: &str) -> Result<String, String> {
    check_repo(repo).map_err(|_| "use a bare repository name".to_string())?;
    Ok(repo_key(repo))
}

fn plan_from(path: &str) -> anyhow::Result<Plan> {
    let text = if path == "-" {
        read_bounded(std::io::stdin().lock(), "sequence plan", MAX_VALUE_BYTES)?
    } else {
        let file = std::fs::File::open(path).context("opening sequence plan")?;
        read_bounded(file, "sequence plan", MAX_VALUE_BYTES)?
    };
    serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "invalid sequence plan JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })
}

fn lift(error: Error) -> anyhow::Error {
    match error {
        Error::Bus(e @ BusError::Conflict { .. }) => NotReady(e.to_string()).into(),
        other => super::gh::lift(other),
    }
}

fn print_status(ctx: &Ctx, status: Option<Status>) -> anyhow::Result<()> {
    if ctx.json {
        println!("{}", serde_json::to_string(&status)?);
        return Ok(());
    }
    let Some(status) = status else {
        println!("No sequence registered.");
        return Ok(());
    };
    let phase = match status.phase {
        Phase::Unbound => "waiting for a PR binding",
        Phase::Waiting => "waiting for the open PR",
        Phase::WaitingForConfirmation => "waiting for landing confirmation",
        Phase::Due => "successor due",
        Phase::Complete => "complete",
        Phase::ParentClosed => "parent issue is closed",
        Phase::ParentUnavailable => "parent issue could not be verified",
    };
    println!(
        "{}#{} {} (revision {})",
        status.task.repo, status.task.issue, phase, status.revision
    );
    println!(
        "Seat {} · {} · {}",
        status.seat,
        status.priority.level,
        single_line(&status.priority.source, 1024)
    );
    println!(
        "Current {} · {}",
        status.current.id,
        single_line(&status.current.instructions, 4096)
    );
    if let Some(binding) = status.binding {
        println!("PR #{} at {}", binding.pr, binding.head);
    }
    match status.evidence {
        Some(Observation::Confirmed(proof)) => println!(
            "Forge merge {} into {} · acknowledged in landed.log at {}",
            proof.merge,
            single_line(&proof.target_branch, 200),
            proof.acknowledged_at
        ),
        Some(Observation::Unconfirmed { reason }) => println!("{reason}"),
        Some(Observation::Open) | None => (),
    }
    if let Some(next) = status.next_due {
        println!(
            "Next due {} · {}",
            next.id,
            single_line(&next.instructions, 4096)
        );
    }
    let dispatch = status.dispatch;
    if let Some(host) = dispatch.host {
        println!("Serving host {}", single_line(&host, 100));
    }
    if let Some(waiver) = dispatch.waiver {
        println!(
            "Percentage waiver recorded in {}",
            single_line(&waiver, 200)
        );
    }
    match dispatch.verdict {
        Verdict::Eligible => println!("{} is eligible for dispatch.", dispatch.item),
        Verdict::Complete => {}
        Verdict::Blocked { reasons } => {
            println!("{} is blocked from dispatch.", dispatch.item);
            for reason in reasons {
                println!(
                    "  {} · {} · since {} · To clear, {}",
                    reason.detail, reason.reference, reason.since, reason.clears
                );
            }
        }
    }
    Ok(())
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let parent = match &args.cmd {
        Cmd::Register { parent, .. } | Cmd::Bind { parent, .. } | Cmd::Status(parent) => parent,
    };
    ensure!(parent.issue > 0, "expected a nonzero parent issue number");
    let task = TaskKey {
        repo: parent.repo.clone(),
        issue: parent.issue,
    };
    let cfg = ctx.load_config()?;
    let credential = read_credential(&cfg.token_file()?)?;
    if !matches!(args.cmd, Cmd::Status(_)) {
        ensure!(
            matches!(&credential, Some(Credential::Nkey { role, .. })
                if matches!(role.as_deref().and_then(|name| name.parse::<HubRole>().ok()),
                    Some(HubRole::Controller | HubRole::Console))),
            "sequence edits need a controller or console hub credential (HGL_AI_HUB_CREDENTIAL)"
        );
    }
    let settings = Settings::from_config(&cfg).map_err(lift)?;
    ensure!(
        settings
            .repos
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(&task.repo)),
        "the parent repository must be configured"
    );
    let resolved = settings.resolved_repo(&task.repo);
    ensure!(
        !resolved.provider.is_github(),
        "sequences require a configured Forgejo repository"
    );
    let full_repo = resolved.full_name();
    let branch = cfg
        .resolve_forge_install()?
        .filter(|install| {
            install
                .repos
                .iter()
                .any(|repo| repo.eq_ignore_ascii_case(&task.repo))
        })
        .map_or_else(|| "main".to_string(), |install| install.main_branch);
    let forge = ForgejoForge::from_resolved(resolved, settings.role_credential_for(&task.repo))
        .map_err(lift)?;
    let bus = Bus::connect_configured(&cfg, credential).await?;
    let sequence = TaskSequence {
        bus: &bus,
        forge: &forge,
        task: &task,
        full_repo: &full_repo,
        target_branch: &branch,
        branch_prefix: &settings.branch_prefix,
    };
    let revision = match args.cmd {
        Cmd::Register {
            plan, if_revision, ..
        } => sequence.register(if_revision, plan_from(&plan)?).await,
        Cmd::Bind {
            item,
            pr,
            head,
            if_revision,
            ..
        } => {
            sequence
                .bind(if_revision, &item, Binding { pr, head })
                .await
        }
        Cmd::Status(_) => {
            print_status(
                ctx,
                sequence
                    .status(&settings, chrono::Utc::now())
                    .await
                    .map_err(lift)?,
            )?;
            return Ok(EXIT_OK);
        }
    }
    .map_err(lift)?;
    if ctx.json {
        println!("{}", serde_json::json!({ "revision": revision }));
    } else {
        println!("revision {revision}");
    }
    Ok(EXIT_OK)
}
