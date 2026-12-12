//! `gh approve` and `gh sendback`: the controller's verdict on one exact head (ROLE-9). The
//! verdict is refused when the pull request has moved; otherwise it is posted as one GitHub
//! comment (PROTO-1: the record) and then sent as an `approved` or `sendback` note to the
//! author's seat.

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note, ReceiptKind, ReviewReceipt, Role, Seat, TaskClass, Verdict};

use crate::exec::Gh;
use crate::forge::{self, Forge};
use crate::{Result, Settings, gate, invalid, land, short, state};

#[derive(Debug, Clone)]
pub struct VerdictOpts {
    /// `Approved` or `Sendback`.
    pub kind: Kind,
    /// Seats to send to; else the author's, found as for `landed`.
    pub to: Vec<Seat>,
    /// The task's issue; else the one registered for the head branch, else the PR number.
    pub issue: Option<u64>,
    pub body: String,
    /// A `sendback`'s new class (ROLE-15).
    pub class: Option<TaskClass>,
    pub comment: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictOutcome {
    Sent(String),
    Would(String),
    /// The verdict does not apply: the line says why.
    Refused(String),
}

pub struct SignoffRequest<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub head: &'a str,
    pub seat: &'a Seat,
    pub evidence: &'a str,
    pub dry_run: bool,
}

pub async fn signoff<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    request: SignoffRequest<'_>,
) -> Result<VerdictOutcome> {
    let SignoffRequest {
        repo,
        pr: number,
        head,
        seat,
        evidence,
        dry_run,
    } = request;
    hgl_ai_proto::check_head(head)?;
    let repo = s.repo_name(repo);
    if !s.repos.contains(&repo) {
        return Err(invalid("sign-off requires a configured repository"));
    }
    if evidence.trim().is_empty() {
        return Err(invalid("empty sign-off body"));
    }
    let hosts = bus.hosts().await?;
    let architect = hosts
        .iter()
        .filter(|host| host.host == s.host)
        .flat_map(|host| &host.seats)
        .find(|record| &record.seat == seat && record.role == Role::Architect)
        .ok_or_else(|| invalid("sign-off requires a registered architect seat on this host"))?;
    let pr = gate::fetch_pr(gh, s, &repo, number).await?;
    let full = s.full(&repo);
    if pr.head != head || pr.state != "open" || pr.merged || !pr.head_is_on(&full) {
        return Ok(VerdictOutcome::Refused(format!(
            "{repo}#{number} is not open at the requested head in {full}"
        )));
    }
    let receipt = ReviewReceipt {
        kind: ReceiptKind::Signoff,
        repo: repo.clone(),
        pr: number,
        head: head.into(),
        main: gate::main_head(gh, s, &repo).await?,
        review_base: None,
        reviewer: seat.clone(),
        family: architect.family,
        model: architect.model.clone(),
        verdict: Verdict::Clean,
        evidence: evidence.trim_end().into(),
        limitations: String::new(),
        findings: Vec::new(),
        disputes: Default::default(),
    };
    if !state::architect_family_matches(&hosts, &receipt) {
        return Err(invalid("conflicting architect seat records"));
    }
    let body = serde_json::to_string(&receipt).map_err(|_| invalid("cannot encode sign-off"))?;
    let mut note = Note::new(seat.clone(), s.controller.clone(), Kind::Receipt, body);
    note.repo = Some(repo.clone());
    note.issue = number;
    note.head = Some(head.into());
    hgl_ai_bus::check_note(&note)?;
    if dry_run {
        return Ok(VerdictOutcome::Would(format!(
            "would comment and send sign-off for {repo}#{number} at {head}"
        )));
    }
    let latest = gate::fetch_pr(gh, s, &repo, number).await?;
    if latest.head != head
        || latest.state != "open"
        || latest.merged
        || latest.branch != pr.branch
        || !latest.head_is_on(&full)
    {
        return Ok(VerdictOutcome::Refused(format!(
            "{repo}#{number} changed before sign-off"
        )));
    }
    let comment = format!(
        "[{}] ({seat}) Sign-off: {repo}#{number} at {head}\n\n{}\n",
        architect.runtime, receipt.evidence
    );
    post_once(
        &forge::for_repo(gh, s, &repo)
            .map_err(crate::redacted_gh_error("posting the sign-off comment"))?,
        s,
        &repo,
        number,
        &format!("signoff/{seat}"),
        head,
        &comment,
    )
    .await
    .map_err(crate::redacted_gh_error("posting the sign-off comment"))?;
    bus.send(&note).await?;
    if let Some(event) = hgl_ai_proto::Event::for_note(&note) {
        bus.publish_hub_event_best_effort(&event).await;
    }
    Ok(VerdictOutcome::Sent(format!(
        "sign-off for {repo}#{number} at {head}: commented and sent"
    )))
}

/// The line that names an operation on a pull request: the action, the pull request, the
/// exact head and a digest of what is said, independent of the human-readable text around
/// it. A retry says the same and so repeats it; another sendback at the same head says
/// something else and so differs.
fn operation_marker(action: &str, repo: &str, number: u64, head: &str, body: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(body.trim_end().as_bytes()));
    format!(
        "<!-- hgl-ai-op:{action}:{repo}#{number}:{head}:{} -->",
        &digest[..16]
    )
}

/// Post `body` on the pull request once for this operation (`action` at `head`). The
/// comment carries the operation's marker; a note author's comment with that marker is the
/// operation already done, so a retry after an answer that was lost (a truncated response, a
/// timeout) finds what the first attempt made instead of posting a second comment. Two
/// verdicts at different heads, or of different kinds, never stand for one another, whatever
/// their text says.
pub(crate) async fn post_once(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    number: u64,
    action: &str,
    head: &str,
    body: &str,
) -> Result<()> {
    let marker = operation_marker(action, repo, number, head, body);
    let comments = forge.issue_comments(repo, number).await?;
    if crate::bot::by_note_authors(&comments, &s.note_authors)
        .iter()
        .any(|c| c.body.trim_end().lines().next_back() == Some(marker.as_str()))
    {
        return Ok(());
    }
    forge
        .post_comment(repo, number, &format!("{}\n{marker}\n", body.trim_end()))
        .await?;
    Ok(())
}

/// The body with a first line that names the runtime and the action (PROTO-11), unless it
/// has one already.
pub fn with_first_line(
    body: &str,
    runtime: &str,
    kind: Kind,
    repo: &str,
    pr: u64,
    head: &str,
) -> String {
    let body = body.trim_end();
    if body.starts_with('[') {
        return format!("{body}\n");
    }
    let action = if kind == Kind::Approved {
        "Approved"
    } else {
        "Sent back"
    };
    format!(
        "[{runtime}] {action}: {repo}#{pr} at {}\n\n{body}\n",
        short(head)
    )
}

pub async fn verdict<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    number: u64,
    head: &str,
    o: &VerdictOpts,
) -> Result<VerdictOutcome> {
    hgl_ai_proto::check_head(head)?;
    if !matches!(o.kind, Kind::Approved | Kind::Sendback) {
        return Err(invalid(format!(
            "a verdict is approved or sendback, not {}",
            o.kind
        )));
    }
    if o.body.trim().is_empty() {
        return Err(invalid("empty verdict body"));
    }
    if o.class.is_some() && o.kind != Kind::Sendback {
        return Err(invalid("only a sendback moves a task's class (ROLE-15)"));
    }
    let pr = gate::fetch_pr(gh, s, repo, number).await?;
    if pr.merged || pr.state != "open" {
        return Ok(VerdictOutcome::Refused(format!(
            "{repo} #{number} is {}",
            if pr.merged { "merged" } else { "closed" }
        )));
    }
    if pr.head != head {
        return Ok(VerdictOutcome::Refused(format!(
            "{repo} #{number} head {} is not {}: head moved, no verdict",
            short(&pr.head),
            short(head)
        )));
    }
    let full_repo = s.full(repo);
    if !pr.head_is_on(&full_repo) {
        return Ok(VerdictOutcome::Refused(
            "the PR head branch is outside the task repository".into(),
        ));
    }
    hgl_ai_proto::check_branch(&pr.branch)?;
    if crate::precheck::sensitive(&pr.branch) {
        return Ok(VerdictOutcome::Refused(
            "PR head branch contains sensitive text".into(),
        ));
    }
    let trees = match bus {
        Some(bus) => bus.trees().await?,
        None => Vec::new(),
    };
    let issue = o
        .issue
        .unwrap_or_else(|| state::pr_task(&trees, repo, &pr.branch, number));
    let body = with_first_line(&o.body, &s.controller_runtime, o.kind, repo, number, head);
    let bus = match bus {
        Some(b) if !o.dry_run => b,
        _ => {
            let to = if o.to.is_empty() {
                "the author's seat".to_string()
            } else {
                o.to.iter()
                    .map(Seat::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let comment = if o.comment {
                format!("comment on {repo}#{number} and ")
            } else {
                String::new()
            };
            let class = o.class.map(|c| format!(" (class {c})")).unwrap_or_default();
            return Ok(VerdictOutcome::Would(format!(
                "would {comment}send {}{class} for {repo}-{issue} at {} to {to}",
                o.kind,
                short(head)
            )));
        }
    };
    let to = if o.to.is_empty() {
        land::author_seats(
            gh,
            s,
            bus,
            &trees,
            repo,
            &pr.branch,
            number,
            Some(issue),
            true,
        )
        .await?
    } else {
        o.to.clone()
    };
    if to.is_empty() {
        return Err(invalid(format!(
            "no seat found for {repo}#{number}; give --to"
        )));
    }
    // Recipient resolution may have read the registry, hosts and GitHub comments.
    // Check the PR again before publishing the verdict.
    let current = gate::fetch_pr(gh, s, repo, number).await?;
    if current.head != head
        || current.branch != pr.branch
        || !current.head_is_on(&full_repo)
        || current.state != "open"
        || current.merged
    {
        return Ok(VerdictOutcome::Refused(format!(
            "{repo} #{number} changed while resolving its verdict"
        )));
    }
    if o.comment {
        post_once(
            &forge::for_repo(gh, s, repo)?,
            s,
            repo,
            number,
            &o.kind.to_string(),
            head,
            &body,
        )
        .await?;
    }
    let mut sent = Vec::new();
    for seat in &to {
        let mut n = Note::new(s.controller.clone(), seat.clone(), o.kind, body.clone());
        n.repo = Some(repo.to_string());
        n.issue = issue;
        n.head = Some(head.to_string());
        n.branch = Some(pr.branch.clone());
        n.class = o.class;
        bus.send(&n).await?;
        sent.push(seat.to_string());
    }
    Ok(VerdictOutcome::Sent(format!(
        "{} {repo}#{number} at {}: sent to {}{}",
        o.kind,
        short(head),
        sent.join(", "),
        if o.comment { ", commented" } else { "" }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::testutil::{fixture, settings};

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    fn writes(gh: &FakeGh) -> usize {
        gh.calls().iter().filter(|c| c.contains("-X POST")).count()
    }

    /// The forge kept the comment but the answer was lost (a truncated response). The retry
    /// of the same operation finds it and posts no second one; an operation is its action
    /// and exact head, never the text around it.
    #[tokio::test]
    async fn a_retry_after_a_lost_answer_finds_the_comment_the_first_attempt_made() {
        let s = settings();
        let other_head = "2".repeat(40);
        // The same caller-supplied first line at two heads: the text is identical.
        let text = "[claude] Approved: read in full";
        let first = FakeGh::default()
            .on("issues/7/comments?", "[]")
            .on("-X POST", "{\"id\":");
        let forge = crate::forge::for_repo(&first, &s, "alpha").unwrap();
        let attempt = post_once(&forge, &s, "alpha", 7, "Approved", HEAD, text).await;
        assert!(attempt.is_err());
        assert_eq!(writes(&first), 1);
        let posted = first.sent_bodies("issues/7/comments").pop().unwrap();
        assert!(posted.starts_with(text), "{posted}");
        assert!(posted.contains(&format!("hgl-ai-op:Approved:alpha#7:{HEAD}")));

        // The forge persisted it: the retry reads it back and writes nothing.
        let ours = serde_json::json!([{"user": {"login": s.note_authors[0]}, "body": posted}]);
        let script = |login: &str| {
            let list = serde_json::json!([{"user": {"login": login}, "body": posted}]);
            FakeGh::default()
                .on("issues/7/comments?", &list.to_string())
                .on("-X POST", "{}")
        };
        let retry = FakeGh::default()
            .on("issues/7/comments?", &ours.to_string())
            .on("-X POST", "{}");
        let forge = crate::forge::for_repo(&retry, &s, "alpha").unwrap();
        post_once(&forge, &s, "alpha", 7, "Approved", HEAD, text)
            .await
            .unwrap();
        assert_eq!(writes(&retry), 0);

        // Not the same operation: another head with identical text, another action at the
        // same head, a marker from anyone but a note author.
        for (login, action, head) in [
            (s.note_authors[0].as_str(), "Approved", other_head.as_str()),
            (s.note_authors[0].as_str(), "Sent back", HEAD),
            ("stranger", "Approved", HEAD),
        ] {
            let gh = script(login);
            let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
            post_once(&forge, &s, "alpha", 7, action, head, text)
                .await
                .unwrap();
            assert_eq!(writes(&gh), 1, "{login} {action} {head}");
        }
        // Other findings at the same head and action are another sendback, which a retry of
        // the first does not stand for.
        let gh = script(s.note_authors[0].as_str());
        let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
        post_once(
            &forge,
            &s,
            "alpha",
            7,
            "Approved",
            HEAD,
            "[claude] Approved: other findings",
        )
        .await
        .unwrap();
        assert_eq!(writes(&gh), 1);
        // A marker quoted before the footer is not the footer.
        let marker = posted.lines().next_back().unwrap().to_string();
        let quoted = format!("{marker}\nand something after it");
        let list = serde_json::json!([{"user": {"login": s.note_authors[0]}, "body": quoted}]);
        let gh = FakeGh::default()
            .on("issues/7/comments?", &list.to_string())
            .on("-X POST", "{}");
        let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
        post_once(&forge, &s, "alpha", 7, "Approved", HEAD, text)
            .await
            .unwrap();
        assert_eq!(writes(&gh), 1);
    }

    #[test]
    fn first_lines() {
        let b = with_first_line(
            "Read in full; probes pass.",
            "claude",
            Kind::Approved,
            "alpha",
            7,
            HEAD,
        );
        assert_eq!(
            b,
            "[claude] Approved: alpha#7 at 1f461fa7\n\nRead in full; probes pass.\n"
        );
        let b = with_first_line(
            "[claude] Sent back: two findings\n",
            "claude",
            Kind::Sendback,
            "alpha",
            7,
            HEAD,
        );
        assert_eq!(b, "[claude] Sent back: two findings\n");
    }

    /// hgl-ai#1074: a normal one-line body is posted as written, so the guard against a
    /// path-shaped body neither rewrites nor drops text.
    #[tokio::test]
    async fn a_normal_one_line_body_is_posted_unchanged() {
        let s = settings();
        let text = "[claude] Sent back: one finding at src/lib.rs:10";
        let gh = FakeGh::default()
            .on("issues/7/comments?", "[]")
            .on("-X POST", "{}");
        let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
        post_once(&forge, &s, "alpha", 7, "Sent back", HEAD, text)
            .await
            .unwrap();
        let posted = gh.sent_bodies("issues/7/comments").pop().unwrap();
        assert!(posted.starts_with(text), "{posted}");
    }

    fn opts(kind: Kind) -> VerdictOpts {
        VerdictOpts {
            kind,
            to: vec![],
            issue: None,
            body: "ok".into(),
            class: None,
            comment: true,
            dry_run: true,
        }
    }

    #[tokio::test]
    async fn exact_head_or_nothing() {
        let s = settings();
        let gh = crate::exec::ReadOnly(FakeGh::default().on("pulls/7", &fixture("pr-open.json")));
        let r = verdict(&gh, &s, None, "alpha", 7, HEAD, &opts(Kind::Approved))
            .await
            .unwrap();
        assert_eq!(
            r,
            VerdictOutcome::Would("would comment on alpha#7 and send approved for alpha-7 at 1f461fa7 to the author's seat".into())
        );
        let moved = verdict(
            &gh,
            &s,
            None,
            "alpha",
            7,
            &"e".repeat(40),
            &opts(Kind::Sendback),
        )
        .await
        .unwrap();
        assert!(matches!(moved, VerdictOutcome::Refused(l) if l.contains("head moved")));
        let merged =
            crate::exec::ReadOnly(FakeGh::default().on("pulls/7", &fixture("pr-merged.json")));
        assert!(matches!(
            verdict(&merged, &s, None, "alpha", 7, HEAD, &opts(Kind::Approved))
                .await
                .unwrap(),
            VerdictOutcome::Refused(_)
        ));
        assert!(
            verdict(&gh, &s, None, "alpha", 7, HEAD, &opts(Kind::Landed))
                .await
                .is_err()
        );
        let mut up = opts(Kind::Sendback);
        up.class = Some(TaskClass::Complex);
        up.issue = Some(980);
        assert_eq!(
            verdict(&gh, &s, None, "alpha", 7, HEAD, &up).await.unwrap(),
            VerdictOutcome::Would("would comment on alpha#7 and send sendback (class complex) for alpha-980 at 1f461fa7 to the author's seat".into())
        );
        up.kind = Kind::Approved;
        assert!(verdict(&gh, &s, None, "alpha", 7, HEAD, &up).await.is_err());
    }

    #[tokio::test]
    async fn a_sensitive_head_branch_is_refused_without_echoing_it() {
        let s = settings();
        let secret = format!("ghp_{}", "z".repeat(36));
        let pr = fixture("pr-open.json").replace("codex/980-format-patterns", &secret);
        let gh = FakeGh::default().on("pulls/7", &pr);
        let outcome = verdict(&gh, &s, None, "alpha", 7, HEAD, &opts(Kind::Sendback))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            VerdictOutcome::Refused("PR head branch contains sensitive text".into())
        );
    }
}
