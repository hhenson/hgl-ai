//! Owner-authenticated, exact-head Codex review requests, serialized by a hub lease.
use std::time::Duration;

use crate::{
    Error, Result, Settings,
    bot::{self, BotView, Comment, Review},
    exec::{self, Gh},
    forge::{
        CommentOutcome, Forge as _, ForgeProvider, ForgeWrite as _, RoleCredential,
        github::GithubForge,
    },
    invalid,
    lock::{LandLock, holder},
};
use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Needed,
    Already,
    Recorded(String),
    Refused(String),
    Posted,
}

const INTENT_PREFIX: &str = "botreq.";

#[derive(Debug, Serialize, Deserialize)]
struct Intent {
    repo: String,
    pr: u64,
    head: String,
}

fn intent_key(repo: &str, pr: u64, head: &str) -> String {
    let digest = Sha256::digest(format!("{repo}\n{pr}\n{head}").as_bytes());
    format!("{INTENT_PREFIX}{}", hex::encode(&digest[..16]))
}

fn parse_intent(s: &Settings, key: &str, value: &str) -> Result<Intent> {
    let intent: Intent =
        serde_json::from_str(value).map_err(|_| invalid("invalid bot request intent"))?;
    validate(s, &intent.repo, intent.pr, &intent.head)
        .map_err(|_| invalid("invalid bot request intent fields"))?;
    if key != intent_key(&intent.repo, intent.pr, &intent.head) {
        return Err(invalid(
            "bot request intent key does not match its contents",
        ));
    }
    Ok(intent)
}

/// An owner-authored exact-head request marker.
pub fn requested(comments: &[Comment], owner: &str, head: &str) -> bool {
    let marker = format!("<!-- hgl-ai-bot-request:v1 {head} -->");
    comments
        .iter()
        .any(|c| c.author.eq_ignore_ascii_case(owner) && c.body.contains(&marker))
}

pub fn body(head: &str) -> String {
    format!("{}\n\n<!-- hgl-ai-bot-request:v1 {head} -->", bot::REQUEST)
}

fn fleet_repo<'a>(s: &'a Settings, repo: &str) -> Result<&'a str> {
    s.repos
        .iter()
        .find(|r| r.eq_ignore_ascii_case(repo))
        .map(String::as_str)
        .ok_or_else(|| invalid("repository is not in the fleet"))
}

/// Build an owner-authenticated GitHub adapter bound to `repo`'s resolved host and owner,
/// refusing non-GitHub forge profiles or host-mismatched/unbound explicit owner credentials
/// before any CLI call.
fn owner_forge<'a, G: Gh>(gh: &'a G, s: &Settings, repo: &str) -> Result<GithubForge<'a, G>> {
    let resolved = s.resolved_repo(repo);
    if resolved.provider != ForgeProvider::Github {
        return Err(Error::Unsupported("bot_request".into()));
    }
    let target_host = exec::host_for_resolved(&resolved)?;
    if gh.git_read_token().is_some() {
        match gh.token_host() {
            Some(bound) if bound.eq_ignore_ascii_case(target_host) => {}
            Some(bound) => {
                return Err(Error::Auth(format!(
                    "pinned owner GitHub credential for {bound} cannot be used for {target_host}"
                )));
            }
            None => {
                return Err(Error::Auth(format!(
                    "explicit owner GitHub credential must be bound to {target_host}"
                )));
            }
        }
    }
    // Bot requests intentionally use the owner's `gh` login rather than the coordinator role token.
    GithubForge::from_resolved(gh, resolved, RoleCredential::default())
}

async fn verify_owner_with_forge<G: Gh>(forge: &GithubForge<'_, G>) -> Result<()> {
    let login = forge.authenticated_login().await?;
    let expected = forge.resolved().owner.as_str();
    if login.is_empty() || !login.eq_ignore_ascii_case(expected) {
        return Err(invalid(format!(
            "authenticated GitHub login {login:?} is not configured owner {expected:?}"
        )));
    }
    Ok(())
}

/// Reject a fleet or other credential before any owner action or decision record, bound to
/// `repo`'s resolved host and owner login (or refuse unsupported profiles before acting).
pub async fn verify_owner<G: Gh>(gh: &G, s: &Settings, repo: &str) -> Result<()> {
    let repo = fleet_repo(s, repo)?;
    let forge = owner_forge(gh, s, repo)?;
    verify_owner_with_forge(&forge).await
}

fn validate<'a>(s: &'a Settings, repo: &str, pr: u64, head: &str) -> Result<&'a str> {
    hgl_ai_proto::check_head(head).map_err(|_| invalid("bot request needs a full commit SHA"))?;
    s.repos
        .iter()
        .find(|r| pr != 0 && r.eq_ignore_ascii_case(repo))
        .map(String::as_str)
        .ok_or_else(|| invalid("repository is not in the fleet or PR number is zero"))
}

/// Queue an exact-head request for the owner worker before routing or parking a Ready.
/// The same key is also the worker's recovery record if posting is interrupted.
pub(crate) async fn enqueue(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<()> {
    if s.review_bot.is_empty() {
        return Ok(());
    }
    let repo = validate(s, repo, pr, head)?;
    let intent = Intent {
        repo: repo.into(),
        pr,
        head: head.into(),
    };
    let value = serde_json::to_string(&intent).expect("bot request intent encodes");
    match bus.state_create(&intent_key(repo, pr, head), &value).await {
        Ok(_) | Err(hgl_ai_bus::BusError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

async fn still_open_with_forge<G: Gh>(
    forge: &GithubForge<'_, G>,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<bool> {
    let pull = forge.fetch_pr(repo, pr).await?;
    Ok(!pull.merged && pull.state == "open" && !pull.draft && pull.head == head)
}

fn refused(repo: &str, pr: u64) -> Request {
    Request::Refused(format!(
        "{repo}#{pr} is closed, merged, a draft, or its head moved"
    ))
}

async fn check_with_forge<G: Gh>(
    forge: &GithubForge<'_, G>,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Request> {
    let comments: Vec<Comment> = forge
        .issue_comments_raw(repo, pr)
        .await?
        .iter()
        .map(Comment::from_rest)
        .collect();
    let owner = forge.resolved().owner.as_str();
    let marker = format!("<!-- hgl-ai-bot-request:v1 {head} -->");
    if let Some(c) = comments
        .iter()
        .find(|c| c.author.eq_ignore_ascii_case(owner) && c.body.contains(&marker))
    {
        if c.created_at.is_empty() {
            return Err(invalid("owner request comment lacks created_at"));
        }
        return Ok(Request::Recorded(c.created_at.clone()));
    }
    let reviews: Vec<Review> = forge
        .pull_reviews_raw(repo, pr)
        .await?
        .iter()
        .map(Review::from_rest)
        .collect();
    let view = BotView::of(&s.review_bot, &comments, &reviews);
    if view.clean_on(head) || view.findings_on(head) || view.running_on(head) {
        return Ok(Request::Already);
    }
    if !still_open_with_forge(forge, repo, pr, head).await? {
        return Ok(refused(repo, pr));
    }
    Ok(Request::Needed)
}

pub async fn check<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Request> {
    if s.review_bot.is_empty() {
        return Ok(Request::Refused("review bot is disabled".into()));
    }
    let repo = validate(s, repo, pr, head)?;
    let forge = owner_forge(gh, s, repo)?;
    check_with_forge(&forge, s, repo, pr, head).await
}

/// Do not use GitHub while the coordinator's rate-limit hold is active.
async fn check_hold(bus: &Bus) -> Result<()> {
    if bus
        .state_get(crate::state::KEY_HOLD)
        .await?
        .is_some_and(|h| crate::table::hold_active(&h.value, chrono::Utc::now()))
    {
        return Err(crate::Error::Locked(
            "GitHub hold is active; bot requests deferred".into(),
        ));
    }
    Ok(())
}

/// The lease spans the check, post, and decision record. A failed post never logs an action.
pub async fn request<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Request> {
    if s.review_bot.is_empty() {
        return Ok(Request::Refused("review bot is disabled".into()));
    }
    let repo = validate(s, repo, pr, head)?;
    let forge = owner_forge(gh, s, repo)?;
    check_hold(bus).await?;
    verify_owner_with_forge(&forge).await?;
    let lock = LandLock::acquire_named(
        bus,
        &format!("lock.bot.{repo}.{pr}"),
        &holder(s, "bot request"),
        Duration::ZERO,
    )
    .await?;
    let result = async {
        check_hold(bus).await?;
        let state = check_with_forge(&forge, s, repo, pr, head).await?;
        let (created, outcome) = match state {
            Request::Recorded(created) => (created, Request::Already),
            Request::Needed => {
                lock.confirm("bot review request intent").await?;
                enqueue(bus, s, repo, pr, head).await?;
                check_hold(bus).await?;
                if !still_open_with_forge(&forge, repo, pr, head).await? {
                    lock.confirm("obsolete bot request intent removal").await?;
                    bus.state_del(&intent_key(repo, pr, head)).await?;
                    return Ok(refused(repo, pr));
                }
                check_hold(bus).await?;
                lock.confirm("bot review request").await?;
                let created = match forge
                    .post_comment_unless_declined(repo, pr, &body(head))
                    .await?
                {
                    CommentOutcome::Posted(posted) => posted.created_at.ok_or_else(|| {
                        invalid(
                            "request posted but response lacks created_at; retry to recover its decision record",
                        )
                    })?,
                    CommentOutcome::Declined => {
                        return Err(invalid("the forge declined the bot review request comment"));
                    }
                };
                (created, Request::Posted)
            }
            other => {
                lock.confirm("obsolete bot request intent removal").await?;
                bus.state_del(&intent_key(repo, pr, head)).await?;
                return Ok(other);
            }
        };
        lock.confirm("bot request decision record").await?;
        let line = format!(
            "{created} {}: bot review request for {repo}#{pr} at {head} (owner action)",
            s.controller
        );
        hgl_ai_owner::decision_once(bus, &line).await.map_err(|e| {
            invalid(format!(
                "request posted but decision log failed; retry to recover: {e}"
            ))
        })?;
        lock.confirm("bot request intent removal").await?;
        bus.state_del(&intent_key(repo, pr, head)).await?;
        Ok(outcome)
    }
    .await;
    lock.release().await;
    result
}

// Hub failures must reach the CLI so they retain the hub-unreachable exit code.
fn preserve_hub_error(result: Result<Request>) -> Result<Result<Request>> {
    match result {
        Err(crate::Error::Bus(e)) => Err(e.into()),
        other => Ok(other),
    }
}

/// One pass over the coordinator's persisted table. Each candidate uses the same
/// identity, lease and exact-head checks as the individual request command.
pub async fn pass<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    dry_run: bool,
) -> Result<Vec<(String, u64, String, Result<Request>)>> {
    if s.review_bot.is_empty() {
        return Ok(Vec::new());
    }
    use crate::{bot::BotState, state, table::Table};
    check_hold(bus).await?;
    let mut outcomes = Vec::new();
    let mut pending = std::collections::HashSet::new();
    for key in bus.state_keys(INTENT_PREFIX).await? {
        let Some(entry) = bus.state_get(&key).await? else {
            continue;
        };
        let intent = match parse_intent(s, &key, &entry.value) {
            Ok(intent) => intent,
            Err(e) => {
                // Identify corrupt records without emitting untrusted key or value text.
                let id = hex::encode(&Sha256::digest(key.as_bytes())[..16]);
                outcomes.push((format!("intent-{id}"), 0, String::new(), Err(e)));
                continue;
            }
        };
        pending.insert((intent.repo.clone(), intent.pr, intent.head.clone()));
        check_hold(bus).await?;
        let result = if dry_run {
            match verify_owner(gh, s, &intent.repo).await {
                Ok(()) => check(gh, s, &intent.repo, intent.pr, &intent.head).await,
                Err(e) => Err(e),
            }
        } else {
            request(gh, s, bus, &intent.repo, intent.pr, &intent.head).await
        };
        outcomes.push((
            intent.repo,
            intent.pr,
            intent.head,
            preserve_hub_error(result)?,
        ));
    }
    let Some(entry) = bus.state_get(state::KEY_PRS).await? else {
        return Ok(outcomes);
    };
    let table = Table::parse(&entry.value);
    let fresh = crate::table::parse_time(&table.read)
        .is_some_and(|read| chrono::Utc::now() - read <= crate::table::STALE_AFTER);
    if !fresh {
        return Ok(outcomes);
    }
    for row in table
        .rows
        .into_iter()
        .filter(|r| !r.draft && r.bot == BotState::None && s.repos.contains(&r.repo))
    {
        if pending.contains(&(row.repo.clone(), row.number, row.head.clone())) {
            continue;
        }
        check_hold(bus).await?;
        let result = if dry_run {
            match verify_owner(gh, s, &row.repo).await {
                Ok(()) => check(gh, s, &row.repo, row.number, &row.head).await,
                Err(e) => Err(e),
            }
        } else {
            request(gh, s, bus, &row.repo, row.number, &row.head).await
        };
        outcomes.push((row.repo, row.number, row.head, preserve_hub_error(result)?));
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::fake::FakeGh,
        testutil::{fixture, settings},
    };
    const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
    #[test]
    fn invalid_intent_error_does_not_expose_its_fields() {
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        let value = serde_json::json!({"repo":"alpha", "pr":7, "head":"secret\ntext"});
        let err = parse_intent(&s, "botreq.bad", &value.to_string()).unwrap_err();
        assert!(!err.to_string().contains("secret"));
    }
    fn setup(comments: &str, reviews: &str) -> (Settings, FakeGh) {
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.owner = "owner".into();
        s.review_bot = "chatgpt-codex-connector".into();
        let gh = FakeGh::default()
            .on("pulls/7/reviews", reviews)
            .on("pulls/7", &fixture("pr-open.json"))
            .on("issues/7/comments", comments);
        (s, gh)
    }
    #[test]
    fn hub_failure_is_not_reduced_to_an_item_error() {
        let e = hgl_ai_bus::BusError::Unreachable {
            url: "hub".into(),
            reason: "offline".into(),
        };
        assert!(matches!(
            preserve_hub_error(Err(e.into())),
            Err(crate::Error::Bus(_))
        ));
        assert!(matches!(
            preserve_hub_error(Err(invalid("github"))),
            Ok(Err(crate::Error::Invalid(_)))
        ));
    }

    #[tokio::test]
    async fn rejects_other_authentication() {
        let (s, _) = setup("[]", "[]");
        let gh = FakeGh::default().on("api user", r#"{"login":"fleet"}"#);
        assert!(verify_owner(&gh, &s, "alpha").await.is_err());
        assert_eq!(gh.calls().len(), 1);
        let gh = FakeGh::default().on("api user", r#"{"login":"Owner"}"#);
        verify_owner(&gh, &s, "alpha").await.unwrap();
    }
    #[tokio::test]
    async fn exact_owner_marker_only() {
        let comments = serde_json::json!([
            {"user":{"login":"stranger"}, "body":body(HEAD), "created_at":"2026-01-01T00:00:00Z"},
            {"user":{"login":"owner"}, "body":format!("Skipped @codex review on {HEAD}")}
        ])
        .to_string();
        let (s, gh) = setup(&comments, "[]");
        assert_eq!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Needed
        );
        let comments = serde_json::json!([{"user":{"login":"owner"}, "body":body(HEAD), "created_at":"2026-01-01T00:00:00Z"}]).to_string();
        let (s, gh) = setup(&comments, "[]");
        assert!(matches!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Recorded(_)
        ));
        assert!(matches!(
            check(
                &gh,
                &s,
                "alpha",
                7,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )
            .await
            .unwrap(),
            Request::Refused(_)
        ));
    }
    #[tokio::test]
    async fn stale_table_cannot_request_a_draft() {
        let (s, _) = setup("[]", "[]");
        let draft = fixture("pr-open.json").replace("\"draft\": false", "\"draft\": true");
        let gh = FakeGh::default()
            .on("issues/7/comments", "[]")
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", &draft);
        assert!(matches!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Refused(_)
        ));
    }

    #[tokio::test]
    async fn bot_review_and_running_stop_requests() {
        let receipt = serde_json::json!([{"user":{"login":"chatgpt-codex-connector[bot]"}, "body":"Didn't find any major issues. **Reviewed commit:** `1f461fa77b`"}]).to_string();
        let (s, gh) = setup(&receipt, "[]");
        assert_eq!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Already
        );
        let running = fixture("comments-running.json")
            .replace("9a8b7c6d5e4f30211203f4e5d6c7b8a9a0b1c2d3", HEAD);
        let (s, gh) = setup(&running, "[]");
        assert_eq!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Already
        );
        let reviews = serde_json::json!([{"user":{"login":"chatgpt-codex-connector[bot]"}, "commit_id":HEAD}]).to_string();
        let (s, gh) = setup("[]", &reviews);
        assert_eq!(
            check(&gh, &s, "alpha", 7, HEAD).await.unwrap(),
            Request::Already
        );
    }
}
