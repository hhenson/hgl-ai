//! `hgl-ai ask`, `thread`, `status`, `decision`: the agents' side of the owner channel
//! (docs/owner.md §6). The owner answers in the console, never here.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use hgl_ai_bus::{Bus, MAX_NOTE_BYTES};
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_owner::{self as owner, Ask, Priority, QOption, ThreadKind};
use hgl_ai_proto::Seat;

use super::note::read_bounded;
use super::{Ctx, EXIT_FAIL, EXIT_OK};

fn text(body: Option<String>, file: Option<PathBuf>, what: &str) -> anyhow::Result<String> {
    match (body, file) {
        (Some(b), _) => Ok(b),
        (None, Some(p)) if p.as_os_str() == "-" => {
            read_bounded(std::io::stdin().lock(), "standard input", MAX_NOTE_BYTES)
        }
        (None, Some(p)) => {
            let f = std::fs::File::open(&p).with_context(|| format!("opening {}", p.display()))?;
            read_bounded(f, &p.display().to_string(), MAX_NOTE_BYTES)
        }
        (None, None) => bail!("give the {what} with --{what} or --{what}-file"),
    }
}

async fn connect(ctx: &Ctx) -> anyhow::Result<Bus> {
    Ok(Bus::connect(&ctx.load_config()?).await?)
}

#[derive(clap::Args)]
pub struct AskArgs {
    /// A short description: the question's title.
    #[arg(long)]
    title: String,
    /// p1 blocks work now, p2 blocks work soon, p3 whenever.
    #[arg(long)]
    priority: Priority,
    /// Defaults to the current task issue (`repo#number`) when run in a task tree.
    #[arg(long, value_name = "R#N")]
    issue: Option<String>,
    #[arg(long)]
    context: Option<String>,
    /// Read the context from FILE, or `-` for standard input.
    #[arg(long, value_name = "FILE")]
    context_file: Option<PathBuf>,
    #[arg(long)]
    question: String,
    /// An option, `LABEL:LINE` (repeatable).
    #[arg(long = "option", value_name = "LABEL:LINE", value_parser = QOption::parse)]
    options: Vec<QOption>,
    /// The label of the option you suggest.
    #[arg(long, value_name = "LABEL")]
    suggest: Option<String>,
    /// Asking seat.
    #[arg(long = "from", value_name = "SEAT", env = "HGL_AI_SEAT")]
    from: Seat,
}

/// `hgl-ai ask`: prints the new question's id.
pub async fn ask(ctx: &Ctx, a: AskArgs) -> anyhow::Result<i32> {
    let context = match (a.context, a.context_file) {
        (None, None) => String::new(),
        (b, f) => text(b, f, "context")?,
    };
    let q = Ask {
        title: a.title,
        priority: a.priority,
        issue: ask_issue(
            a.issue,
            std::env::var_os("HGL_AI_TASK_DIR")
                .as_deref()
                .map(Path::new),
        )?,
        context,
        question: a.question,
        options: a.options,
        suggested: a.suggest,
    };
    q.validate().map_err(anyhow::Error::msg)?;
    let id = owner::ask(&connect(ctx).await?, &a.from, q).await?;
    super::audit::pending("owner question");
    if ctx.json {
        println!("{}", serde_json::json!({ "id": id }));
    } else {
        println!("{id}");
    }
    Ok(EXIT_OK)
}

fn ask_issue(issue: Option<String>, task_dir: Option<&Path>) -> anyhow::Result<Option<String>> {
    match (issue, task_dir) {
        (Some(issue), _) => Ok(Some(issue)),
        (None, Some(dir)) => {
            let task =
                hgl_ai_tree::read_task(dir).context("reading the current task for --issue")?;
            Ok(Some(format!("{}#{}", task.repo, task.issue)))
        }
        (None, None) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r6: a failed `HGL_OWNER` read and a confirmed absence both exited 1. Only a
    /// confirmed absence prints `absent:`; a failed read is an error with no output.
    #[tokio::test]
    async fn only_a_confirmed_absence_says_absent() {
        let i = "20261202T030000Z";
        let id = |s: &str| s.to_string();
        let failed = periodic_outcome(
            async { Err::<Option<(u64, owner::Status)>, _>(anyhow::anyhow!("hub read failed")) },
            i,
            false,
            id,
        )
        .await;
        let err = failed.unwrap_err().to_string();
        assert!(err.contains("do not post this tick"), "{err}");
        let absent = periodic_outcome(async { Ok::<_, anyhow::Error>(None) }, i, false, id)
            .await
            .unwrap();
        assert_eq!(absent, "absent: no periodic status for 20261202T030000Z");
        let status: owner::Status = serde_json::from_value(serde_json::json!({
            "v": 1, "at": "20261202T030500Z", "sender": "controller",
            "body": "Periodic status for 20261202T030000Z\n## Landed"
        }))
        .unwrap();
        let found = periodic_outcome(
            async { Ok::<_, anyhow::Error>(Some((7, status))) },
            i,
            false,
            id,
        )
        .await
        .unwrap();
        assert!(found.starts_with("found: periodic status for 20261202T030000Z (seq 7)"));
        assert!(!found.contains("absent"));
        let json = periodic_outcome(async { Ok::<_, anyhow::Error>(None) }, i, true, id)
            .await
            .unwrap();
        assert_eq!(json, r#"{"found":false,"periodic":"20261202T030000Z"}"#);
    }

    #[test]
    fn ask_defaults_to_the_current_task_and_preserves_an_explicit_issue() {
        let dir = tempfile::tempdir().unwrap();
        let task = serde_json::from_value(serde_json::json!({
            "seat": "w1", "repo": "example", "issue": 42, "base": "origin/main",
            "start": "0".repeat(40), "created_at": "20261201T000000Z"
        }))
        .unwrap();
        hgl_ai_tree::write_task(dir.path(), &task).unwrap();
        assert_eq!(
            ask_issue(None, Some(dir.path())).unwrap().as_deref(),
            Some("example#42")
        );
        assert_eq!(
            ask_issue(Some("elsewhere#7".into()), Some(dir.path()))
                .unwrap()
                .as_deref(),
            Some("elsewhere#7")
        );
        assert_eq!(ask_issue(None, None).unwrap(), None);
    }
}

#[derive(clap::Args)]
pub struct ThreadArgs {
    #[command(subcommand)]
    cmd: ThreadCmd,
}

#[derive(clap::Subcommand)]
enum ThreadCmd {
    /// Resolve a Forgejo review thread in a controller inbox turn. Requires a full HEAD.
    Resolve {
        #[arg(value_parser = super::repo_arg)]
        repo: String,
        pr: u64,
        /// Starter comment ID on this pull request.
        thread: u64,
        head: String,
        /// Disposition to post, or - for standard input.
        #[arg(long, value_name = "FILE")]
        body_file: PathBuf,
    },
    /// Threads, open questions first by priority (`id state kind priority issue title opened`).
    List {
        /// Only open threads.
        #[arg(long)]
        open: bool,
        #[arg(long)]
        kind: Option<ThreadKind>,
        /// Only threads whose description, issue or id contains TEXT.
        #[arg(long, value_name = "TEXT")]
        search: Option<String>,
    },
    /// One thread in full; exit status 1 when there is none.
    Show { id: String },
    /// Reply in a thread.
    Reply {
        id: String,
        #[arg(long)]
        body: Option<String>,
        /// Read the body from FILE, or `-` for standard input.
        #[arg(long, value_name = "FILE")]
        body_file: Option<PathBuf>,
        #[arg(long = "from", value_name = "SEAT", env = "HGL_AI_SEAT")]
        from: Seat,
    },
    /// Withdraw an open question.
    Withdraw {
        id: String,
        #[arg(long, default_value = "")]
        reason: String,
        #[arg(long = "from", value_name = "SEAT", env = "HGL_AI_SEAT")]
        from: Seat,
    },
}

pub async fn thread(ctx: &Ctx, a: ThreadArgs) -> anyhow::Result<i32> {
    match a.cmd {
        ThreadCmd::Resolve {
            repo,
            pr,
            thread,
            head,
            body_file,
        } => {
            use hgl_ai_bridge::note_send;
            use hgl_ai_proto::review_thread::{Outcome, Resolve};

            let endpoint = std::env::var(note_send::ENDPOINT_ENV)
                .context("thread resolve requires the controller's bridge endpoint")?;
            let token = std::env::var(note_send::TOKEN_ENV)
                .context("thread resolve requires the bridge's turn token")?;
            let draft = Resolve {
                repo,
                pr,
                thread,
                head,
                reply: text(None, Some(body_file), "body")?,
            };
            draft.validate().map_err(anyhow::Error::msg)?;
            let answer = note_send::submit_resolution(&endpoint, &token, draft)
                .await
                .map_err(anyhow::Error::msg)?;
            if ctx.json {
                println!("{}", serde_json::to_string(&answer)?);
            } else {
                match &answer {
                    Outcome::Resolved => println!("resolved"),
                    Outcome::AlreadyResolved => println!("already resolved"),
                    Outcome::Forbidden => eprintln!("thread resolution forbidden"),
                    Outcome::NotFound => eprintln!("thread not found on this pull request"),
                    Outcome::StaleHead { head } => eprintln!("stale head, current head is {head}"),
                    Outcome::HeadMovedAfterWrite { operation, head } => {
                        eprintln!("{operation} was written, then the head moved to {head}")
                    }
                    Outcome::FindingChanged {
                        during,
                        reply_acknowledged,
                    } => {
                        if *reply_acknowledged {
                            eprintln!("Forgejo acknowledged the disposition");
                        }
                        eprintln!("finding changed during {during}, read the thread again")
                    }
                    Outcome::Indeterminate { reply_acknowledged } => {
                        let effect = if *reply_acknowledged {
                            "Forgejo acknowledged the disposition"
                        } else {
                            "the disposition may have been posted"
                        };
                        eprintln!(
                            "Resolution indeterminate, {effect}. Check the thread and head before retrying."
                        );
                    }
                }
            }
            return Ok(match answer {
                Outcome::Resolved | Outcome::AlreadyResolved => EXIT_OK,
                _ => super::EXIT_NOT_READY,
            });
        }
        ThreadCmd::List { open, kind, search } => {
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            let all = owner::by_urgency(owner::list(&bus).await?);
            for t in all.iter().filter(|t| {
                (!open || t.is_open())
                    && kind.is_none_or(|k| t.kind == k)
                    && search.as_deref().is_none_or(|q| t.matches(q))
            }) {
                if ctx.json {
                    println!("{}", serde_json::to_string(t)?);
                } else {
                    println!("{}\t{}", t.line(), cfg.owner.timezone.stamp(&t.created_at));
                }
            }
        }
        ThreadCmd::Show { id } => {
            let Some(t) = owner::show_full(&connect(ctx).await?, &id).await? else {
                eprintln!(
                    "hgl-ai: no thread {id} (a question just asked appears once the console has indexed it)"
                );
                return Ok(EXIT_FAIL);
            };
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&t)?);
            } else {
                print!("{}", t.render());
            }
        }
        ThreadCmd::Reply {
            id,
            body,
            body_file,
            from,
        } => {
            let body = text(body, body_file, "body")?;
            let seq = owner::reply(&connect(ctx).await?, &from, &id, &body).await?;
            println!("seq {seq}");
        }
        ThreadCmd::Withdraw { id, reason, from } => {
            let seq = owner::withdraw(&connect(ctx).await?, &from, &id, &reason).await?;
            println!("seq {seq}");
        }
    }
    Ok(EXIT_OK)
}

#[derive(clap::Args)]
pub struct StatusArgs {
    #[command(subcommand)]
    cmd: StatusCmd,
}

#[derive(clap::Subcommand)]
enum StatusCmd {
    /// Post a status report for the owner (Markdown).
    Post {
        #[arg(long)]
        body: Option<String>,
        /// Read the body from FILE, or `-` for standard input.
        #[arg(long, value_name = "FILE")]
        body_file: Option<PathBuf>,
        #[arg(long = "from", value_name = "SEAT", env = "HGL_AI_SEAT")]
        from: Seat,
    },
    /// Recent status reports, newest first.
    List {
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long, default_value_t = 20)]
        max: usize,
        /// Only the periodic report for this interval (`YYYYMMDDTHHMMSSZ`, tick step 7),
        /// read from every report since it began. Prints `found: …` or, a confirmed
        /// absence, `absent: …`; both exit 0. A failed or incomplete read (an unreachable
        /// hub, an unreadable report) exits non-zero and prints neither: post only on
        /// `absent:`.
        #[arg(long, value_name = "INTERVAL", conflicts_with_all = ["days", "max"])]
        periodic: Option<String>,
    },
}

pub async fn status(ctx: &Ctx, a: StatusArgs) -> anyhow::Result<i32> {
    match a.cmd {
        StatusCmd::Post {
            body,
            body_file,
            from,
        } => {
            let body = text(body, body_file, "body")?;
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            let mut body = body;
            let mut paused = Vec::new();
            let now = chrono::Utc::now().timestamp();
            for e in bus.power_entries().await? {
                let power = e.effective(now);
                if let Some(state) = power.paused()
                    && !e.presence.released
                {
                    let label = match e.presence.member {
                        hgl_ai_bus::power::ServiceRecord::Bridge(h) => h.host,
                        hgl_ai_bus::power::ServiceRecord::Builder(b) => b.label,
                    };
                    paused.push(format!("{label} {state}"));
                }
            }
            for node in bus.main_nodes().await? {
                if node.last_seen().is_some() {
                    body.push_str(&format!(
                        "\n{}: {}",
                        node.host,
                        node.record().policy.label()
                    ));
                }
            }
            if !paused.is_empty() {
                body.push_str(&format!(
                    "\n\nPaused hosts and builders: {}",
                    paused.join(", ")
                ));
            }
            let seq = if from == cfg.controller()? && !cfg.github.repos.is_empty() {
                let settings = hgl_ai_gh::Settings::from_config(&cfg)?;
                append_landing_times(&cfg, &bus, &settings, &mut body).await;
                hgl_ai_gh::review_record::post_status(&bus, &settings, &from, &body, || {
                    super::gh::configured_gh(&cfg, GhLaunch::Operator).ok()
                })
                .await?
            } else {
                owner::status_post(&bus, &from, &body).await?
            };
            super::audit::status();
            println!("seq {seq}");
        }
        StatusCmd::List {
            periodic: Some(interval),
            ..
        } => {
            let start = hgl_ai_proto::parse_stamp(&interval)
                .ok_or_else(|| anyhow::anyhow!("--periodic: use a UTC stamp, YYYYMMDDTHHMMSSZ"))?;
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            let tz = cfg.owner.timezone;
            let out = periodic_outcome(
                owner::periodic_status(&bus, start, &interval),
                &interval,
                ctx.json,
                |at| tz.stamp(at),
            )
            .await?;
            println!("{out}");
        }
        StatusCmd::List { days, max, .. } => {
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            let since = chrono::Utc::now() - chrono::Duration::days(days.max(1));
            for (seq, s) in owner::statuses(&bus, since, max).await? {
                if ctx.json {
                    println!("{}", serde_json::json!({"seq": seq, "status": s}));
                } else {
                    println!(
                        "--- {} from {} (seq {seq}) ---\n{}",
                        cfg.owner.timezone.stamp(&s.at),
                        s.sender,
                        s.body.trim_end()
                    );
                }
            }
        }
    }
    Ok(EXIT_OK)
}

/// How long yesterday's landing table may hold up a status report.
const LANDING_TIMES_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

/// Add yesterday's landing-time table to the controller's first report of the day
/// (hgl-ai#1740). A read that fails leaves the report as it is; the next one tries again.
async fn append_landing_times(
    cfg: &hgl_ai_config::Config,
    bus: &Bus,
    settings: &hgl_ai_gh::Settings,
    body: &mut String,
) {
    let Ok(gh) = super::gh::configured_gh(cfg, GhLaunch::Operator) else {
        eprintln!("landing times left out: the forge is not configured");
        return;
    };
    let section = hgl_ai_gh::review_record::timeline::status_section(
        bus,
        |repo| hgl_ai_gh::forge::for_repo(&gh, settings, repo).map_err(Box::new),
        settings,
        cfg.owner.timezone,
        chrono::Utc::now(),
    );
    match tokio::time::timeout(LANDING_TIMES_WAIT, section).await {
        Ok(Ok(Some(table))) => {
            body.push_str("\n\n");
            body.push_str(&table);
        }
        Ok(Ok(None)) => {}
        // Its own refusals name what was not read; other errors may carry forge text.
        Ok(Err(e @ hgl_ai_gh::Error::Invalid(_))) => eprintln!("landing times left out: {e}"),
        Ok(Err(_)) | Err(_) => eprintln!("landing times left out: its records were not read"),
    }
}

/// Tick step 7's lookup as printed: `found: …` or `absent: …`, both exit 0. A read that
/// fails is an error (a non-zero exit, nothing on standard output), never an absence, so
/// only a confirmed `absent:` lets the controller post the periodic report.
async fn periodic_outcome<E: Into<anyhow::Error>>(
    lookup: impl std::future::Future<Output = Result<Option<(u64, owner::Status)>, E>>,
    interval: &str,
    json: bool,
    stamp: impl Fn(&str) -> String,
) -> anyhow::Result<String> {
    let found = lookup.await.map_err(Into::into).with_context(|| {
        format!("could not read the status reports for {interval}; do not post this tick")
    })?;
    Ok(match (found, json) {
        (Some((seq, s)), true) => {
            serde_json::json!({"periodic": interval, "found": true, "seq": seq, "status": s})
                .to_string()
        }
        (None, true) => serde_json::json!({"periodic": interval, "found": false}).to_string(),
        (Some((seq, s)), false) => format!(
            "found: periodic status for {interval} (seq {seq})\n--- {} from {} ---\n{}",
            stamp(&s.at),
            s.sender,
            s.body.trim_end()
        ),
        (None, false) => format!("absent: no periodic status for {interval}"),
    })
}

#[derive(clap::Args)]
pub struct DecisionArgs {
    #[command(subcommand)]
    cmd: DecisionCmd,
}

#[derive(clap::Subcommand)]
enum DecisionCmd {
    /// Append a judgement a later turn needs to `decisions.log` (`-`: standard input).
    Add {
        line: String,
        #[arg(long = "from", value_name = "SEAT", env = "HGL_AI_SEAT")]
        from: Seat,
    },
    /// The newest lines of `decisions.log`.
    Tail {
        #[arg(default_value_t = 50)]
        n: usize,
    },
}

pub async fn decision(ctx: &Ctx, a: DecisionArgs) -> anyhow::Result<i32> {
    match a.cmd {
        DecisionCmd::Add { line, from } => {
            let line = if line == "-" {
                read_bounded(std::io::stdin().lock(), "standard input", 4096)?
            } else {
                line
            };
            if line.trim().is_empty() {
                bail!("an empty line");
            }
            let stamped = format!("{} {from}: {}", hgl_ai_proto::utc_now_stamp(), line.trim());
            owner::decision_append(&connect(ctx).await?, &stamped).await?;
            super::audit::decision(line.trim());
        }
        DecisionCmd::Tail { n } => {
            let cfg = ctx.load_config()?;
            let bus = Bus::connect(&cfg).await?;
            for l in owner::decisions_tail(&bus, n).await? {
                if ctx.json {
                    println!("{}", serde_json::to_string(&l)?);
                } else {
                    println!("{}", cfg.owner.timezone.line(&l));
                }
            }
        }
    }
    Ok(EXIT_OK)
}
