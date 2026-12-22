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
        .unwrap_or_else(|| state::pr_task(&trees, repo, &pr.branch, number, &s.branch_prefix));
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
    use crate::forge::http::Method;
    use crate::testutil::forgejo::{Fixture, Hook};
    use serde_json::json;

    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

    fn pull() -> Fixture {
        let fx = Fixture::new(&["alpha"]);
        fx.api
            .set(|r| r.pull(7, HEAD).branch = Some("codex/980-format-patterns".into()));
        fx
    }

    fn writes(fx: &Fixture) -> Vec<String> {
        fx.api
            .calls()
            .into_iter()
            .filter(|c| c.method == Method::Post)
            .map(|c| {
                assert_eq!(
                    c.path,
                    format!("repos/{}/issues/7/comments", fx.s.full("alpha"))
                );
                c.body.unwrap()["body"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    async fn post(fx: &Fixture, action: &str, head: &str, text: &str) -> Result<()> {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
            post_once(&forge, &fx.s, "alpha", 7, action, head, text).await
        })
        .await
    }

    /// Drop the transport after persistence. A malformed success body alone is
    /// provider-specific (#1838) and stays covered in the GitHub provider tests.
    #[tokio::test]
    async fn a_retry_after_a_lost_answer_finds_the_comment_the_first_attempt_made() {
        let fx = pull();
        let other_head = "2".repeat(40);
        let text = "[claude] Approved: read in full";
        fx.api.on(
            Method::Post,
            "issues/7/comments",
            1,
            Hook::After(Box::new(|reply| {
                assert_eq!(reply.status, 201);
                Err(crate::invalid("truncated response"))
            })),
        );
        assert!(post(&fx, "Approved", HEAD, text).await.is_err());
        let bodies = writes(&fx);
        assert_eq!(bodies.len(), 1);
        let posted = &bodies[0];
        assert!(posted.starts_with(text), "{posted}");
        assert!(posted.contains(&format!("hgl-ai-op:Approved:alpha#7:{HEAD}")));

        post(&fx, "Approved", HEAD, text).await.unwrap();
        assert_eq!(writes(&fx).len(), 1);

        let ours = fx.s.note_authors[0].as_str();
        let marker = posted.lines().next_back().unwrap();
        let quoted = format!("{marker}\nand something after it");
        for (login, action, head, previous, body) in [
            (ours, "Approved", other_head.as_str(), posted, text),
            (ours, "Sent back", HEAD, posted, text),
            ("stranger", "Approved", HEAD, posted, text),
            (
                ours,
                "Approved",
                HEAD,
                posted,
                "[claude] Approved: other findings",
            ),
            (ours, "Approved", HEAD, &quoted, text),
        ] {
            let other = pull();
            other.api.set(|r| {
                r.issue(7)
                    .comments
                    .push(json!({"id":1,"user":{"login":login},"body":previous}))
            });
            post(&other, action, head, body).await.unwrap();
            assert_eq!(writes(&other).len(), 1, "{login} {action} {head}");
        }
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
        let fx = pull();
        let text = "[claude] Sent back: one finding at src/lib.rs:10";
        post(&fx, "Sent back", HEAD, text).await.unwrap();
        let posted = writes(&fx).pop().unwrap();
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
        let fx = pull();
        let s = &fx.s;
        let gh = crate::exec::ReadOnly(fx.gh.clone());
        fx.run(async {
            let r = verdict(&gh, s, None, "alpha", 7, HEAD, &opts(Kind::Approved))
                .await
                .unwrap();
            assert_eq!(
                r,
                VerdictOutcome::Would("would comment on alpha#7 and send approved for alpha-7 at 1f461fa7 to the author's seat".into())
            );
            let moved = verdict(
                &gh,
                s,
                None,
                "alpha",
                7,
                &"e".repeat(40),
                &opts(Kind::Sendback),
            )
            .await
            .unwrap();
            assert!(matches!(moved, VerdictOutcome::Refused(l) if l.contains("head moved")));
            fx.api.set(|r| r.pulls.get_mut(&7).unwrap().merged = Some("2".repeat(40)));
            assert!(matches!(
                verdict(&gh, s, None, "alpha", 7, HEAD, &opts(Kind::Approved))
                    .await
                    .unwrap(),
                VerdictOutcome::Refused(_)
            ));
            fx.api.set(|r| r.pulls.get_mut(&7).unwrap().merged = None);
            assert!(
                verdict(&gh, s, None, "alpha", 7, HEAD, &opts(Kind::Landed))
                    .await
                    .is_err()
            );
            let mut up = opts(Kind::Sendback);
            up.class = Some(TaskClass::Complex);
            up.issue = Some(980);
            assert_eq!(
                verdict(&gh, s, None, "alpha", 7, HEAD, &up).await.unwrap(),
                VerdictOutcome::Would("would comment on alpha#7 and send sendback (class complex) for alpha-980 at 1f461fa7 to the author's seat".into())
            );
            up.kind = Kind::Approved;
            assert!(verdict(&gh, s, None, "alpha", 7, HEAD, &up).await.is_err());
        })
        .await;
        assert!(fx.api.calls().iter().all(|c| c.method == Method::Get));
    }

    #[tokio::test]
    async fn a_sensitive_head_branch_is_refused_without_echoing_it() {
        let fx = pull();
        let secret = format!("ghp_{}", "z".repeat(36));
        fx.api
            .set(|r| r.pulls.get_mut(&7).unwrap().branch = Some(secret));
        let outcome = fx
            .run(verdict(
                &fx.gh,
                &fx.s,
                None,
                "alpha",
                7,
                HEAD,
                &opts(Kind::Sendback),
            ))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            VerdictOutcome::Refused("PR head branch contains sensitive text".into())
        );
    }
}
