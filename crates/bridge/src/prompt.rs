//! The prompt of one turn: a short preamble, shared state when set, then each note.

use std::fmt::Write as _;

use hgl_ai_proto::precheck::{RuleList, Status, StoredRules};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Family, Note, Role, Runtime, Seat, TaskClass};
use hgl_ai_tree::TaskFile;

use crate::bus::BusApi;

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
    /// An implementor tree whose branch the bridge commits and pushes (`[bridge] work`).
    pub work: Option<Work<'a>>,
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

pub(super) async fn load_author_checklist(
    bus: &impl BusApi,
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
        Role::Controller => s.push_str(
            "You are the headless controller (OWN-7): this turn handles the notes below, \
             then ends; never run `hgl-ai note wait`. Start from `hgl-ai decision tail`, \
             `hgl-ai thread list --open` and `hgl-ai state get main` (OWN-8).\n",
        ),
        Role::Triage => s.push_str(
            "Read the repository’s work labels with `hgl-ai gh labels show REPO`. Write the names it reports. Assign claimable or priority issues only. The PR-ready label belongs on a pull request at its Ready head.\n",
        ),
        Role::Implementor => {
            s.push_str(
                "Run local builds in the foreground, never background them in the shell; wait for and report their summaries before ending the turn. When resolving merge conflicts, \
                 keep the merge commit separate from other fixes.\n",
            );
            if let Some(checklist) = c.author_checklist {
                s.push_str(checklist);
            } else {
                s.push_str(CHECKLIST_INTRO);
                s.push_str(FALLBACK_CHECKLIST);
            }
        }
        Role::Reviewer => s.push_str(
            "Post each receipt's findings as a PR review comment at the exact head \
             and send the receipt note. Put only the PROTO-19 JSON object from the \
             skill's Reviewer section in the body file. Use the seat, family and model above. \
             If note send rejects the receipt, correct the body and resend it. \
             For a focused re-review (hgl-ai#118), check \
             the findings and the diff since the last reviewed head.\n",
        ),
        _ => {}
    }
    s.push_str(
        "The `hgl-ai` skill describes the commands. Reply with `hgl-ai note send`.\n\
         Never request `@codex review`; the bot is advisory. If it posts a P0/P1 thread, \
         fix or answer it like a reviewer finding. P2/P3 bot threads go to the reviewer.\n\
         Report failures that match known open issues as validation limits and continue.\n\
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
        s.push_str(&truncate(n.body.trim_end(), budget));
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
            sessions: BTreeMap::new(),
            seq: None,
            handoff_seq: None,
            assign_done_seq: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        }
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
            "`hgl-ai note send`",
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
        assert!(p.contains("check the findings and the diff since the last reviewed head"));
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
