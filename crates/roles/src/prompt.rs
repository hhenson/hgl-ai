//! The prompt of one turn: a short preamble, shared state when set, then each note.

use std::fmt::Write as _;

use hgl_ai_proto::precheck::{RuleList, Status, StoredRules};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Family, Kind, Note, Role, Runtime, Seat, TaskClass};
use hgl_ai_tree::TaskFile;

use hgl_ai_bridge::bus::PromptBus;

/// A builder's receipt or coordinator build-recovery expiry reaches a task as the same
/// bounded summary the CLI prints. Completion references are resolved into `resolved_receipts`
/// before prompt construction and rendered there.
pub(crate) fn render_receipt(note: &hgl_ai_proto::Note) -> Option<String> {
    if note.kind != Kind::Receipt {
        return None;
    }
    if note.sender.as_str().starts_with("builder-") {
        let summary: hgl_ai_proto::build::Summary = serde_json::from_str(note.body.trim()).ok()?;
        return Some(hgl_ai_proto::render::render(&summary));
    }
    if let Ok(hgl_ai_proto::build::BuildRecovery::Expired { summary, .. }) =
        serde_json::from_str::<hgl_ai_proto::build::BuildRecovery>(note.body.trim())
    {
        return Some(hgl_ai_proto::render::render(&summary));
    }
    None
}

/// Upper bound of the whole prompt, which goes on the agent's stdin: one note at the bus's
/// limit fits whole beside the preamble; the notes of a batch share it.
pub const MAX_PROMPT: usize = hgl_ai_bus::MAX_NOTE_BYTES + (64 << 10);

pub struct Context<'a> {
    /// Informational deliveries carried by a console tick, excluded from its triggers.
    pub deferred: &'a [Item<'a>],
    pub host: &'a str,
    pub seat: &'a Seat,
    /// The controller's seat (`[github] controller`), named so replies reach it.
    pub controller: Option<&'a Seat>,
    pub role: Role,
    pub runtime: Runtime,
    pub family: Family,
    pub model: &'a str,
    /// The task's class (docs/roles.md §3, PROTO-21).
    pub class: Option<TaskClass>,
    /// The task's `task.json`; `None` for a turn in the seat's inbox directory.
    pub task: Option<&'a TaskFile>,
    /// The pushed head used to prepare a PR verdict turn.
    pub pushed_pr_head: Option<&'a str>,
    /// `HGL_STATE/hold`, when present.
    pub hold: Option<&'a str>,
    /// `HGL_STATE/mode`, when present.
    pub mode: Option<&'a str>,
    /// The rendered active rules for this implementor turn, or the fallback on absence.
    pub author_checklist: Option<&'a str>,
    /// The runbook and fleet policy of a headless controller turn
    /// ([`load_controller_runbook`]).
    pub controller_runbook: Option<&'a str>,
    /// Failed runs since the controller's last batch, with their stream sequence and
    /// publish time (hgl-ai#1023).
    pub failed_events: &'a [(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)],
    /// Soft-limit warnings awaiting one controller decision (hgl-ai#1670).
    pub soft_limit_events: &'a [(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)],
    /// Most failed events one batch carries; a full batch says the rest follow.
    pub controller_failed_max: usize,
    /// The periodic status cadence of that runbook, in seconds; absent: every tick.
    pub status_post_secs: Option<u64>,
    /// An implementor tree whose branch the bridge commits and pushes (`[bridge] work`).
    pub work: Option<Work<'a>>,
    /// Resolved build summaries for protected build receipts and coordinator recovery notices.
    pub resolved_receipts: &'a hgl_ai_bridge::turn::ResolvedSummaries,
    /// This host's `[builder] worktree`: an implementor's `hgl-ai build run` goes to the
    /// host's builder and returns (hgl-ai#1797).
    pub builder_worktree: bool,
    /// A controller turn's `Seat builds: ...` line from the live host records
    /// ([`hgl_ai_proto::seat_builds_line`], hgl-ai#1797).
    pub seat_builds: Option<&'a str>,
    /// The other trees of the review set this turn reviews (hgl-ai#1769): each
    /// directory and its `task.json`.
    pub set: &'a [(std::path::PathBuf, TaskFile)],
}

/// An implementor's build line with `[builder] worktree = true` (hgl-ai#1797): the build
/// lives in the builder, so ending the turn loses nothing.
pub const BUILDS_TO_BUILDER: &str = "`hgl-ai build run` sends this worktree to the builder and \
     returns. End the turn after it; the build's receipt starts your next turn with the summary. \
     Do not wait in the turn and do not run `build wait`.";

/// An implementor's build line without it: the build lives in the turn's own processes.
pub const BUILDS_IN_TURN: &str = "Run local builds in the foreground, never background them in \
     the shell; wait for and report their summaries before ending the turn.";

/// The built-in runbook, the fallback when the hub holds no readable `controller.runbook`
/// (OWN-7). `hgl-ai runbook publish` publishes the same source with the fleet policy.
pub const BUILTIN_RUNBOOK: &str = include_str!("../../../skill/controller-runbook.md");

pub use hgl_ai_config::fleet::{MAX_POLICY, render as fleet_policy};

/// The runbook text of a controller turn and the revision it runs under: the hub's
/// `controller.runbook` (one versioned document, OWN-7), or revision 0, the built-in
/// runbook with this host's fleet policy, when the hub has none or it is unreadable.
pub fn controller_runbook(
    hub: Option<&hgl_ai_proto::runbook::Runbook>,
    cfg: &hgl_ai_config::Config,
) -> ControllerRunbook {
    let (text, revision) = match hub {
        Some(r) => (
            format!(
                "Runbook revision {} from hub state `{}` (by {}, {}; {}):\n{}\n",
                r.revision,
                hgl_ai_proto::runbook::KEY,
                single_line(&r.author, 128),
                r.date,
                single_line(&r.source, 256),
                r.text.trim_end()
            ),
            r.revision,
        ),
        None => (
            format!(
                "Runbook revision 0: the bridge's built-in fallback (no readable hub `{}`); \
                 say so in your status.\n{}{}",
                hgl_ai_proto::runbook::KEY,
                BUILTIN_RUNBOOK,
                fleet_policy(cfg)
            ),
            0,
        ),
    };
    let status_post_secs = match hub {
        Some(r) => r.status_post_secs,
        None => cfg
            .fleet
            .status_post_every
            .as_deref()
            .and_then(hgl_ai_config::parse_duration)
            .map(|d| d.as_secs()),
    };
    ControllerRunbook {
        text,
        revision,
        status_post_secs,
    }
}

/// What a controller turn runs under: the runbook text, its revision (0: built-in) and
/// its periodic status cadence in seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerRunbook {
    pub text: String,
    pub revision: u64,
    pub status_post_secs: Option<u64>,
}

/// Each tick's periodic status interval (tick step 7), computed here so the decision does
/// not depend on telling a periodic report from a landing report by its time.
fn tick_lines(notes: &[Item], cadence: Option<u64>) -> String {
    let mut s = String::new();
    for (_, _, n) in notes {
        if n.kind != hgl_ai_proto::Kind::Tick {
            continue;
        }
        let Some(at) = hgl_ai_proto::parse_stamp(&n.created_at) else {
            continue;
        };
        let interval = hgl_ai_proto::runbook::periodic_interval(at, cadence);
        let _ = writeln!(
            s,
            "Tick {}: its periodic status interval is {interval}. Run \
             `hgl-ai status list --periodic {interval}`. Only when it prints `absent:` (and \
             exits 0) post the periodic report with the first line \
             `Periodic status for {interval}`. On `found:` do not post; on any error or \
             non-zero exit do not post either (the next tick asks again). Other reports (a \
             landing, a blocked seat) never count, however many there are.",
            n.created_at
        );
    }
    s
}

/// Read the last committed runbook and cadence for a controller turn.
/// Without a verifiable document, warn and use the built-in revision 0.
pub async fn load_controller_runbook(
    bus: &impl PromptBus,
    seat: &Seat,
    cfg: &hgl_ai_config::Config,
) -> ControllerRunbook {
    let hub = match bus.state_get(hgl_ai_proto::runbook::KEY).await {
        Ok(Some(v)) => match hgl_ai_proto::runbook::Runbook::parse(&v) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(%seat, error = %single_line(&e, 256), "invalid hub runbook; using the built-in runbook");
                None
            }
        },
        Ok(None) => {
            tracing::warn!(%seat, "no hub runbook; using the built-in runbook");
            None
        }
        Err(_) => {
            tracing::warn!(%seat, "could not read the hub runbook; using the built-in runbook");
            None
        }
    };
    // The revision a turn records must name its archived text (hgl-ai#728): a current
    // document without a matching archive is not used.
    let hub = match hub {
        Some(r) => {
            let key = hgl_ai_proto::runbook::revision_key(r.revision);
            match bus.state_get(&key).await {
                Ok(Some(v)) if hgl_ai_proto::runbook::Runbook::parse(&v).is_ok_and(|a| a == r) => {
                    Some(r)
                }
                // Publication advances by one and cannot advance again before
                // archiving. A missing archive leaves exactly one predecessor
                // to check, even on a cold start. Never skip a gap or treat a
                // conflicting archive or read error as an interrupted write.
                Ok(None) if r.revision > 1 => {
                    let previous = r.revision - 1;
                    let key = hgl_ai_proto::runbook::revision_key(previous);
                    let archived = bus
                        .state_get(&key)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|v| hgl_ai_proto::runbook::Runbook::parse(&v).ok())
                        .filter(|a| a.revision == previous);
                    tracing::warn!(
                        %seat, pending = r.revision,
                        serving = archived.as_ref().map_or(0, |a| a.revision),
                        "hub runbook archive missing; reconcile publication"
                    );
                    archived
                }
                _ => {
                    tracing::warn!(%seat, revision = r.revision, "hub runbook does not match its archive; using the built-in runbook");
                    None
                }
            }
        }
        None => None,
    };
    let mut runbook = controller_runbook(hub.as_ref(), cfg);
    let caps = bus
        .state_get(hgl_ai_proto::capacity::KEY)
        .await
        .ok()
        .flatten()
        .and_then(|text| {
            hgl_ai_proto::capacity::Snapshot::read(&text, chrono::Utc::now().timestamp())
        });
    annotate_caps(&mut runbook.text, caps.as_ref());
    tracing::info!(%seat, revision = runbook.revision, "controller turn runbook");
    runbook
}

/// Annotate only the generated policy line, whether published or built in. Never
/// change the limits in the archived runbook or give a stale count as current.
fn annotate_caps(text: &mut String, snapshot: Option<&hgl_ai_proto::capacity::Snapshot>) {
    const PREFIX: &str = "- Open-PR caps: ";
    let Some((start, line)) = text
        .rmatch_indices(PREFIX)
        .filter(|(i, _)| *i == 0 || text[..*i].ends_with('\n'))
        .find_map(|(i, _)| {
            Some((
                i + PREFIX.len(),
                text[i + PREFIX.len()..]
                    .lines()
                    .next()?
                    .strip_suffix("; other repositories uncapped.")?,
            ))
        })
    else {
        return;
    };
    let entries = line
        .split(", ")
        .map(|entry| {
            let row = entry.split_once(' ').and_then(|(name, limit)| {
                let row = snapshot?.repos.get(name)?;
                (row.cap? == limit.parse::<u32>().ok()?).then_some(row)
            });
            match row {
                Some(r) => format!(
                    "{entry} ({} held, {} clean, {} owner PRs separate at coordinator observation)",
                    r.count,
                    r.pulls.iter().filter(|p| !p.owner && p.clean).count(),
                    r.pulls.iter().filter(|p| p.owner).count()
                ),
                None => format!("{entry} (cap not read)"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    text.replace_range(start..start + line.len(), &entries);
}

/// The distinct note kinds of a batch, in order: the runbook lines this turn follows.
fn triggers(notes: &[Item]) -> String {
    let mut kinds: Vec<String> = Vec::new();
    for (_, _, n) in notes {
        let k = if n.sender.is_owner() {
            format!("{} from the owner", n.kind)
        } else {
            n.kind.to_string()
        };
        if !kinds.contains(&k) {
            kinds.push(k);
        }
    }
    kinds.join(", ")
}

/// The bridge's commit steps in this tree (docs/protocol.md PROTO-28).
#[derive(Debug, Clone, Copy)]
pub struct Work<'a> {
    /// Why the last step left the tree as it was or kept its commit local (`work.json`).
    pub held: Option<&'a str>,
}

const CHECKLIST_INTRO: &str =
    "Before `ready`, answer each item by ID in the Ready body with `n/a` or what you ran:\n";
const FALLBACK_CHECKLIST: &str = "\
    - PC-10 Restart: stop between durable writes; restart and check each step finishes once.\n\
    - PC-11 Race: run two turns or processes on one key; protect read, decide and write with one lock or revision check.\n\
    - PC-1 Stale head: check verdicts, checks, labels and receipts against the exact current head and main when acting; test that an intervening push is refused.\n\
    - PC-12 Foreign sender: test that only allowed authors' GitHub text is acted on and sender identity is authenticated.\n\
    - PC-4 Secrets: check that untrusted titles, branches, bodies and logs are bounded, escaped and redacted before output, including errors.\n\
    - PC-22 Proof: name a test that fails without the fix; report validation scope (unit tests or live NATS JetStream).\n";

pub(crate) async fn load_author_checklist(
    bus: &impl PromptBus,
    seat: &Seat,
    owner: &str,
    repo: Option<&str>,
) -> Option<String> {
    match bus.precheck_rules_get().await {
        Ok(Some((value, revision))) => {
            let full = repo.map(|repo| format!("{owner}/{repo}"));
            match author_checklist(&value, revision, repo.zip(full.as_deref())) {
                Ok(checklist) => return Some(checklist),
                Err(()) => {
                    tracing::warn!(%seat, "invalid hub rules; using the fallback author checklist")
                }
            }
        }
        Ok(None) => {}
        Err(_) => {
            tracing::warn!(%seat, "could not read hub rules; using the fallback author checklist")
        }
    }
    None
}

fn author_checklist(value: &str, revision: u64, repo: Option<(&str, &str)>) -> Result<String, ()> {
    let stored: StoredRules = serde_json::from_str(value).map_err(|_| ())?;
    let list = RuleList {
        rules: stored.rules,
    };
    list.validate().map_err(|_| ())?;
    let mut text = format!("Author checklist from hub rules revision {revision}.\n");
    let rules: Vec<_> = list
        .rules
        .iter()
        .filter(|r| {
            matches!(r.status, Status::Active)
                && repo.map_or_else(
                    || r.repos.is_none(),
                    |(repo, full)| r.applies_to_repo(repo, full),
                )
        })
        .collect();
    if rules.is_empty() {
        text.push_str("No active checklist rules apply to this turn.\n");
    } else {
        text.push_str(CHECKLIST_INTRO);
        for rule in rules {
            let _ = writeln!(
                text,
                "- {}: {}",
                rule.id,
                single_line(rule.ask.trim(), 1024)
            );
        }
    }
    Ok(text)
}

/// What a reviewer is told about its round, from the request's stamp in `task.json`
/// (hgl-ai#1798, docs/roles.md "Review rounds"): the same text for every repository. A tree
/// without a stamp (a request sent before stamping) is told no round, never round 2.
fn review_rounds(t: &TaskFile) -> String {
    let Some(stamp) = t.stamp.as_ref().filter(|stamp| stamp.validate().is_ok()) else {
        return "This review request carries no round: read docs/roles.md, Review rounds.\n".into();
    };
    let head = t.head.as_deref().unwrap_or("?");
    let mut s = String::new();
    if let Some(base) = &stamp.review_base {
        let _ = writeln!(
            s,
            "Review the stack delta from `{base}` to `{head}`. Include `review_base` with that predecessor in the receipt."
        );
    }
    match stamp.earlier.as_deref() {
        None => s.push_str(
            "This is your first review of this pull request. Read the whole diff and report \
             every finding now, each with its file and line and P1, P2 or P3. A finding you \
             could have made now and make in a later round is a review fault.\n",
        ),
        Some(earlier) => {
            let focused = earlier != head
                && stamp.earlier_scope.as_ref().is_some_and(|(main, base)| {
                    t.main.as_ref() == Some(main) && base == &stamp.review_base
                });
            if !focused {
                let _ = writeln!(
                    s,
                    "This is round {}. Review the whole assigned diff and check each finding below. The prior review does not establish the same scope.",
                    stamp.round
                );
            } else {
                let _ = writeln!(
                    s,
                    "This is round {}. You reviewed `{earlier}`. Check each finding listed below \
                 against `git diff {earlier} {head}`, and that diff for regressions. Do not \
                 review the rest again. A new finding outside that diff: P1, report it; P2 or \
                 P3, file it as a follow-up issue and name the issue in the receipt; it does \
                 not hold the pull request.",
                    stamp.round
                );
                if stamp.round >= 3 {
                    s.push_str(
                        "After round 2 a P2 outside the fix's diff is a follow-up issue, by the \
                     owner's rule.\n",
                    );
                }
                s.push_str(
                    "If the fix went beyond the findings, say so in the receipt and review what \
                 was added in full (hgl-ai#118).\n",
                );
                if !t.earlier_fetched {
                    let _ = writeln!(
                        s,
                        "The commit `{earlier}` is not in this checkout (the remote no longer has it): \
                     `git diff` against it fails. The round is still {}; check the findings against \
                     the current diff.",
                        stamp.round
                    );
                }
            }
            for f in &stamp.findings {
                let _ = writeln!(
                    s,
                    "- Findings receipt {} by {} ({}): {}",
                    f.seq,
                    f.reviewer,
                    single_line(&f.link, hgl_ai_proto::review_stamp::MAX_FINDING_LINK),
                    single_line(&f.text, hgl_ai_proto::review_stamp::MAX_FINDING_TEXT),
                );
            }
        }
    }
    s
}

/// The members of a review set turn (hgl-ai#1769) and what the reviewer owes each.
fn review_set(t: &TaskFile, set: &[(std::path::PathBuf, TaskFile)]) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "This turn reviews a set of {} pull requests of {}, each in its own tree merged onto          main. For each one: review its diff, post its own review at its exact head, and send          its own receipt (the PROTO-19 JSON naming that pull request and head); the bridge          stamps the head from that member's tree. A finding that needs two members is charged          to the one whose diff holds it. Each member is round 1: report every finding now.",
        set.len() + 1,
        t.repo
    );
    let _ = writeln!(
        s,
        "- {}#{} at {}: the current directory",
        t.repo,
        t.issue,
        t.head.as_deref().unwrap_or("?")
    );
    for (dir, m) in set {
        let _ = write!(
            s,
            "- {}#{} at {}: `{}`",
            m.repo,
            m.issue,
            m.head.as_deref().unwrap_or("?"),
            dir.join("src").display()
        );
        if m.conflicts.is_empty() {
            s.push('\n');
        } else {
            let _ = writeln!(
                s,
                " (does NOT merge onto main: {}; the tree is at the head)",
                m.conflicts.join(", ")
            );
        }
    }
    s
}

/// One delivered note: stream sequence, delivery count, the note.
pub type Item<'a> = (u64, u64, &'a Note);

pub fn build(c: &Context, notes: &[Item]) -> String {
    let deferred = c.deferred;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "You are seat `{}` ({}) on host `{}`, running {} with {} model `{}`. The hgl-ai bridge started this turn for the notes below.",
        c.seat, c.role, c.host, c.runtime, c.family, c.model
    );
    match c.task {
        Some(t) if t.review => {
            let head = t.head.as_deref().unwrap_or("?");
            let main = t.main.as_deref().unwrap_or("?");
            let _ = writeln!(
                s,
                "Task: review of {}#{} at {head}, merged onto {} ({main}); the detached checkout is the current directory.",
                t.repo, t.issue, t.base
            );
            if !t.conflicts.is_empty() {
                let _ = writeln!(
                    s,
                    "The head does NOT merge onto main (conflicts: {}); the tree is at the head itself. Report that in your receipt.",
                    t.conflicts.join(", ")
                );
            }
        }
        Some(t) => {
            let plain = |name: &str| {
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/_.+-@".contains(&b))
            };
            match t.branch.as_deref().filter(|b| plain(b)) {
                Some(branch) => {
                    let _ = writeln!(
                        s,
                        "Task: {}#{} on branch `{branch}` from {}; the checkout is the current directory.",
                        t.repo, t.issue, t.base
                    );
                    if let Some(local) = t.local_branch.as_deref() {
                        if plain(local) {
                            let _ = writeln!(
                                s,
                                "Its local branch is `{local}`; push with `git push origin HEAD:{branch}`."
                            );
                        } else {
                            let _ = writeln!(s, "Push with `git push origin HEAD:{branch}`.");
                        }
                    }
                }
                None => {
                    let _ = writeln!(
                        s,
                        "Task: {}#{}; the checkout is the current directory. See `branch` in the task directory's `task.json` for the destination ref when pushing HEAD.",
                        t.repo, t.issue
                    );
                }
            }
        }
        None => {
            let _ = writeln!(s, "No task: this turn runs in the seat's inbox directory.");
        }
    }
    if let Some(w) = c.work {
        s.push_str(
            "The bridge commits and pushes this branch: what the turn leaves is committed \
             (`wip:` subject) and pushed when it ends. `hgl-ai work checkpoint --message-file F` \
             commits every change now with your message and pushes; `hgl-ai work status` shows \
             the branch, the heads and the changed files. Commits and pushes you make yourself \
             are kept.\n",
        );
        if let Some(held) = w.held {
            let _ = writeln!(
                s,
                "The bridge's last commit step left this tree as it was: {}. Fix that in the files; \
                 the next checkpoint or turn end commits.",
                single_line(held, 2048)
            );
        }
    }
    if let Some(class) = c.class {
        let _ = writeln!(s, "Task class: {class}.");
    }
    if let Some(c) = c.controller {
        let _ = writeln!(s, "The controller is seat `{c}`.");
    }
    match c.role {
        Role::Controller => {
            s.push_str(
                "You are the headless controller (OWN-7): this turn handles the notes below, \
                 then ends; never run `hgl-ai note wait`. Start from `hgl-ai decision tail`, \
                 `hgl-ai thread list --open` and `hgl-ai state get main` (OWN-8).\n",
            );
            let _ = writeln!(s, "Triggers in this turn: {}.", triggers(notes));
            s.push_str(
                "A turn with no task record names the target of each send: `hgl-ai note send \
                 --to SEAT --kind KIND --repo REPO --issue N [--head SHA] --body-file F`; the \
                 bridge sets the sender.\n",
            );
            if let Some(runbook) = c.controller_runbook {
                s.push_str(runbook);
            }
            if let Some(line) = c.seat_builds {
                let _ = writeln!(s, "{}", single_line(line, 2048));
            }
            s.push_str(&hgl_ai_bridge::failure::batch_lines(
                c.failed_events,
                c.controller_failed_max,
            ));
            s.push_str(&hgl_ai_bridge::failure::soft_limit_batch_lines(
                c.soft_limit_events,
                c.controller_failed_max,
            ));
            s.push_str(&tick_lines(notes, c.status_post_secs));
        }
        Role::Triage => s.push_str(
            "Read the repository’s work labels with `hgl-ai gh labels show REPO`. Write the names it reports. Assign claimable or priority issues only. The PR-ready label belongs on a pull request at its Ready head.\n",
        ),
        Role::Implementor => {
            s.push_str("On a clean, pushed task checkout, `hgl-ai build run` uses the least-loaded eligible builder. End the turn when it returns a build ID. Its receipt resumes the task.\n");
            s.push_str(if c.builder_worktree {
                BUILDS_TO_BUILDER
            } else {
                BUILDS_IN_TURN
            });
            s.push_str(
                " When resolving merge conflicts, keep the merge commit separate from other fixes.\n",
            );
            s.push_str(
                "The bridge sets the sender, the task and the head of your notes; `hgl-ai note send --kind ready` prints the first lines of the Ready comment; post them at its top as printed. A note about another issue names it in the body.\n",
            );
            if let Some(checklist) = c.author_checklist {
                s.push_str(checklist);
            } else {
                s.push_str(CHECKLIST_INTRO);
                s.push_str(FALLBACK_CHECKLIST);
            }
        }
        Role::Reviewer
            if notes.iter().any(|(_, _, n)| n.is_wide_review()) =>
        {
            s.push_str(
                "This is a post-landing audit. Review the five listed changes together and \
                 report to the controller with `--kind note`. No PR receipt or review comment \
                 is due. File follow-up issues for findings, with P1 fixes at top priority.\n",
            );
        }
        Role::Reviewer => {
            s.push_str(
                "Post each receipt's findings as a PR review comment at the exact head \
                 and send the receipt note. Put only the PROTO-19 JSON object from the \
                 skill's Reviewer section in the body file. Use the seat, family and model above. \
                 If note send rejects the receipt, correct the body and resend it.\n",
            );
            s.push_str(
                "When reviewing work by your own model family, end clean receipt evidence \
                 with a separate line, `second family: needed` or `second family: not needed (reason)`. \
                 Give a reason in parentheses for not requesting another family. \
                 This recommendation is recorded but does not count toward landing.\n",
            );
            if let Some(t) = c.task.filter(|t| t.review) {
                s.push_str(&review_rounds(t));
                if !c.set.is_empty() {
                    s.push_str(&review_set(t, c.set));
                }
            }
            if c.task.is_none() {
                s.push_str(
                    "This turn has no task record, so the bridge stamps no head on your receipt: \
                     pass the full head you reviewed as `--head`.\n",
                );
            }
        }
        _ => {}
    }
    // Who fills the headers depends on whether the turn has a task record: only the
    // sender in a taskless turn, where the seat names the target and the full head
    // (hgl-ai#876 r5: an inbox receipt without --head is rejected).
    s.push_str(if c.task.is_some() {
        "The `hgl-ai` skill describes the commands. Reply with `hgl-ai note send --to S --kind K \
         --body-file F`; the bridge fills the sender, the task and the head.\n"
    } else {
        "The `hgl-ai` skill describes the commands. A turn with no task record names the target \
         of each send: `hgl-ai note send --to SEAT --kind KIND --repo REPO --issue N [--head SHA] \
         --body-file F`; the bridge sets the sender, and a kind that needs a head takes the full \
         head.\n"
    });
    s.push_str("Never request `@codex review`; the bot is advisory. ");
    // The controller's runbook and fleet policy may give bot threads their own
    // disposition (hgl-ai#756); the generic rule must not override it.
    s.push_str(if c.role == Role::Controller {
        "Where the runbook or fleet policy gives a bot thread a disposition, follow it; \
         otherwise a P0/P1 bot thread is a reviewer finding and P2/P3 bot threads go to the reviewer.\n"
    } else {
        "If it posts a P0/P1 thread, \
         fix or answer it like a reviewer finding. P2/P3 bot threads go to the reviewer.\n"
    });
    s.push_str(
        "Report failures that match known open issues as validation limits and continue.\n\
         Do not remove worktrees; the bridge does that. Keep all scratch inside $HGL_AI_TASK_DIR \
         (TMPDIR and CARGO_TARGET_DIR point there), never /tmp.\n",
    );
    if let Some(h) = c.hold {
        let _ = writeln!(
            s,
            "State hold: {} (GitHub API allowance spent; defer every GitHub call that can wait).",
            h.trim()
        );
    }
    if let Some(m) = c.mode {
        let m = m.trim();
        let what = if m == "drain" {
            " (finish in-flight work only; take nothing new)"
        } else {
            ""
        };
        let _ = writeln!(s, "State mode: {m}{what}.");
    }
    let header_budget = if c.pushed_pr_head.is_some() { 360 } else { 200 };
    let count = notes.len() + deferred.len();
    let deferred_heading = "\nDeferred until this tick. These notes report work already handled or informational updates.\n";
    let heading_bytes = if deferred.is_empty() {
        0
    } else {
        deferred_heading.len()
    };
    let budget =
        MAX_PROMPT.saturating_sub(s.len() + header_budget * count + heading_bytes) / count.max(1);
    for (i, (seq, delivered, n)) in notes.iter().chain(deferred).enumerate() {
        if i == notes.len() {
            s.push_str(deferred_heading);
        }
        let _ = write!(
            s,
            "\n--- Note {} of {}: {} from {} to {}",
            i + 1,
            count,
            n.kind,
            n.sender,
            n.recipient
        );
        if let Some(r) = &n.repo {
            let _ = write!(s, ", {r}");
            if n.issue > 0 {
                let _ = write!(s, "#{}", n.issue);
            }
        }
        if let Some(h) = &n.head {
            let _ = write!(s, ", head {h}");
        }
        if let Some(b) = &n.base {
            let _ = write!(s, ", base {b}");
        }
        if let Some(c) = n.class {
            let _ = write!(s, ", class {c}");
        }
        if let Some(source) = n.sendback_class {
            let _ = write!(s, ", sendback source {source}");
        }
        if n.priority != hgl_ai_proto::NotePriority::Normal {
            let _ = write!(s, ", priority {}", n.priority);
        }
        let _ = writeln!(
            s,
            ", created {} (seq {seq}, delivery {delivered}) ---",
            n.created_at
        );
        if n.branch.is_some()
            && let (Some(pushed), Some(head)) = (c.pushed_pr_head, n.head.as_deref())
            && !pushed.eq_ignore_ascii_case(head)
        {
            let _ = writeln!(
                s,
                "Verdict superseded by pushed PR head {pushed}. This verdict applies only to its original head."
            );
        }
        if n.sender.is_owner() {
            let who = match &n.by {
                Some(h) => format!("{h} (owner) says"),
                None => "The owner says".to_string(),
            };
            let _ = writeln!(
                s,
                "{who}, through the console (the hub accepts sender `owner` only there). \
                 Post a ruling once on its issue as `{}, <date>: \"<their words>\"`, naming \
                 the thread (OWN-4, OWN-10):",
                n.by.as_deref().unwrap_or("owner")
            );
        } else if n.sender.is_screen() {
            s.push_str("From the screen, not a ruling.\n");
        }
        let rendered = c
            .resolved_receipts
            .get(&i)
            .filter(|(stamp, _)| stamp.seq == *seq)
            .map(|(_, summary)| hgl_ai_proto::render::render(summary))
            .or_else(|| render_receipt(n));
        s.push_str(&truncate(
            rendered.as_deref().unwrap_or_else(|| n.body.trim_end()),
            budget,
        ));
        s.push('\n');
    }
    s
}

fn truncate(body: &str, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[... truncated by the bridge: {} of {} bytes shown]",
        &body[..end],
        end,
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::Kind;
    use std::collections::BTreeMap;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    fn task(review: bool) -> TaskFile {
        TaskFile {
            seat: seat("w1"),
            repo: "hgl-compiler".into(),
            issue: 980,
            review,
            head: review.then(|| "a".repeat(40)),
            branch: (!review).then(|| "codex/q980-fix".to_string()),
            base: "origin/main".into(),
            main: Some("b".repeat(40)),
            start: "c".repeat(40),
            created_at: "20261127T000000Z".into(),
            conflicts: if review {
                vec!["src/x.rs".into()]
            } else {
                vec![]
            },
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: BTreeMap::new(),
            seq: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            local_branch: None,
        }
    }

    fn empty_receipts() -> &'static hgl_ai_bridge::turn::ResolvedSummaries {
        static EMPTY: std::sync::LazyLock<hgl_ai_bridge::turn::ResolvedSummaries> =
            std::sync::LazyLock::new(std::collections::HashMap::new);
        &EMPTY
    }

    fn ctx<'a>(t: Option<&'a TaskFile>, s: &'a Seat) -> Context<'a> {
        Context {
            deferred: &[],
            host: "build-1",
            seat: s,
            controller: None,
            role: Role::Implementor,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "gpt-6.1-sol",
            class: None,
            task: t,
            pushed_pr_head: None,
            hold: None,
            mode: None,
            author_checklist: None,
            work: None,
            controller_runbook: None,
            status_post_secs: None,
            failed_events: &[],
            soft_limit_events: &[],
            controller_failed_max: hgl_ai_bridge::failure::CONTROLLER_BATCH_MAX,
            resolved_receipts: empty_receipts(),
            builder_worktree: false,
            seat_builds: None,
            set: &[],
        }
    }

    /// hgl-ai#498: a tree the bridge commits in says so, and opens with what was held.
    #[test]
    fn the_bridges_commit_steps_and_what_they_held_are_said() {
        let (s, t) = (seat("w1"), task(false));
        let mut c = ctx(Some(&t), &s);
        assert!(!build(&c, &[]).contains("work checkpoint"));
        c.work = Some(Work { held: None });
        let p = build(&c, &[]);
        assert!(
            p.contains("`hgl-ai work checkpoint --message-file F`"),
            "{p}"
        );
        assert!(!p.contains("left this tree as it was"));
        c.work = Some(Work {
            held: Some("no commit: hygiene: x.orig\n\u{1b}[31m"),
        });
        let p = build(&c, &[]);
        assert!(
            p.contains("left this tree as it was: no commit: hygiene: x.orig\\n\\u{1b}[31m. Fix"),
            "{p}"
        );
    }

    #[test]
    fn author_checklist_uses_active_scoped_asks_and_sanitizes_them() {
        let mut rules = Vec::new();
        for (id, status, repos) in [
            (91, "active", None),
            (92, "active", Some(["Owner/Demo"])),
            (93, "trial", None),
            (94, "retired", None),
            (95, "active", Some(["other"])),
        ] {
            rules.push(serde_json::json!({
                "id": format!("PC-{id}"), "status": status, "kind": "judgement",
                "catches": "catches", "check": "check", "example": "example",
                "applies": ["*"], "sources": ["source"], "repos": repos,
                "ask": format!("Test {id}\npassword={} \x1b {}", "synthetic".repeat(4), "é".repeat(600)),
            }));
        }
        let stored = serde_json::json!({"reason": "private reason", "rules": rules}).to_string();
        let checklist = author_checklist(&stored, 7, Some(("demo", "owner/demo"))).unwrap();
        assert!(checklist.contains("revision 7"));
        assert!(checklist.contains(r"- PC-91: Test 91\n[redacted]"));
        assert!(checklist.contains(r"- PC-92: Test 92\n[redacted]"));
        for absent in [
            "PC-93",
            "PC-94",
            "PC-95",
            "synthetic",
            "private reason",
            "source",
        ] {
            assert!(!checklist.contains(absent));
        }
        assert!(checklist.contains(r"\u{1b}"));
        for line in checklist.lines().filter(|line| line.starts_with("- PC-")) {
            let (_, ask) = line.split_once(": ").unwrap();
            assert!(ask.len() <= 1024);
        }
        assert!(
            !author_checklist(&stored, 7, None)
                .unwrap()
                .contains("PC-92")
        );
        assert!(author_checklist("bad rule data", 7, None).is_err());
    }

    #[tokio::test]
    async fn implementor_prompt_refreshes_the_author_checklist_from_the_hub() {
        let bus = crate::fake::FakeBus::default();
        let worker = seat("w1");
        let mut rule = serde_json::json!({
            "id": "PC-99", "status": "active", "kind": "judgement", "catches": "failure",
            "check": "check", "ask": "Prove this check.", "example": "example",
            "applies": ["*"], "sources": ["source"], "repos": ["demo"],
        });
        for (i, status) in ["missing", "active", "trial", "invalid"]
            .into_iter()
            .enumerate()
        {
            let revision = i as u64;
            if status == "invalid" {
                bus.set_precheck_rules("invalid rules".into(), revision);
            } else if status != "missing" {
                rule["status"] = status.into();
                bus.set_precheck_rules(
                    serde_json::json!({"reason": "test", "rules": [rule]}).to_string(),
                    revision,
                );
            }
            let checklist = load_author_checklist(&bus, &worker, "owner", Some("demo")).await;
            let mut c = ctx(None, &worker);
            c.author_checklist = checklist.as_deref();
            let prompt = build(&c, &[]);
            assert_eq!(
                prompt.contains("PC-10 Restart:"),
                matches!(status, "missing" | "invalid")
            );
            assert_eq!(
                prompt.contains("PC-99: Prove this check."),
                status == "active"
            );
            assert_eq!(
                prompt.contains("No active checklist rules"),
                status == "trial"
            );
        }
    }

    #[test]
    fn preamble_state_and_notes() {
        let s = seat("w1");
        let t = task(false);
        let mut n = Note::new(
            seat("claude"),
            seat("w1"),
            Kind::Assign,
            "[claude] Assign: hgl-compiler#980 Fix it\n\nDetails.",
        );
        n.repo = Some("hgl-compiler".into());
        n.issue = 980;
        n.created_at = "20261127T041100Z".into();
        let q = Note::new(seat("r1"), seat("w1"), Kind::Question, "Why?");
        let mut c = ctx(Some(&t), &s);
        let boss = seat("boss");
        c.controller = Some(&boss);
        c.hold = Some("20261127T050000Z\n");
        c.mode = Some("drain");
        let p = build(&c, &[(42, 1, &n), (43, 2, &q)]);
        for needle in [
            "You are seat `w1` (implementor) on host `build-1`, running codex with gpt model `gpt-6.1-sol`.",
            "Task: hgl-compiler#980 on branch `codex/q980-fix` from origin/main",
            "The controller is seat `boss`.",
            "`hgl-ai note send --kind ready` prints the first lines of the Ready comment",
            "Run local builds in the foreground",
            "keep the merge commit separate from other fixes",
            "answer each item by ID in the Ready body with `n/a` or what you ran",
            "PC-10 Restart:",
            "PC-11 Race:",
            "PC-1 Stale head:",
            "PC-12 Foreign sender:",
            "PC-4 Secrets:",
            "PC-22 Proof:",
            "Never request `@codex review`; the bot is advisory",
            "fix or answer it like a reviewer finding. P2/P3 bot threads go to the reviewer",
            "Report failures that match known open issues as validation limits",
            "Do not remove worktrees",
            "$HGL_AI_TASK_DIR",
            "State hold: 20261127T050000Z (GitHub",
            "State mode: drain (finish in-flight",
            "--- Note 1 of 2: assign from claude to w1, hgl-compiler#980, created 20261127T041100Z (seq 42, delivery 1) ---\n[claude] Assign: hgl-compiler#980 Fix it\n\nDetails.\n",
            "--- Note 2 of 2: question from r1 to w1, created",
            "(seq 43, delivery 2) ---\nWhy?\n",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        assert!(
            !p.contains("Task class"),
            "a class only when the task has one"
        );
        n.class = Some(TaskClass::Simple);
        c.class = Some(TaskClass::Simple);
        let p = build(&c, &[(42, 1, &n)]);
        assert!(p.contains("\nTask class: simple.\n"), "{p}");
        assert!(p.contains("hgl-compiler#980, class simple, created"), "{p}");
        let plain = build(&ctx(None, &s), &[(1, 1, &q)]);
        assert!(plain.contains("No task"));
        assert!(!plain.contains("State "), "hold and mode only when set");
        assert!(!plain.contains("(owner) says") && !plain.contains("The owner says"));
        let mut o = Note::new(
            Seat::owner(),
            seat("w1"),
            Kind::Answer,
            "[owner] Answer: accept a",
        );
        o.by = Some("HPH".into());
        let p = build(&ctx(None, &s), &[(2, 1, &o)]);
        assert!(p.contains("answer from owner to w1"));
        assert!(p.contains("HPH (owner) says, through the console"), "{p}");
        assert!(p.contains("`HPH, <date>: \"<their words>\"`"));
        assert!(!p.contains("The owner says"));
        o.by = None;
        let p = build(&ctx(None, &s), &[(2, 1, &o)]);
        assert!(p.contains("The owner says, through the console"));

        let reply = Note::new(Seat::screen(), seat("w1"), Kind::Answer, "See #184.");
        let p = build(&ctx(None, &s), &[(3, 1, &reply)]);
        assert!(p.contains("answer from screen to w1"));
        assert!(p.contains("From the screen, not a ruling.\nSee #184."));
        assert!(!p.contains("Post a ruling"));
    }

    #[test]
    fn a_builder_receipt_is_rendered_as_a_concise_summary() {
        let s = seat("w1");
        let summary = serde_json::json!({
            "v": 3, "id": "20261207-120000-abcdef", "repo": "demo",
            "head": "a".repeat(40), "host": "build-1", "platform": "linux",
            "executor": "local", "status": "fail", "worktree": true,
            "started_at": "", "log_dir": "",
            "steps": [{"name": "test", "status": "fail", "wall_ms": 1,
                "exit": 7, "limit": "time", "reason": "deadline", "log": "test.log"}],
            "errors_total": 1,
            "errors": [{"step": "test", "file": "src/lib.rs", "line": 9,
                "message": "mismatch", "count": 1, "start": 0, "end": 1}],
            "tests": {"passed": 4, "failed": 1, "skipped": 2,
                "failures": [{"step": "test", "name": "parser::bad",
                    "message": "assertion", "start": 2, "end": 3}]},
        });
        let n = Note::new(
            seat("builder-build-1"),
            s.clone(),
            Kind::Receipt,
            summary.to_string(),
        );
        let p = build(&ctx(None, &s), &[(1, 1, &n)]);
        for expected in [
            "build 20261207-120000-abcdef demo at aaaaaaaaaaaa+worktree on build-1 (linux): FAIL in 0.0s",
            "worktree build: the role's tree as it stands, not a pushed commit; no verdict",
            "exit 7 time limit: deadline",
            "steps: 0 passed, 1 failed, 0 skipped",
            "src/lib.rs:9 mismatch  [test.log 0-1]",
            "tests: 4 passed, 1 failed, 2 skipped",
            "FAILED parser::bad: assertion  [test.log 2-3]",
            "hgl-ai build log 20261207-120000-abcdef STEP|REPORT --bytes START-END",
        ] {
            assert!(p.contains(expected), "missing {expected:?} in {p}");
        }
        assert!(!p.contains("\"steps\""), "raw transport JSON leaked: {p}");
    }

    #[test]
    fn a_headless_controller_is_told_not_to_wait() {
        let s = seat("claude");
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        let n = Note::new(seat("w1"), seat("claude"), Kind::Note, "x");
        let p = build(&c, &[(1, 1, &n)]);
        assert!(
            p.contains("headless controller (OWN-7)") && p.contains("never run `hgl-ai note wait`"),
            "{p}"
        );
        assert!(!build(&ctx(None, &s), &[(1, 1, &n)]).contains("headless controller"));
    }

    /// hgl-ai#1797: the implementor's build line follows `[builder] worktree`.
    #[test]
    fn the_implementor_build_line_follows_the_builder_setting() {
        let s = seat("w1");
        let t = task(false);
        let n = Note::new(seat("boss"), seat("w1"), Kind::Assign, "Take it.");
        let mut c = ctx(Some(&t), &s);
        let p = build(&c, &[(1, 1, &n)]);
        assert!(
            p.contains(
                "Run local builds in the foreground, never background them in the shell; wait for \
             and report their summaries before ending the turn. When resolving merge conflicts, \
             keep the merge commit separate from other fixes."
            ),
            "{p}"
        );
        assert!(!p.contains("sends this worktree to the builder"), "{p}");
        c.builder_worktree = true;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(
            p.contains(
                "`hgl-ai build run` sends this worktree to the builder and returns. End the turn \
             after it; the build's receipt starts your next turn with the summary. Do not wait \
             in the turn and do not run `build wait`. When resolving merge conflicts, keep the \
             merge commit separate from other fixes."
            ),
            "{p}"
        );
        // Never both: ending the turn after a build in the turn's own processes loses it.
        assert!(!p.contains("Run local builds in the foreground"), "{p}");
        assert!(!p.contains("before ending the turn"), "{p}");
        // Other roles carry neither line.
        c.role = Role::Reviewer;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(!p.contains("sends this worktree to the builder"), "{p}");
    }

    /// hgl-ai#1797: a controller turn shows how each host's seats build.
    #[test]
    fn a_controller_turn_shows_how_each_hosts_seats_build() {
        let s = seat("claude");
        let n = Note::new(seat("w1"), seat("claude"), Kind::Note, "x");
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        let line = "Seat builds: host-a builder, host-b foreground";
        c.seat_builds = Some(line);
        assert!(build(&c, &[(1, 1, &n)]).contains(&format!("{line}\n")));
        c.seat_builds = None;
        assert!(!build(&c, &[(1, 1, &n)]).contains("Seat builds:"));
        let mut w = ctx(None, &s);
        w.seat_builds = Some(line);
        assert!(!build(&w, &[(1, 1, &n)]).contains("Seat builds:"));
    }

    fn policy_config() -> hgl_ai_config::Config {
        let mut c = hgl_ai_config::Config::new("hub");
        c.owner = toml::from_str("timezone = \"Asia/Dubai\"").unwrap();
        c.console = Some(hgl_ai_config::Console {
            status_every: "1h".into(),
            ..Default::default()
        });
        c.github.spec_repos = vec!["spec".into()];
        c.github.implementor_pool =
            toml::from_str("seats = [\"w1\", \"w2\"]\nexclude = [\"w3\"]").unwrap();
        c.github.review_pools =
            toml::from_str("[demo]\ntier1 = [\"r1\"]\nseats = [\"r2\"]").unwrap();
        c.github.gate =
            toml::from_str("[demo]\n[spec]\nowner_bar = true\n[notes]\nreview_receipt = false")
                .unwrap();
        c.fleet = toml::from_str(
            r#"status_post_every = "3h"
owner_only = ["release tags", "password=hunter2hunter2hunter2 \u001b"]
[open_prs]
demo = 4
[[prefer]]
class = "simple"
work = "docs"
seats = ["w2"]
models = ["m-light"]
hours = "22:00-06:00"
note = "off-peak metered"
[[track]]
issue = "demo#9"
through = 6
note = "console phases"
"#,
        )
        .unwrap();
        c
    }

    #[test]
    fn builtin_runbook_fits_with_maximum_fleet_policy() {
        let bytes = BUILTIN_RUNBOOK.trim_end().len() + 2 + hgl_ai_config::fleet::MAX_POLICY;
        assert!(bytes <= hgl_ai_proto::runbook::MAX_TEXT, "{bytes} bytes");
    }

    #[test]
    fn both_runbooks_annotate_only_matching_caps() {
        use hgl_ai_proto::capacity::{Row, Snapshot};
        let mut snapshot = Snapshot::default();
        snapshot.repos.insert(
            "demo".into(),
            Row {
                cap: Some(4),
                tasks: vec![1],
                count: 1,
                ..Default::default()
            },
        );
        let mut text = fleet_policy(&policy_config());
        annotate_caps(&mut text, Some(&snapshot));
        assert!(
            text.contains("Open-PR caps: demo 4 (1 held, 0 clean, 0 owner PRs separate at coordinator observation)")
        );
        let mut published =
            String::from("step 5\n- Open-PR caps: demo 3; other repositories uncapped.\n");
        annotate_caps(&mut published, Some(&snapshot));
        assert!(published.contains("demo 3 (cap not read)"));
    }

    #[test]
    fn the_fleet_policy_renders_every_source_bounded_and_redacted() {
        let mut cfg = policy_config();
        let p = fleet_policy(&cfg);
        for needle in [
            "- Ticks: every 1h (`[console] status_every`); status post every 3h (tick step 7 decides from `hgl-ai status list`).",
            "- Open-PR caps: demo 4; other repositories uncapped.",
            "  - class simple, work docs, 22:00-06:00 Asia/Dubai: seats w2; models m-light (off-peak metered)",
            "- Worker pool: w1, w2; free below 1 active task; excluded w3.",
            "  - demo: tier1 r1; fallback r2",
            "Require a clean review at the current head",
            "GPT-only work needs independent AGY Neon first at each head, with Sol as fallback",
            "later clean high-effort Astra final from another seat only for complex GPT-only code with Sol as the sole valid reviewer at that head",
            "including mixed-family work, requires a reviewer outside every contributor family",
            "- ROLE-11 overrides conflicting preferences and notes, including on compiler PRs",
            "Preferences rank eligible seats only",
            "owner bar, also excluding the signing architect's family: spec",
            "no receipt required: notes",
            "routed by hand: spec",
            "- Owner-only (escalate; never do): release tags; ",
            "- Tracked programmes (tick step 8): demo#9 through phase 6.",
            "- Tracked programme notes: demo#9: console phases.",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        assert!(!p.contains("hunter2") && !p.contains('\u{1b}'), "{p}");
        cfg.console = None;
        cfg.fleet = Default::default();
        cfg.github.review_pools.clear();
        cfg.github.implementor_pool = Default::default();
        let p = fleet_policy(&cfg);
        for needle in [
            "the console's `status_every`; status post at every tick",
            "Open-PR caps: none configured",
            "Work preferences: none",
            "Worker pool: none",
            "Reviewer pools: none; route every review by hand",
            "specification and language rulings",
            "registering and requesting owner-authored merges through the sole lander",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        cfg.github.spec_repos = vec!["s".repeat(4 * MAX_POLICY)];
        assert!(fleet_policy(&cfg).len() <= MAX_POLICY);
    }

    #[test]
    fn a_full_preference_list_never_hides_owner_only_actions_or_family_rules() {
        let mut cfg = policy_config();
        let long = "w".repeat(150);
        let row = hgl_ai_config::Preference {
            work: Some(long.clone()),
            note: Some(long),
            seats: vec![seat("w1"), seat("w2")],
            ..Default::default()
        };
        cfg.fleet.prefer = vec![row; hgl_ai_config::fleet::MAX_ROWS];
        cfg.fleet.owner_only = hgl_ai_config::fleet::default_owner_only();
        cfg.fleet.owner_only.push("rotate the custom vault".into());
        cfg.validate().unwrap();
        let p = fleet_policy(&cfg);
        assert!(
            p.contains("[... truncated by the bridge"),
            "the tail is cut"
        );
        for needle in [
            "rotate the custom vault",
            "Require a clean review at the current head",
            "GPT-only work needs independent AGY Neon first at each head, with Sol as fallback",
            "later clean high-effort Astra final from another seat only for complex GPT-only code with Sol as the sole valid reviewer at that head",
            "including mixed-family work, requires a reviewer outside every contributor family",
            "- ROLE-11 overrides conflicting preferences and notes, including on compiler PRs",
            "Preferences rank eligible seats only",
            "owner bar, also excluding the signing architect's family: spec",
            "- Open-PR caps: demo 4",
            "- Reviewer pools:",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        assert!(p.len() <= MAX_POLICY, "{}", p.len());
    }

    #[tokio::test]
    async fn a_controller_turn_runs_under_the_hub_runbook_revision_or_the_builtin() {
        let bus = crate::fake::FakeBus::default();
        let s = seat("controller");
        let cfg = policy_config();
        let doc = hgl_ai_proto::runbook::Runbook {
            v: 1,
            revision: 7,
            author: "controller".into(),
            date: "20261202T140000Z".into(),
            source: "hgl-ai@0123abcd skill/controller-runbook.md".into(),
            reason: "phase tracking".into(),
            text: "HUB RUNBOOK TEXT\n- tick: hub checklist\n".into(),
            status_post_secs: Some(3 * 3600),
        };
        // Missing, invalid, then valid; a hub outage falls back too.
        let rb = load_controller_runbook(&bus, &s, &cfg).await;
        let (text, rev) = (rb.text, rb.revision);
        assert_eq!(rev, 0);
        assert!(text.starts_with("Runbook revision 0: the bridge's built-in fallback"));
        assert!(text.contains("Controller runbook (OWN-7") && text.contains("Fleet policy"));
        bus.set_state(hgl_ai_proto::runbook::KEY, "{\"v\":1}");
        assert_eq!(load_controller_runbook(&bus, &s, &cfg).await.revision, 0);
        bus.set_state(hgl_ai_proto::runbook::KEY, &doc.to_json());
        // Without its archive, or with a different one, the document is not used.
        assert_eq!(load_controller_runbook(&bus, &s, &cfg).await.revision, 0);
        let previous = hgl_ai_proto::runbook::revision_key(6);
        bus.set_state(&previous, &doc.to_json()); // wrong revision under r6
        assert_eq!(load_controller_runbook(&bus, &s, &cfg).await.revision, 0);
        let mut prior = doc.clone();
        prior.revision = 6;
        prior.text = "PREVIOUS POLICY".into();
        prior.status_post_secs = None;
        bus.set_state(&previous, &prior.to_json());
        let rb = load_controller_runbook(&bus, &s, &cfg).await;
        assert_eq!(rb.revision, 6);
        assert_eq!(rb.status_post_secs, None);
        assert!(rb.text.contains("PREVIOUS POLICY"));
        assert!(!rb.text.contains("HUB RUNBOOK TEXT"));
        let mut other = doc.clone();
        other.text = "REWRITTEN".into();
        bus.set_state(&hgl_ai_proto::runbook::revision_key(7), &other.to_json());
        assert_eq!(load_controller_runbook(&bus, &s, &cfg).await.revision, 0);
        bus.set_state(&hgl_ai_proto::runbook::revision_key(7), &doc.to_json());
        let rb = load_controller_runbook(&bus, &s, &cfg).await;
        let (text, rev) = (rb.text, rb.revision);
        assert_eq!(rev, 7);
        assert!(
            text.starts_with(
                "Runbook revision 7 from hub state `controller.runbook` (by controller, \
                 20261202T140000Z; hgl-ai@0123abcd skill/controller-runbook.md):\nHUB RUNBOOK TEXT"
            ),
            "{text}"
        );
        assert!(
            !text.contains("Controller runbook (OWN-7"),
            "one document, not two"
        );
        bus.set_state_down(true);
        assert_eq!(load_controller_runbook(&bus, &s, &cfg).await.revision, 0);
    }

    /// r6: with hourly ticks and a three-hour cadence, a 00:00 periodic report and a 02:00
    /// landing report must leave 03:00 due; the tick line names the interval to check.
    #[test]
    fn each_tick_names_the_periodic_interval_it_serves() {
        let s = seat("controller");
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        c.status_post_secs = Some(3 * 3600);
        let tick = |stamp: &str| {
            let mut n = Note::new(Seat::console(), s.clone(), Kind::Tick, "[console] Tick");
            n.created_at = stamp.into();
            n
        };
        let (two, three) = (tick("20261202T020000Z"), tick("20261202T030000Z"));
        let p = build(&c, &[(1, 1, &two), (2, 1, &three)]);
        for needle in [
            "Tick 20261202T020000Z: its periodic status interval is 20261202T000000Z.",
            "Tick 20261202T030000Z: its periodic status interval is 20261202T030000Z.",
            "`Periodic status for 20261202T030000Z`",
            "`hgl-ai status list --periodic 20261202T030000Z`. Only when it prints `absent:`",
            "on any error or non-zero exit do not post either",
            "Other reports (a landing, a blocked seat) never count",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        // Without a cadence every tick is its own interval; other roles get no tick line.
        c.status_post_secs = None;
        assert!(build(&c, &[(1, 1, &two)]).contains("interval is 20261202T020000Z."));
        let w = ctx(None, &s);
        assert!(!build(&w, &[(1, 1, &two)]).contains("periodic status interval"));
    }

    #[tokio::test]
    async fn the_hub_documents_cadence_wins_over_the_local_one() {
        let mut cfg = policy_config();
        cfg.fleet.status_post_every = Some("1h".into());
        let mut doc = hgl_ai_proto::runbook::Runbook {
            v: 1,
            revision: 2,
            author: "controller".into(),
            date: "20261202T140000Z".into(),
            source: "src".into(),
            reason: "r".into(),
            text: "T".into(),
            status_post_secs: Some(3 * 3600),
        };
        assert_eq!(
            controller_runbook(Some(&doc), &cfg).status_post_secs,
            Some(3 * 3600)
        );
        doc.status_post_secs = None;
        assert_eq!(controller_runbook(Some(&doc), &cfg).status_post_secs, None);
        assert_eq!(controller_runbook(None, &cfg).status_post_secs, Some(3600));
    }

    #[test]
    fn a_controller_turn_names_its_triggers_and_carries_runbook_and_policy() {
        let s = seat("claude");
        let cfg = policy_config();
        let rb = controller_runbook(None, &cfg);
        assert_eq!(rb.revision, 0);
        let policy = rb.text;
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        c.controller_runbook = Some(&policy);
        let ready = Note::new(seat("w1"), seat("claude"), Kind::Ready, "[codex] Ready");
        let receipt = Note::new(seat("r1"), seat("claude"), Kind::Receipt, "{}");
        let tick = Note::new(
            seat("console"),
            seat("claude"),
            Kind::Tick,
            "[console] Tick",
        );
        let answer = Note::new(Seat::owner(), seat("claude"), Kind::Answer, "a");
        let p = build(
            &c,
            &[
                (1, 1, &ready),
                (2, 1, &receipt),
                (3, 1, &ready),
                (4, 1, &tick),
                (5, 1, &answer),
            ],
        );
        for needle in [
            "Triggers in this turn: ready, receipt, tick, answer from the owner.\n",
            "Controller runbook (OWN-7",
            "Tick checklist:",
            "take the first matching work preference's first eligible seat",
            "one whose action is `escalate`, or from a seat whose bridge bypasses the coordinator",
            "a hand-written Ready comment",
            "Read the forge only for a fact the hub lacks, at most once per fact per turn",
            "Neon needs no special grant or Sol review",
            "Require a valid clean first review at the current head",
            "high-effort Astra final from another reviewer only for complex GPT-only code with Sol as the sole valid reviewer at that head",
            "get independent AGY Neon first at each head",
            "A later first-round finding requires a fresh clean first review",
            "ROLE-11 sets the round and overrides preferences and notes",
            "Set the alert recovery key to `sent` on confirmed delivery or `retry` on confirmed absence",
            "Rank eligible seats by the first matching in-hours `review:` row",
            "one Astra wide review per five Sol-only landings per repo",
            "Other work, including mixed-family work, requires a reviewer outside every contributor family",
            "With zero verdicts omit `Builds:`",
            "Check every Ready and final review request, including automatic routes",
            "approved predecessor heads in order and resulting tree",
            "Repeat on predecessor changes. Supplement or replace incomplete or stale requests",
            "Only the owner registers and requests through the verified sole lander",
            "record the blocker and stop cutover",
            "Each replacement needs separate owner approval",
            "for the interval each tick line below names",
            "exactly one canonical Ready comment at the full current head",
            "not `train status`",
            "Never record a ruling from a non-answer",
            "Fleet policy (this host's configuration):",
            "Open-PR caps: demo 4",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        let mut w = ctx(None, &s);
        w.controller_runbook = Some(&policy);
        let p = build(&w, &[(1, 1, &tick)]);
        assert!(!p.contains("Controller runbook") && !p.contains("Fleet policy"));
    }

    #[test]
    fn the_hgl_controller_prompt_gives_old_bot_threads_one_disposition() {
        let s = seat("claude");
        let mut cfg = policy_config();
        let example: toml::Table =
            toml::from_str(include_str!("../../../examples/hgl-fleet.toml")).unwrap();
        cfg.fleet = example["fleet"].clone().try_into().unwrap();
        let policy = controller_runbook(None, &cfg).text;
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        c.controller_runbook = Some(&policy);
        let ready = Note::new(seat("w1"), seat("claude"), Kind::Ready, "[codex] Ready");
        let p = build(&c, &[(1, 1, &ready)]);
        for needle in [
            "old bot threads on every PR, routine or substantive, go where any `review:` row's note says",
            "routine changes and merge checks: models kimi-code/k3.1-pro (prefer DeepSeek off-peak (hgl-ai#545); review bot off: old bot threads go to hgl-ai#756)",
            "old bot threads go to hgl-ai#756",
            "land on architect sign-off or exact-head owner approval, all its owner questions cleared",
            "Where the runbook or fleet policy gives a bot thread a disposition, follow it; \
             otherwise a P0/P1 bot thread is a reviewer finding",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        // The unscoped seat rule would override the #756 deferral.
        assert!(!p.contains("If it posts a P0/P1 thread"), "{p}");
    }

    #[test]
    fn wide_review_reports_to_the_controller_without_a_receipt() {
        let s = seat("r1");
        let t = task(true);
        let mut n = Note::new(
            seat("coord"),
            s.clone(),
            Kind::Review,
            "[coord] Wide Astra review of five Sol-only landings in demo",
        );
        n.issue = hgl_ai_proto::WIDE_REVIEW_BIT | 5;
        let mut c = ctx(Some(&t), &s);
        c.role = Role::Reviewer;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(p.contains("report to the controller with `--kind note`"));
        assert!(!p.contains("send the receipt note"));
    }

    #[test]
    fn review_preamble_names_head_main_and_conflicts() {
        let s = seat("r1");
        let t = task(true);
        let n = Note::new(seat("claude"), seat("r1"), Kind::Note, "x");
        let mut c = ctx(Some(&t), &s);
        c.role = Role::Reviewer;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(p.contains(&format!(
            "review of hgl-compiler#980 at {}, merged onto origin/main ({})",
            "a".repeat(40),
            "b".repeat(40)
        )));
        assert!(p.contains("does NOT merge onto main (conflicts: src/x.rs)"));
        assert!(p.contains("PR review comment at the exact head and send the receipt note"));
        assert!(p.contains("second family: not needed (reason)"));
        assert!(p.contains("second family: needed"));
        assert!(p.contains("recorded but does not count toward landing"));
        assert!(
            p.contains("carries no round"),
            "a tree with no stamp is told no round, never round 2: {p}"
        );
        assert!(!p.contains("This is round"), "{p}");
        assert!(p.contains("Never request `@codex review`; the bot is advisory"));
        assert!(!p.contains("Run local builds in the foreground"));
        assert!(!p.contains("PC-10 Restart:"));
        for &runtime in Runtime::ALL {
            c.runtime = runtime;
            let prompt = build(&c, &[(1, 1, &n)]);
            assert!(prompt.contains("Put only the PROTO-19 JSON object"));
            assert!(prompt.contains("correct the body and resend it"));
        }
    }

    fn review_prompt(stamp: Option<hgl_ai_proto::ReviewStamp>, fetched: bool) -> String {
        let s = seat("r1");
        let mut t = task(true);
        t.stamp = stamp;
        t.earlier_fetched = fetched;
        let n = Note::new(seat("claude"), seat("r1"), Kind::Note, "x");
        let mut c = ctx(Some(&t), &s);
        c.role = Role::Reviewer;
        build(&c, &[(1, 1, &n)])
    }

    fn round(n: u32) -> hgl_ai_proto::ReviewStamp {
        use hgl_ai_proto::{ReviewStamp, StampedFinding};
        if n == 1 {
            return ReviewStamp {
                stream: None,
                earlier_scope: None,
                review_base: None,
                round: 1,
                earlier: None,
                findings: vec![],
                set: None,
            };
        }
        ReviewStamp {
            stream: None,
            earlier_scope: Some(("b".repeat(40), None)),
            review_base: None,
            round: n,
            earlier: Some("d".repeat(40)),
            findings: vec![StampedFinding::new(
                41,
                seat("r1"),
                "https://forge.example/o/r/pulls/7",
                "src/x.rs:4 P2 leaks\n\u{1b}[31mred",
            )],
            set: None,
        }
    }

    #[test]
    fn renewed_or_widened_review_covers_the_whole_new_scope() {
        for mut stamp in [round(2), round(3), round(4)] {
            match stamp.round {
                2 => stamp.earlier = Some("a".repeat(40)),
                3 => stamp.review_base = Some("e".repeat(40)),
                _ => stamp.earlier_scope = Some(("f".repeat(40), None)),
            }
            let prompt = review_prompt(Some(stamp), true);
            assert!(prompt.contains("whole assigned diff"));
            assert!(!prompt.contains("Do not review the rest"));
        }
    }

    /// hgl-ai#1798: the prompt states the round's rule, the same in every repository.
    #[test]
    fn the_prompt_states_the_round_one_rule_without_a_diff_to_check() {
        let p = review_prompt(Some(round(1)), false);
        assert!(
            p.contains(
                "This is your first review of this pull request. Read the whole diff and report \
                 every finding now, each with its file and line and P1, P2 or P3. A finding you \
                 could have made now and make in a later round is a review fault."
            ),
            "{p}"
        );
        assert!(!p.contains("This is round"), "{p}");
        assert!(!p.contains("git diff"), "{p}");
    }

    #[test]
    fn the_prompt_names_round_two_the_earlier_head_the_diff_and_the_findings() {
        let p = review_prompt(Some(round(2)), true);
        let earlier = "d".repeat(40);
        let head = "a".repeat(40);
        assert!(
            p.contains(&format!(
                "This is round 2. You reviewed `{earlier}`. Check each finding listed below \
                 against `git diff {earlier} {head}`, and that diff for regressions. Do not \
                 review the rest again. A new finding outside that diff: P1, report it; P2 or \
                 P3, file it as a follow-up issue and name the issue in the receipt; it does \
                 not hold the pull request."
            )),
            "{p}"
        );
        assert!(
            p.contains("review what was added in full (hgl-ai#118)"),
            "{p}"
        );
        assert!(!p.contains("After round 2 a P2"), "{p}");
        assert!(!p.contains("is not in this checkout"), "{p}");
        // Receipt text reaches the prompt on one line, with the control characters escaped.
        assert!(
            p.contains("- Findings receipt 41 by r1 (https://forge.example/o/r/pulls/7): src/x.rs:4 P2 leaks"),
            "{p}"
        );
        assert!(!p.contains('\u{1b}'), "{p}");
    }

    #[test]
    fn round_three_adds_the_follow_up_rule_and_a_gone_earlier_head_is_said() {
        let p = review_prompt(Some(round(3)), false);
        assert!(p.contains("This is round 3."), "{p}");
        assert!(
            p.contains(
                "After round 2 a P2 outside the fix's diff is a follow-up issue, by the owner's rule."
            ),
            "{p}"
        );
        assert!(
            p.contains(&format!(
                "The commit `{}` is not in this checkout",
                "d".repeat(40)
            )),
            "{p}"
        );
        assert!(p.contains("The round is still 3"), "{p}");
    }

    #[test]
    fn a_stamp_that_does_not_validate_is_not_shown_as_a_round() {
        let mut bad = round(2);
        bad.earlier = Some("abc".into());
        let p = review_prompt(Some(bad), true);
        assert!(p.contains("carries no round"), "{p}");
        assert!(!p.contains("This is round"), "{p}");
    }

    /// hgl-ai#876 r5: the reply instruction names who fills the headers — the bridge in a
    /// task turn, the seat in a turn with no task record, where a receipt must carry the
    /// full head it reviewed.
    #[test]
    fn the_reply_instruction_follows_whether_the_turn_has_a_task() {
        let s = seat("r1");
        let n = Note::new(seat("claude"), seat("r1"), Kind::Note, "x");
        let t = task(true);
        let mut c = ctx(Some(&t), &s);
        c.role = Role::Reviewer;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(p.contains(
            "Reply with `hgl-ai note send --to S --kind K --body-file F`; the bridge fills the sender, the task and the head"
        ), "{p}");
        assert!(!p.contains("stamps no head on your receipt"), "{p}");
        let mut c = ctx(None, &s);
        c.role = Role::Reviewer;
        let p = build(&c, &[(1, 1, &n)]);
        assert!(
            p.contains(
                "A turn with no task record names the target of each send: `hgl-ai note send \
             --to SEAT --kind KIND --repo REPO --issue N [--head SHA] --body-file F`; the \
             bridge sets the sender, and a kind that needs a head takes the full head"
            ),
            "{p}"
        );
        assert!(p.contains(
            "the bridge stamps no head on your receipt: pass the full head you reviewed as `--head`"
        ), "{p}");
        assert!(
            !p.contains("the bridge fills the sender, the task and the head"),
            "{p}"
        );
    }

    #[test]
    fn a_note_at_the_bus_limit_is_whole_and_larger_bodies_are_truncated() {
        let s = seat("w1");
        let body = "é".repeat(hgl_ai_bus::MAX_NOTE_BYTES / 2);
        let n = Note::new(seat("claude"), seat("w1"), Kind::Note, body.clone());
        let p = build(&ctx(None, &s), &[(1, 1, &n)]);
        assert!(p.contains(&format!("---\n{body}\n")));
        assert!(!p.contains("[... truncated by the bridge"));
        let n = Note::new(
            seat("claude"),
            seat("w1"),
            Kind::Note,
            "é".repeat(MAX_PROMPT),
        );
        let p = build(&ctx(None, &s), &[(1, 1, &n)]);
        assert!(p.len() <= MAX_PROMPT + 200, "{}", p.len());
        assert!(p.contains("[... truncated by the bridge"));
    }
}
