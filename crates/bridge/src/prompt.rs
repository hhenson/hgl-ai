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
    /// The rendered fleet policy for a headless controller turn ([`fleet_policy`]).
    pub fleet_policy: Option<&'a str>,
}

/// What a headless controller turn does, per trigger and per tick (OWN-7). It mirrors the
/// skill's Controller section; the policy values come from [`fleet_policy`].
const CONTROLLER_RUNBOOK: &str = "\
Controller runbook (OWN-7; the skill's Controller section):\n\
- Every turn: act on the notes below; record a judgement a later turn needs with `hgl-ai decision add`.\n\
- ready reaching you (no routing decision in `hgl-ai route list`, or one whose action is `escalate`): you still owe the review; pick a reviewer from the pool, of a family other than the author's; send `review` with `--issue <PR>` and the full head.\n\
- receipt: judge it at its exact head on current main. Findings: `hgl-ai gh sendback` with the full head, addressed to the task issue. Clean: `hgl-ai gh land` once every gate holds. Shadow or calibration receipts never gate.\n\
- blocked, question: answer from the decision log, a known issue or the skill; a ruling goes to the owner with `hgl-ai ask`.\n\
- answer or note from the owner: read its thread (`hgl-ai thread show`), post the ruling once on its issue, then act.\n\
- tick: run the tick checklist.\n\
Tick checklist:\n\
1. Every Ready with no routing decision, or an `escalate` one, gets a reviewer (`hgl-ai route list`); route by hand Readys from hosts without routing config.\n\
2. Every findings receipt not yet sent back goes to its author, addressed to the task issue.\n\
3. Every clean PR outside its train: take the real reason from `hgl-ai state get prs`, not `train status`, and fix it: a Ready at the train-merge head, a stale `needs-owner` or `hold` label, a flaky hosted check (re-run it and file it), a hand-written Ready comment (not the canonical `[family] Ready: repo#N at <full head>` that `hgl-ai note send --kind ready` posts; the train cannot see it: ask the author to send Ready through the tool).\n\
4. A train front car whose PR merged but whose record is stuck: check the coordinator released it; if not, `hgl-ai gh train drop REPO PR` and file it.\n\
5. Free capacity per repository under its open-PR cap: first clear trees of closed issues (`hgl-ai tree list --stale`), which count as load; then assign a named eligible issue: list the eligible seats with `hgl-ai gh pick-worker --json REPO ISSUE`, take the first matching work preference's first eligible seat (else the picker's choice), and recheck that it is free.\n\
6. Clear stale `needs-owner`, `hold` and freeze labels on items whose owner thread is answered.\n\
7. Post the periodic status (`hgl-ai status post`) when the policy's status interval has passed since the last (`hgl-ai status list`): Markdown sections, leading with what each landing lets the owner do.\n\
Note rules:\n\
- A review request and a sendback carry the full 40-character head; a review request uses `--issue <PR>`.\n\
- A note an implementor acts on in its tree uses the task issue; addressed to the PR, it runs without a tree and Ready fails.\n\
- Read an owner question's thread (`hgl-ai thread show`) before asking or acting on it. Never record a ruling from a non-answer.\n\
- A round-3 review escalation is your call; a focused check on the remaining finding is usually right.\n\
- Route shadow and calibration reviews as notes without receipts; they never gate.\n\
- Escalate the owner-only actions below with `hgl-ai ask`; never take them.\n";

/// Upper bound of the rendered fleet policy.
pub const MAX_POLICY: usize = 8 << 10;

/// The fleet policy a headless controller reads (OWN-7): `[fleet]`, the pools and gates of
/// `[github]` and the tick cadence of `[console]`. Owner-only actions and family rules are
/// whole; the rest is cut to [`MAX_POLICY`], work preferences last.
pub fn fleet_policy(cfg: &hgl_ai_config::Config) -> String {
    let text = |t: &str| single_line(t.trim(), hgl_ai_config::fleet::MAX_TEXT);
    let seats = |v: &[Seat]| {
        v.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let f = &cfg.fleet;
    // The owner-only actions and family rules come first and are never cut: `[fleet]`
    // validation bounds them well under MAX_POLICY.
    let mut head = String::from("Fleet policy (this host's configuration):\n");
    head.push_str("- Owner-only (escalate; never do):");
    for a in &f.owner_only {
        let _ = write!(head, " {};", text(a));
    }
    head.pop();
    head.push_str(
        ".\n- Family rules: a merge needs a clean receipt from a family other than the author's (ROLE-11)",
    );
    let names = |pick: &dyn Fn(&hgl_ai_config::RepoGate) -> bool| {
        cfg.github
            .gate
            .iter()
            .filter(|(_, g)| pick(g))
            .map(|(r, _)| text(r))
            .collect::<Vec<_>>()
    };
    let bar = names(&|g| g.owner_bar);
    if !bar.is_empty() {
        let _ = write!(
            head,
            "; owner bar, also excluding the signing architect's family: {}",
            bar.join(", ")
        );
    }
    let open = names(&|g| !g.review_receipt);
    if !open.is_empty() {
        let _ = write!(head, "; no receipt required: {}", open.join(", "));
    }
    if !cfg.github.spec_repos.is_empty() {
        let spec: Vec<_> = cfg.github.spec_repos.iter().map(|r| text(r)).collect();
        let _ = write!(head, "; routed by hand: {}", spec.join(", "));
    }
    head.push_str(".\n");
    let mut s = String::new();
    let tick = cfg.console.as_ref().map_or_else(
        || "the console's `status_every`".to_string(),
        |c| format!("every {} (`[console] status_every`)", text(&c.status_every)),
    );
    let post = f.status_post_every.as_deref().map_or_else(
        || "at every tick".to_string(),
        |p| format!("every {}", text(p)),
    );
    let _ = writeln!(s, "- Ticks: {tick}; status post {post}.");
    if f.open_prs.is_empty() {
        s.push_str("- Open-PR caps: none configured.\n");
    } else {
        let caps: Vec<_> = f
            .open_prs
            .iter()
            .map(|(r, n)| format!("{} {n}", text(r)))
            .collect();
        let _ = writeln!(
            s,
            "- Open-PR caps: {}; other repositories uncapped.",
            caps.join(", ")
        );
    }
    let pool = &cfg.github.implementor_pool;
    if pool.seats.is_empty() {
        s.push_str("- Worker pool: none; `pick-worker` names no seat.\n");
    } else {
        let _ = write!(
            s,
            "- Worker pool: {}; free below {} active tasks",
            seats(&pool.seats),
            pool.max_active
        );
        if !pool.exclude.is_empty() {
            let _ = write!(s, "; excluded {}", seats(&pool.exclude));
        }
        s.push_str(".\n");
    }
    if cfg.github.review_pools.is_empty() {
        s.push_str("- Reviewer pools: none; route every review by hand.\n");
    } else {
        s.push_str("- Reviewer pools:\n");
        for (repo, p) in &cfg.github.review_pools {
            let mut parts = Vec::new();
            for (name, v) in [
                ("tier1", &p.tier1),
                ("tier2", &p.tier2),
                ("tier3", &p.tier3),
            ] {
                if let Some(v) = v {
                    parts.push(format!("{name} {}", seats(v)));
                }
            }
            if !p.seats.is_empty() {
                parts.push(format!("fallback {}", seats(&p.seats)));
            }
            if p.manual {
                parts.push("manual".into());
            }
            let _ = writeln!(s, "  - {}: {}", text(repo), parts.join("; "));
        }
    }
    // Preferences last: only their tail can be cut.
    if f.prefer.is_empty() {
        s.push_str("- Work preferences: none; use the worker pool order.\n");
    } else {
        s.push_str("- Work preferences (first matching row):\n");
        for p in &f.prefer {
            let mut when = Vec::new();
            when.push(p.class.map_or("any class".into(), |c| format!("class {c}")));
            if let Some(w) = &p.work {
                when.push(format!("work {}", text(w)));
            }
            if let Some(h) = &p.hours {
                when.push(format!("{} {}", text(h), cfg.owner.timezone.name()));
            }
            let _ = write!(s, "  - {}:", when.join(", "));
            if !p.seats.is_empty() {
                let _ = write!(s, " seats {};", seats(&p.seats));
            }
            if !p.models.is_empty() {
                let models: Vec<_> = p.models.iter().map(|m| text(m)).collect();
                let _ = write!(s, " models {};", models.join(", "));
            }
            s.pop();
            if let Some(n) = &p.note {
                let _ = write!(s, " ({})", text(n));
            }
            s.push('\n');
        }
    }
    let room = MAX_POLICY.saturating_sub(head.len());
    head.push_str(&truncate(&s, room));
    head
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
            s.push_str(CONTROLLER_RUNBOOK);
            if let Some(policy) = c.fleet_policy {
                s.push_str(policy);
            }
        }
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
    let budget =
        MAX_PROMPT.saturating_sub(s.len() + header_budget * notes.len()) / notes.len().max(1);
    for (i, (seq, delivered, n)) in notes.iter().enumerate() {
        let _ = write!(
            s,
            "\n--- Note {} of {}: {} from {} to {}",
            i + 1,
            notes.len(),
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
            families: Vec::new(),
            class: None,
            class_seq: None,
            local_branch: None,
        }
    }

    fn ctx<'a>(t: Option<&'a TaskFile>, s: &'a Seat) -> Context<'a> {
        Context {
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
            fleet_policy: None,
        }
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
"#,
        )
        .unwrap();
        c
    }

    #[test]
    fn the_fleet_policy_renders_every_source_bounded_and_redacted() {
        let mut cfg = policy_config();
        let p = fleet_policy(&cfg);
        for needle in [
            "- Ticks: every 1h (`[console] status_every`); status post every 3h.",
            "- Open-PR caps: demo 4; other repositories uncapped.",
            "  - class simple, work docs, 22:00-06:00 Asia/Dubai: seats w2; models m-light (off-peak metered)",
            "- Worker pool: w1, w2; free below 2 active tasks; excluded w3.",
            "  - demo: tier1 r1; fallback r2",
            "family other than the author's (ROLE-11)",
            "owner bar, also excluding the signing architect's family: spec",
            "no receipt required: notes",
            "routed by hand: spec",
            "- Owner-only (escalate; never do): release tags; ",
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
            "force-merges of owner-authored pull requests (prepare the exact command)",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        cfg.github.spec_repos = vec!["s".repeat(4 * MAX_POLICY)];
        assert!(fleet_policy(&cfg).len() <= MAX_POLICY + 100);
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
            "- Family rules: a merge needs a clean receipt",
            "owner bar, also excluding the signing architect's family: spec",
            "- Open-PR caps: demo 4",
            "- Reviewer pools:",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        assert!(p.len() <= MAX_POLICY + 100, "{}", p.len());
    }

    #[test]
    fn a_controller_turn_names_its_triggers_and_carries_runbook_and_policy() {
        let s = seat("claude");
        let cfg = policy_config();
        let policy = fleet_policy(&cfg);
        let mut c = ctx(None, &s);
        c.role = Role::Controller;
        c.fleet_policy = Some(&policy);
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
            "or one whose action is `escalate`",
            "a hand-written Ready comment",
            "when the policy's status interval has passed",
            "not `train status`",
            "Never record a ruling from a non-answer",
            "Fleet policy (this host's configuration):",
            "Open-PR caps: demo 4",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
        let mut w = ctx(None, &s);
        w.fleet_policy = Some(&policy);
        let p = build(&w, &[(1, 1, &tick)]);
        assert!(!p.contains("Controller runbook") && !p.contains("Fleet policy"));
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
