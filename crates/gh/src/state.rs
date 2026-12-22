//! Formats of `HGL_STATE/main` and `HGL_STATE/landed.log` (docs/protocol.md §8), the
//! verdict keys the gate reads, and who a `landed` note goes to.

use std::sync::LazyLock;

use hgl_ai_proto::{
    BatchReviewReceipt, Family, HostRecord, Kind, Note, ReceiptKind, ReviewReceipt, Role, Seat,
    TreeRecord, Verdict, check_head,
};
use regex::Regex;

use crate::{Result, invalid, short};

pub const KEY_MAIN: &str = "main";
pub const KEY_LANDED: &str = "landed.log";
pub const KEY_PRS: &str = "prs";
pub use crate::guard::KEY_HOLD;
/// The claimable queue and open issues by label (`backlog::Backlog`).
pub const KEY_BACKLOG: &str = "backlog";
/// The last note of each task with a worktree (`tasks`).
pub const KEY_TASKS: &str = "tasks";
/// Lines of `landed.log` kept: far below the bus's 1 MiB value limit; GitHub holds the rest.
pub const LANDED_KEEP: usize = 2000;

/// `<UTC> <repo> #<pr> <merge sha>`
pub fn landed_line(stamp: &str, repo: &str, pr: u64, merge: &str) -> String {
    format!("{stamp} {repo} #{pr} {merge}")
}

/// `updated <UTC>`, `<repo> main <sha>` per repository, then `<wrapper> pins <path> <sha>`.
pub fn render_main(
    stamp: &str,
    mains: &[(String, String)],
    wrapper: &str,
    pins: &[(String, String)],
) -> String {
    let mut s = format!("updated {stamp}\n");
    for (repo, sha) in mains {
        s.push_str(&format!("{repo} main {sha}\n"));
    }
    for (path, sha) in pins {
        s.push_str(&format!("{wrapper} pins {path} {sha}\n"));
    }
    s
}

static ISSUE_IN_BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^q?([0-9]+)(?:[-_/]|$)").unwrap());

/// The issue a branch is for: `<prefix><issue>-<slug>` (docs/design.md §5), or the older
/// `<prefix>q<issue>-<slug>`.
pub fn issue_from_branch(branch: &str, prefix: &str) -> Option<u64> {
    let rest = branch.strip_prefix(prefix)?;
    ISSUE_IN_BRANCH.captures(rest)?[1].parse().ok()
}

/// The implementor task of a PR. A tree keyed to the PR wins even if it still
/// has a title-derived branch. Otherwise reuse a task bound to the exact ref,
/// else the task the branch names (after `prefix`) when an implementor tree
/// holds it: a tree records one branch at a time, so a task's other pull
/// requests are found only by name (hgl-ai#3233).
pub(crate) fn pr_task(
    trees: &[TreeRecord],
    repo: &str,
    branch: &str,
    pr: u64,
    prefix: &str,
) -> u64 {
    registered_pr_task(trees, repo, branch, pr)
        .or_else(|| {
            issue_from_branch(branch, prefix)
                .filter(|issue| !current_trees(trees, repo, *issue).is_empty())
        })
        .unwrap_or(pr)
}

/// The task whose implementor tree is on `branch`.
pub(crate) fn branch_task(trees: &[TreeRecord], repo: &str, branch: &str) -> Option<u64> {
    trees
        .iter()
        .filter(|t| t.task.repo == repo && !t.review && t.branch.as_deref() == Some(branch))
        .max_by_key(|t| (handoff(t), t.task.issue))
        .map(|t| t.task.issue)
}

/// A matching registered task, without the synthetic PR-number fallback.
pub(crate) fn registered_pr_task(
    trees: &[TreeRecord],
    repo: &str,
    branch: &str,
    pr: u64,
) -> Option<u64> {
    registered_pr_tasks(trees, repo, branch, pr)
        .max_by_key(|t| (t.task.issue == pr, handoff(t), t.task.issue))
        .map(|t| t.task.issue)
}

/// All live implementor bindings for the pull request or its exact branch.
pub(crate) fn registered_pr_tasks<'a>(
    trees: &'a [TreeRecord],
    repo: &'a str,
    branch: &'a str,
    pr: u64,
) -> impl Iterator<Item = &'a TreeRecord> {
    trees.iter().filter(move |t| {
        t.task.repo == repo
            && !t.review
            && (t.task.issue == pr || t.branch.as_deref() == Some(branch))
    })
}

/// The seats a `landed` note should reach besides `all`: the implementor trees registered
/// for this issue; else a known seat named as the branch's last part
/// (`codex/q695-helper-w5`); else the seat that signed the `Ready` comment.
pub fn author_seats(
    trees: &[TreeRecord],
    repo: &str,
    branch: &str,
    issue: u64,
    known: &[String],
    signers: &[String],
) -> Vec<Seat> {
    fn add(out: &mut Vec<Seat>, s: &str) {
        if let Ok(seat) = Seat::new(s)
            && !seat.is_broadcast()
            && !out.contains(&seat)
        {
            out.push(seat);
        }
    }
    let mut out: Vec<Seat> = Vec::new();
    for t in trees
        .iter()
        .filter(|t| t.task.repo == repo && t.task.issue == issue && !t.review)
    {
        add(&mut out, t.seat.as_str());
    }
    if out.is_empty()
        && let Some(last) = branch.rsplit(['-', '/']).next()
        && known.iter().any(|k| k == last)
    {
        add(&mut out, last);
    }
    if out.is_empty() {
        for s in signers
            .iter()
            .filter(|s| known.is_empty() || known.contains(s))
        {
            add(&mut out, s);
        }
    }
    out
}

/// The seats a verdict (`approved`, `sendback`) should reach: the task's current seat, the
/// one whose implementor tree ran the newest `assign` or `sendback` (`TreeRecord::handoff_seq`,
/// else the note that made it, `seq`; a task moved to another seat and maybe back, PROTO-21);
/// else, with no tree recording a note, as [`author_seats`].
pub fn current_seats(
    trees: &[TreeRecord],
    repo: &str,
    branch: &str,
    issue: u64,
    known: &[String],
    signers: &[String],
) -> Vec<Seat> {
    let current = current_trees(trees, repo, issue);
    if current.is_empty() {
        return author_seats(&[], repo, branch, issue, known, signers);
    }
    let mut out = Vec::new();
    for t in current {
        if !out.contains(&t.seat) {
            out.push(t.seat.clone());
        }
    }
    out
}

/// The registered recipient and task of an automatic verdict. Every winning
/// record must name the same seat.
pub(crate) fn current_implementor<'a>(
    trees: &'a [TreeRecord],
    repo: &str,
    issue: u64,
) -> Option<&'a TreeRecord> {
    let current = current_trees(trees, repo, issue);
    let first = *current.first()?;
    (!first.seat.is_reserved()
        && first.task.issue != 0
        && current.iter().all(|t| t.seat == first.seat))
    .then_some(first)
}

fn handoff(tree: &TreeRecord) -> (Option<i128>, Option<u64>) {
    tree.handoff_position()
}

pub(crate) fn current_trees<'a>(
    trees: &'a [TreeRecord],
    repo: &str,
    issue: u64,
) -> Vec<&'a TreeRecord> {
    let mine = |t: &&TreeRecord| t.task.repo == repo && !t.review && t.task.issue == issue;
    let newest = trees.iter().filter(mine).map(handoff).max();
    trees
        .iter()
        .filter(mine)
        .filter(|t| Some(handoff(t)) == newest)
        .collect()
}

/// The task's author families (ROLE-11): the families recorded in the implementor trees of
/// `repo` registered for this issue (`HGL_TREES`, written by the bridges).
pub fn author_families(trees: &[TreeRecord], repo: &str, issue: u64) -> Vec<Family> {
    let mut out: Vec<Family> = trees
        .iter()
        .filter(|t| t.task.repo == repo && t.task.issue == issue && !t.review)
        .flat_map(|t| t.families.iter().copied())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The review receipt (PROTO-19) a `receipt` note's body carries: the body as JSON, or the
/// JSON object inside it (a fenced block, a line of text around it). `None` for a body that
/// holds none (a desk receipt, PROTO-18).
pub fn parse_receipt(body: &str) -> Option<ReviewReceipt> {
    receipt_json(body)
}

pub(crate) fn receipt_repo<'a>(owner: &str, repo: &'a str) -> Result<&'a str> {
    let repo = match repo.split_once('/') {
        Some((login, name)) if login.eq_ignore_ascii_case(owner) => name,
        Some(_) => {
            return Err(invalid(
                "receipt repository owner does not match github.owner",
            ));
        }
        None => repo,
    };
    hgl_ai_proto::build::check_repo(repo)
        .map_err(|_| invalid("invalid receipt repository. Use a bare repository name."))?;
    Ok(repo)
}

/// Validate either PROTO-19 form against its note. Only individual receipts
/// supply routing metadata. With no envelope task, use the individual body.
pub(crate) fn validate_receipt(owner: &str, note: &Note) -> Result<Option<ReviewReceipt>> {
    if let Some(receipt) = parse_receipt(&note.body) {
        return bind_receipt(owner, note, true, receipt).map(Some);
    }
    if let Some(receipt) = receipt_json::<BatchReviewReceipt>(&note.body) {
        bind_batch_receipt(owner, note, receipt)?;
        return Ok(None);
    }
    if let Some(body) = receipt_json::<serde_json::Value>(&note.body)
        && let Some(family) = body.get("family")
        && !family
            .as_str()
            .is_some_and(|f| f.to_ascii_lowercase().parse::<Family>().is_ok())
    {
        return Err(invalid("invalid receipt family"));
    }
    Err(invalid(
        "receipt body must contain a valid PROTO-19 JSON review receipt (individual or batch). See the hgl-ai skill's Reviewer section.",
    ))
}

fn receipt_json<T: serde::de::DeserializeOwned>(body: &str) -> Option<T> {
    if let Ok(r) = serde_json::from_str(body.trim()) {
        return Some(r);
    }
    let (a, z) = (body.find('{')?, body.rfind('}')?);
    (a < z).then(|| serde_json::from_str(&body[a..=z]).ok())?
}

/// A batch receipt bound to the draft PR and tip in the routed note.
pub fn routed_batch_receipt(owner: &str, note: &Note, draft_pr: u64) -> Option<BatchReviewReceipt> {
    if note.kind != Kind::Receipt || note.issue != draft_pr {
        return None;
    }
    bind_batch_receipt(owner, note, receipt_json(&note.body)?).ok()
}

fn bind_batch_receipt(
    owner: &str,
    note: &Note,
    mut r: BatchReviewReceipt,
) -> Result<BatchReviewReceipt> {
    r.repo = receipt_repo(owner, &r.repo)?.to_owned();
    let repo = note
        .repo
        .as_deref()
        .map(|r| receipt_repo(owner, r))
        .transpose()?;
    let mut seen = std::collections::BTreeSet::new();
    (r.reviewer == note.sender
        && !r.reviewer.is_reserved()
        && repo == Some(r.repo.as_str())
        && note.issue != 0
        && Some(r.tip.as_str()) == note.head.as_deref()
        && check_head(&r.tip).is_ok()
        && check_head(&r.main).is_ok()
        && r.batch != 0
        && !r.model.trim().is_empty()
        && (1..=5).contains(&r.members.len())
        && r.members.iter().all(|m| {
            m.pr != 0 && m.pr != note.issue && seen.insert(m.pr) && check_head(&m.head).is_ok()
        }))
    .then_some(r)
    .ok_or_else(|| invalid("batch review receipt has invalid or mismatched draft PR, repository, reviewer, tip, main, model or members"))
}

/// The `Nats-Msg-Id` of what the coordinator sends for the input at `seq`.
pub(crate) fn routed_id(seq: u64) -> String {
    format!("coord-routing-{seq}")
}

/// The source sequence a coordinator output names in its `Nats-Msg-Id`.
pub(crate) fn forwarded_from(id: Option<&str>) -> Option<u64> {
    id?.strip_prefix("coord-routing-")?.parse().ok()
}

/// A delayed coordinator copy still answers at its source sequence. Any
/// publisher can set the header, so cap it at the actual delivery sequence.
pub(crate) fn review_sequence(delivery: u64, id: Option<&str>) -> u64 {
    forwarded_from(id).map_or(delivery, |source| source.min(delivery))
}

/// A review receipt whose payload agrees with the routed note's envelope.
pub fn routed_receipt(owner: &str, note: &Note) -> Option<ReviewReceipt> {
    bound_receipt(owner, note, false).filter(|r| r.kind == ReceiptKind::Review)
}

pub(crate) fn bound_receipt(
    owner: &str,
    note: &Note,
    task_optional: bool,
) -> Option<ReviewReceipt> {
    if note.kind != Kind::Receipt {
        return None;
    }
    bind_receipt(owner, note, task_optional, parse_receipt(&note.body)?).ok()
}

fn bind_receipt(
    owner: &str,
    note: &Note,
    task_optional: bool,
    mut receipt: ReviewReceipt,
) -> Result<ReviewReceipt> {
    if note.issue != 0 && note.issue != receipt.pr {
        return Err(invalid(format!(
            "receipt JSON pr #{} does not match --issue #{}. Use the pull request number for both.",
            receipt.pr, note.issue
        )));
    }
    receipt.repo = receipt_repo(owner, &receipt.repo)?.to_owned();
    let repo = note
        .repo
        .as_deref()
        .map(|r| receipt_repo(owner, r))
        .transpose()?;
    // Direct controller receipts may leave the PR and repo in their body.
    (receipt.reviewer == note.sender
        && (receipt.kind == ReceiptKind::Review
            || (!receipt.reviewer.is_reserved()
                && note.repo.is_some()
                && note.issue == receipt.pr
                && receipt.verdict == Verdict::Clean))
        && repo.map_or(task_optional, |r| r == receipt.repo)
        && (receipt.pr == note.issue || (task_optional && note.issue == 0))
        && receipt.pr != 0
        && Some(receipt.head.as_str()) == note.head.as_deref()
        && check_head(&receipt.head).is_ok()
        && check_head(&receipt.main).is_ok()
        && receipt
            .review_base
            .as_deref()
            .is_none_or(|base| check_head(base).is_ok())
        && !receipt.model.trim().is_empty())
    .then_some(receipt)
    .ok_or_else(|| {
        invalid("review receipt has invalid or mismatched task, reviewer, head, main or model")
    })
}

/// A current seat record can confirm or contradict the claimed reviewer family.
pub(crate) fn reviewer_family_matches(
    hosts: &[HostRecord],
    receipt: &ReviewReceipt,
) -> Option<bool> {
    reviewer_identity_matches(hosts, &receipt.reviewer, receipt.family)
}

/// Sign-off requires an advertised architect seat with a matching family.
pub(crate) fn architect_family_matches(hosts: &[HostRecord], receipt: &ReviewReceipt) -> bool {
    seat_identity_matches(hosts, &receipt.reviewer, receipt.family, Role::Architect) == Some(true)
}

pub(crate) fn reviewer_identity_matches(
    hosts: &[HostRecord],
    reviewer: &Seat,
    family: Family,
) -> Option<bool> {
    seat_identity_matches(hosts, reviewer, family, Role::Reviewer)
}

fn seat_identity_matches(
    hosts: &[HostRecord],
    seat: &Seat,
    family: Family,
    role: Role,
) -> Option<bool> {
    let mut records = hosts
        .iter()
        .flat_map(|host| &host.seats)
        .filter(|record| &record.seat == seat)
        .peekable();
    records.peek()?;
    Some(records.all(|record| record.role == role && record.family == family))
}

/// Body of a `landed` note (PROTO-11).
pub fn landed_body(
    runtime: &str,
    repo: &str,
    pr: u64,
    merge: &str,
    what: &str,
    closes: Option<u64>,
) -> String {
    let closes = closes.map(|i| format!(" Closes #{i}.")).unwrap_or_default();
    let what = if what.is_empty() {
        String::new()
    } else {
        format!(" ({what})")
    };
    format!(
        "[{runtime}] Landed on {repo} main: #{pr} at {}{what}.{closes} Heads are in state/main.\n",
        short(merge)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::TaskKey;

    #[test]
    fn landed_log() {
        let l = landed_line("20260105T120000Z", "alpha", 12, &"c".repeat(40));
        assert_eq!(l, format!("20260105T120000Z alpha #12 {}", "c".repeat(40)));
        assert!(crate::store::newest_lines(&"x\n".repeat(LANDED_KEEP + 1), LANDED_KEEP).is_some());
    }

    #[test]
    fn main_state() {
        let m = render_main(
            "20260105T120000Z",
            &[
                ("alpha".into(), "a".repeat(40)),
                ("beta".into(), "b".repeat(40)),
            ],
            "wrap",
            &[("alpha".into(), "a".repeat(40))],
        );
        let want = format!(
            "updated 20260105T120000Z\nalpha main {a}\nbeta main {b}\nwrap pins alpha {a}\n",
            a = "a".repeat(40),
            b = "b".repeat(40)
        );
        assert_eq!(m, want);
    }

    #[test]
    fn branches() {
        assert_eq!(issue_from_branch("codex/980-fix-x", "codex/"), Some(980));
        assert_eq!(
            issue_from_branch("codex/q695-module-helper-w5", "codex/"),
            Some(695)
        );
        assert_eq!(
            issue_from_branch("codex/pins-compiler-1e6311b6", "codex/"),
            None
        );
        assert_eq!(issue_from_branch("dependabot/cargo/x", "codex/"), None);
    }

    fn tree(seat: &str, repo: &str, issue: u64, branch: &str, review: bool) -> TreeRecord {
        TreeRecord {
            host: "h".into(),
            seat: Seat::new(seat).unwrap(),
            task: TaskKey {
                repo: repo.into(),
                issue,
            },
            review,
            path: "p".into(),
            branch: Some(branch.into()),
            created_at: "x".into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            seq: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        }
    }

    #[test]
    fn authors_and_receipts() {
        let mut a = tree("w1", "alpha", 980, "codex/q980-x", false);
        a.families = vec![Family::Gpt];
        let mut b = tree("w2", "alpha", 980, "", false);
        b.families = vec![Family::Claude, Family::Gpt];
        let mut r = tree("r1", "alpha", 980, "", true);
        r.families = vec![Family::Gemini];
        let mut other = tree("w3", "beta", 980, "codex/q980-x", false);
        other.families = vec![Family::Gemini];
        let trees = vec![a, b, r, other];
        assert_eq!(
            author_families(&trees, "alpha", 980),
            [Family::Claude, Family::Gpt],
            "the implementor trees of the task; a review tree is not an author"
        );
        assert!(author_families(&trees, "alpha", 7).is_empty());

        let json = r#"{"repo":"alpha","pr":7,"head":"h","main":"m","reviewer":"r1","family":"gemini","model":"gemini-4-neon","verdict":"clean","evidence":"e"}"#;
        let r = parse_receipt(json).unwrap();
        assert_eq!(
            (r.pr, r.family, r.limitations.as_str()),
            (7, Family::Gemini, "")
        );
        let wrapped = format!("[agy] Receipt: alpha#7\n\n```json\n{json}\n```\n");
        assert_eq!(parse_receipt(&wrapped), Some(r));
        assert_eq!(
            parse_receipt("[desk] Sets: alpha#7 at 1f461fa7 on main 0a0a0a0a, exit 0: r"),
            None
        );
        assert_eq!(parse_receipt(r#"{"repo":"alpha"}"#), None);
        assert_eq!(parse_receipt(&json.replace("clean", "maybe")), None);
    }

    #[test]
    fn landed_recipients() {
        let known: Vec<String> = ["w1", "w5", "r1"].map(String::from).to_vec();
        let trees = vec![
            tree("w1", "alpha", 980, "codex/980-x", false),
            tree("r1", "alpha", 981, "", true),
            tree("w9", "beta", 980, "", false),
        ];
        let seats = |v: Vec<Seat>| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            seats(author_seats(
                &trees,
                "alpha",
                "codex/980-x",
                980,
                &known,
                &[]
            )),
            ["w1"]
        );
        assert_eq!(
            seats(author_seats(
                &[],
                "alpha",
                "codex/q695-helper-w5",
                695,
                &known,
                &[]
            )),
            ["w5"]
        );
        assert_eq!(
            seats(author_seats(
                &[],
                "alpha",
                "codex/695-helper",
                695,
                &known,
                &["w5".into()]
            )),
            ["w5"]
        );
        assert!(
            author_seats(
                &[],
                "alpha",
                "codex/695-helper",
                695,
                &known,
                &["w8".into()]
            )
            .is_empty()
        );
        assert!(author_seats(&[], "alpha", "codex/695-x", 695, &known, &["all".into()]).is_empty());
    }

    /// r3's major on hgl-ai PR 25: once a task moved seats, a verdict reaches only its current
    /// seat, the one whose tree ran the newest handoff; `landed` still reaches every seat.
    #[test]
    fn a_verdict_goes_to_the_current_seat_only() {
        let known: Vec<String> = ["w1", "w2"].map(String::from).to_vec();
        let at = |seat, seq| TreeRecord {
            seq,
            ..tree(seat, "alpha", 17, "codex/q17-x", false)
        };
        let seats = |v: Vec<Seat>| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let moved = vec![
            at("w1", Some(10)),
            at("w2", Some(40)),
            tree("r1", "alpha", 17, "", true),
        ];
        assert_eq!(
            seats(current_seats(
                &moved,
                "alpha",
                "codex/q17-x",
                17,
                &known,
                &[]
            )),
            ["w2"]
        );
        assert_eq!(
            seats(author_seats(
                &moved,
                "alpha",
                "codex/q17-x",
                17,
                &known,
                &[]
            )),
            ["w1", "w2"],
            "landed cleans up every tree"
        );
        // Records from bridges before `seq`: every seat, as before.
        let old = vec![at("w1", None), at("w2", None)];
        assert_eq!(
            seats(current_seats(&old, "alpha", "codex/q17-x", 17, &known, &[])),
            ["w1", "w2"]
        );
        // One seat on two hosts (a moved seat) is one seat.
        let mut other = at("w2", Some(40));
        other.host = "h2".into();
        let mut two = vec![at("w1", Some(10)), at("w2", Some(40)), other];
        assert_eq!(
            seats(current_seats(&two, "alpha", "codex/q17-x", 17, &known, &[])),
            ["w2"]
        );
        assert_eq!(
            current_implementor(&two, "alpha", 17).map(|tree| tree.task.issue),
            Some(17)
        );
        two[2].seat = Seat::new("w3").unwrap();
        assert!(current_implementor(&two, "alpha", 17).is_none());
    }

    #[test]
    fn split_pr_verdicts_use_the_pr_tree_even_when_the_parent_has_the_exact_ref() {
        let landing = "codex/q231-automate-the-train";
        let mut trees = vec![
            tree("w4", "alpha", 231, landing, false),
            tree("w6", "alpha", 238, "codex/q238-build-the-train", false),
            tree("w4", "alpha", 241, "codex/q241-parent", false),
            tree("w4", "alpha", 254, "codex/q254-title-derived", false),
            tree("r1", "alpha", 257, "codex/q241c-intent-table", true),
        ];
        trees[0].handoff_seq = Some(100);
        for (pr, branch, seat) in [
            (238, landing, Some("w6")),
            (254, "codex/q241b-landing-fence", Some("w4")),
            (257, "codex/q241c-intent-table", None),
        ] {
            let issue = pr_task(&trees, "alpha", branch, pr, "codex/");
            assert_eq!(issue, pr);
            assert_eq!(
                current_implementor(&trees, "alpha", issue).map(|t| t.seat.as_str()),
                seat
            );
            assert_eq!(
                current_seats(&trees, "alpha", branch, issue, &[], &[])
                    .iter()
                    .map(Seat::as_str)
                    .collect::<Vec<_>>(),
                seat.into_iter().collect::<Vec<_>>()
            );
        }
        assert_eq!(
            pr_task(&trees, "alpha", "codex/q241-parent", 243, "codex/"),
            241
        );
    }

    /// hgl-ai#3233: one tree per task records one branch; the task's other pull
    /// request is found by its branch name.
    #[test]
    fn a_tasks_other_pull_request_is_found_by_its_branch_name() {
        let trees = [
            tree("w4", "alpha", 231, "codex/q231-second", false),
            tree("r1", "alpha", 300, "", true),
        ];
        let first = "codex/q231-first";
        assert_eq!(pr_task(&trees, "alpha", first, 238, "codex/"), 231);
        // No implementor tree holds the named task: the pull request is its own task.
        for branch in ["codex/q300-x", "codex/q999-x", "other/q231-first"] {
            assert_eq!(pr_task(&trees, "alpha", branch, 238, "codex/"), 238);
        }
    }

    /// hgl-ai#44: a task moved from w1 to w2 and back reuses w1's older tree; the verdict
    /// follows the newest handoff (w1's), not the newest tree (w2's).
    #[test]
    fn a_verdict_follows_the_newest_handoff_into_a_reused_tree() {
        let known: Vec<String> = ["w1", "w2"].map(String::from).to_vec();
        let at = |seat, seq, handoff_seq| TreeRecord {
            seq,
            handoff_seq,
            ..tree(seat, "alpha", 17, "codex/q17-x", false)
        };
        let seats = |v: &[TreeRecord]| {
            current_seats(v, "alpha", "codex/q17-x", 17, &known, &[])
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        };
        // assign w1 (10), sendback --to w2 (40), sendback --to w1 (60) into w1's tree.
        let back = vec![at("w1", Some(10), Some(60)), at("w2", Some(40), Some(40))];
        assert_eq!(seats(&back), ["w1"]);
        // Before the move back, w2 is current.
        let moved = vec![at("w1", Some(10), Some(10)), at("w2", Some(40), Some(40))];
        assert_eq!(seats(&moved), ["w2"]);
        // A record from a bridge before `handoff_seq` ranks by `seq`.
        let mixed = vec![at("w1", Some(10), Some(60)), at("w2", Some(40), None)];
        assert_eq!(seats(&mixed), ["w1"]);
        let mixed = vec![at("w1", Some(10), Some(30)), at("w2", Some(40), None)];
        assert_eq!(seats(&mixed), ["w2"]);
        let mut transferred = [at("w1", Some(40), Some(1)), at("w2", Some(2), Some(2))];
        transferred[0].notes_stream = Some(20);
        transferred[1].notes_stream = Some(20);
        assert_eq!(seats(&transferred), ["w2"]);
        transferred[0].handoff_seq = Some(41);
        transferred[0].notes_stream = Some(10);
        assert_eq!(seats(&transferred), ["w2"]);
        transferred[0].notes_stream = Some(20);
        assert_eq!(seats(&transferred), ["w1"]);
    }

    #[test]
    fn landed_note_body() {
        let b = landed_body(
            "claude",
            "alpha",
            12,
            &"c".repeat(40),
            "format patterns",
            Some(980),
        );
        assert_eq!(
            b,
            "[claude] Landed on alpha main: #12 at cccccccc (format patterns). Closes #980. Heads are in state/main.\n"
        );
        assert_eq!(
            landed_body("claude", "a", 1, "abc", "", None),
            "[claude] Landed on a main: #1 at abc. Heads are in state/main.\n"
        );
    }
}
