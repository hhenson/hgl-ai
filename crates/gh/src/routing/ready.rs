//! Routine Ready policy and the read-only verification shared by preview and delivery.

use std::sync::LazyLock;

use super::*;
use crate::{bot::BotState, gate, table::Checks, tier};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Route {
    pub(super) mode: ReadyRouting,
    authors: Vec<Family>,
    previous: Vec<String>,
    branch: String,
    task: u64,
    bot_pending: bool,
}

pub(super) fn declared_family(body: &str) -> Option<Family> {
    static DECLARATION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?im)(?:^[ \t]*(?:[-*][ \t]*)?family(?:/model)?[ \t]*[:=][ \t]*|^\[[^\]\r\n]+\][^\r\n]*?\()(claude|gpt|gemini|codex)(?:[ \t]*[,()]|[ \t]*$)",
        )
        .unwrap()
    });
    let family = DECLARATION
        .captures(body)?
        .get(1)?
        .as_str()
        .to_ascii_lowercase();
    if family == "codex" {
        return Some(Family::Gpt);
    }
    family.parse().ok()
}

fn requested_seat(body: &str) -> Option<Seat> {
    let mut requests = body
        .lines()
        .filter_map(|line| Seat::new(line.trim().strip_prefix("Review seat: ")?.trim()).ok());
    let first = requests.next()?;
    requests.next().is_none().then_some(first)
}

fn explicit_only(seat: &Seat, model: &str) -> bool {
    matches!(seat.as_str(), "r5" | "r6")
        || model
            .to_ascii_lowercase()
            .split(['-', ' ', '_'])
            .any(|word| word == "carbon")
}

impl Facts<'_> {
    pub(super) fn plan_ready(
        &self,
        pull: &Pull<'_>,
        pool: &ReviewPool,
        authors: &[Family],
        past: &PullHistory,
        n: &Note,
    ) -> Action {
        let pr = pull.number();
        let reject = |reason| {
            if pool.ready_routing == ReadyRouting::DryRun {
                tracing::info!(
                    repo = pull.pr.row.repo,
                    pr,
                    head = pull.pr.row.head,
                    reason,
                    "Ready routing dry run: would forward to controller"
                );
            }
            self.forward()
        };
        if past.escalated || past.rounds.len() >= 2 {
            return reject("controller review round");
        }
        let depth = |seat: &Seat| self.history.queued_elsewhere(seat, &pull.pr.row.repo, pr);
        let requested = requested_seat(&n.body);
        let eligible = |seat: &Seat| {
            pool.seats.contains(seat)
                && !pool.paused.contains(seat)
                && depth(seat) < 2
                && self.eligible(pull, seat, authors)
                && self
                    .hosts
                    .iter()
                    .flat_map(|h| &h.seats)
                    .filter(|s| &s.seat == seat)
                    .all(|s| {
                        !s.unavailable
                            && (!explicit_only(seat, &s.model) || requested.as_ref() == Some(seat))
                    })
        };
        let retargets = past.outstanding.clone();
        let original = past
            .original
            .as_ref()
            .or_else(|| retargets.as_ref().map(|(seat, _)| seat));
        let to = match original.or(requested.as_ref()) {
            Some(seat) => eligible(seat).then_some(seat),
            None => pool
                .seats
                .iter()
                .filter(|seat| eligible(seat))
                .min_by_key(|seat| (depth(seat), *seat)),
        };
        let Some(to) = to else {
            return reject("no eligible reviewer");
        };
        if pull.pr.row.checks == Checks::None {
            return if pool.ready_routing == ReadyRouting::DryRun {
                reject("CI has not started")
            } else {
                Action::AwaitCi { pr }
            };
        }
        Action::Review {
            pr,
            to: to.clone(),
            earlier: past.earlier.get(to).and_then(|e| e.focused_head.clone()),
            url: String::new(),
            retargets,
            ready: Some(Route {
                mode: pool.ready_routing,
                authors: authors.to_vec(),
                previous: past.rounds.clone(),
                branch: pull.pr.branch.clone(),
                task: pull.issue,
                bot_pending: pull.pr.row.bot == BotState::None,
            }),
        }
    }
}

pub(super) struct Verified<'a> {
    route: &'a Route,
    pr: u64,
    main: String,
    ready: String,
    tier: u8,
    changed: usize,
    paths: Vec<String>,
    full: String,
}

pub(super) async fn unheld(bus: &Bus) -> Result<()> {
    if let Some(until) = crate::intent::hold_now(bus).await? {
        return Err(Error::Held {
            until,
            before: "routing Ready".into(),
        });
    }
    Ok(())
}

pub(super) async fn verify<'a>(
    gh: &impl Gh,
    s: &Settings,
    item: &StreamNote,
    action: &Action,
    route: &'a Route,
) -> Result<Option<Verified<'a>>> {
    let Action::Review { pr, to, .. } = action else {
        unreachable!()
    };
    let n = &item.note;
    let repo = n.repo.as_deref().expect("Ready repo");
    let head = n.head.as_deref().expect("Ready head");
    let reject = |reason| {
        if route.mode == ReadyRouting::DryRun {
            tracing::info!(
                repo,
                pr,
                head,
                reason,
                "Ready routing dry run: would forward to controller"
            );
        }
        Ok(None)
    };
    let full = s.full(repo);
    let Some(ready) = read_ready(gh, s, item, &full, *pr, Some(to)).await? else {
        return reject("no matching authenticated Ready");
    };
    let main = gate::main_head(gh, s, repo)
        .await
        .map_err(crate::redacted_gh_error("could not verify routing main"))?;
    let task = TaskKey {
        repo: repo.into(),
        issue: route.task,
    };
    let Some((tier, risk_high, changed, paths)) =
        tier::routing_scope(gh, s, &task, *pr, head, &main)
            .await
            .map_err(crate::redacted_gh_error(
                "could not verify routing tier and diff",
            ))?
    else {
        return reject("PR head moved");
    };
    if tier == 3 && risk_high {
        return reject("tier 3 with risk-high");
    }
    let verified = Verified {
        route,
        pr: *pr,
        main,
        ready,
        tier,
        changed,
        paths,
        full,
    };
    if !verified.still_current(gh, s, item).await? {
        return reject("Ready, head or main changed");
    }
    Ok(Some(verified))
}

async fn read_ready(
    gh: &impl Gh,
    s: &Settings,
    item: &StreamNote,
    full: &str,
    pr: u64,
    to: Option<&Seat>,
) -> Result<Option<String>> {
    let comments =
        checks::Comments::read(gh, &format!("repos/{full}/issues/{pr}/comments")).await?;
    Ok(comments
        .routing_ready(s, &item.note, item.seq)
        .and_then(|(id, c)| {
            if let Some(family) = declared_family(&item.note.body)
                && declared_family(&c.body) != Some(family)
            {
                return None;
            }
            if to.is_some_and(|seat| {
                requested_seat(&item.note.body).as_ref() == Some(seat)
                    && requested_seat(&c.body).as_ref() != Some(seat)
            }) {
                return None;
            }
            Some(ready_digest(id, &c.body))
        }))
}

impl Verified<'_> {
    pub(super) async fn still_current(
        &self,
        gh: &impl Gh,
        s: &Settings,
        item: &StreamNote,
    ) -> Result<bool> {
        let repo = item.note.repo.as_deref().expect("Ready repo");
        let head = item.note.head.as_deref().expect("Ready head");
        if read_ready(gh, s, item, &self.full, self.pr, None)
            .await?
            .as_deref()
            != Some(&self.ready)
            || gate::main_head(gh, s, repo)
                .await
                .map_err(crate::redacted_gh_error("could not recheck routing main"))?
                != self.main
        {
            return Ok(false);
        }
        let raw = exec::get(gh, &format!("repos/{}/pulls/{}", self.full, self.pr))
            .await
            .map_err(crate::redacted_gh_error("could not recheck routing PR"))?;
        Ok(gate::Pr::from_rest(&raw).is_ok_and(|p| {
            p.number == self.pr
                && p.head == head
                && p.state == "open"
                && !p.merged
                && !p.draft
                && p.base == "main"
                && p.branch == self.route.branch
                && p.head_is_on(&self.full)
                && p.review_tier.is_none_or(|tier| tier <= self.tier)
        }) && raw["labels"].as_array().is_some_and(|labels| {
            labels.iter().all(|label| {
                label["name"]
                    .as_str()
                    .is_some_and(|name| !name.eq_ignore_ascii_case("risk-high"))
            })
        }))
    }

    pub(super) fn review_note(&self, action: &Action, n: &Note) -> Note {
        use std::fmt::Write as _;
        let head = n.head.as_deref().expect("Ready head");
        let url = format!("https://github.com/{}/pull/{}", self.full, self.pr);
        let mut note = super::review_note(action, n, &url);
        let families: Vec<_> = self.route.authors.iter().map(ToString::to_string).collect();
        let history = if self.route.previous.is_empty() {
            "none".into()
        } else {
            self.route.previous.join(", ")
        };
        let _ = write!(
            note.body,
            "\n\nHead {head} on main {}. Author families {}. Tier {}. Round {}.\nPrevious rounds: {history}.\nDiff scope: {} changed files",
            self.main,
            families.join(", "),
            self.tier,
            self.route.previous.len() + 1,
            self.changed,
        );
        if !self.paths.is_empty() {
            let _ = write!(note.body, " ({})", self.paths.join(", "));
        }
        note.body.push_str(".\n");
        if self.route.bot_pending {
            note.body
                .push_str("Bot request queued for the owner-authenticated worker.\n");
        }
        note
    }
}

pub(super) async fn queue_bot(
    bus: &Bus,
    lease: &LandLock,
    s: &Settings,
    item: &StreamNote,
    verified: &Verified<'_>,
) -> Result<()> {
    unheld(bus).await?;
    if verified.route.bot_pending {
        lease.confirm("queuing bot review").await?;
        crate::bot_request::enqueue(
            s,
            bus,
            item.note.repo.as_deref().expect("Ready repo"),
            verified.pr,
            item.note.head.as_deref().expect("Ready head"),
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn receipt_current(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    note: &Note,
    pr: u64,
) -> Result<bool> {
    let Some(receipt) = state::routed_receipt(note) else {
        return Ok(false);
    };
    unheld(bus).await?;
    let scrub = |e| crate::redacted_gh_error("could not recheck routed receipt")(e);
    if gate::main_head(gh, s, &receipt.repo).await.map_err(scrub)? != receipt.main {
        return Ok(false);
    }
    let current = gate::fetch_pr(gh, s, &receipt.repo, pr)
        .await
        .map_err(scrub)?;
    Ok(current.head == receipt.head
        && current.state == "open"
        && !current.merged
        && !current.draft
        && current.base == "main"
        && current.head_is_on(&s.full(&receipt.repo)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::fake::FakeGh,
        testutil::{settings, tiered_pr},
    };
    use serde_json::{Value, json};

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn example() -> (StreamNote, Action, Route) {
        let reviewer = Seat::new("r1").unwrap();
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("coord").unwrap(),
            Kind::Ready,
            format!("[codex] (w1) Ready: hgl-ai#7 at {HEAD}"),
        );
        n.head = Some(HEAD.into());
        n.repo = Some("hgl-ai".into());
        n.issue = 7;
        let action = Action::Review {
            pr: 7,
            to: reviewer,
            earlier: None,
            url: String::new(),
            retargets: None,
            ready: None,
        };
        let route = Route {
            mode: ReadyRouting::Automatic,
            authors: vec![Family::Gpt],
            previous: Vec::new(),
            branch: "codex/980-format-patterns".into(),
            task: 7,
            bot_pending: true,
        };
        (StreamNote { seq: 42, note: n }, action, route)
    }

    fn comments(author: &str, body: &str) -> String {
        json!([{"id": 8, "user": {"login": author}, "created_at": "2026-01-01T00:00:00Z",
            "body": body}])
        .to_string()
    }

    fn script(gh: FakeGh, s: &Settings, item: &StreamNote) -> FakeGh {
        gh
            .on("issues/7/comments?", &comments("octo", &item.note.body))
            .on("git/ref/heads/main", &json!({"object":{"sha":MAIN}}).to_string())
            .on("closingIssuesReferences",
                r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[]}}}}}"#)
            .on("issues/7/events?", "[]")
            .on("issues/7", &json!({"number":7, "labels":[], "pull_request":{},
                "repository_url":format!("https://api.github.com/repos/{}", s.full("hgl-ai"))}).to_string())
    }

    fn compare(files: &[&str]) -> String {
        let files: Vec<_> = files
            .iter()
            .map(|name| {
                json!({"filename":name, "status":"modified",
            "additions":1, "deletions":1})
            })
            .collect();
        json!({"files":files}).to_string()
    }

    #[tokio::test]
    async fn routing_refuses_a_push_during_verification() {
        let s = settings();
        let (item, action, route) = example();
        let pr = tiered_pr(&s, HEAD, MAIN, &["tier-2"]).to_string();
        let moved = tiered_pr(&s, MOVED, MAIN, &["tier-2"]).to_string();
        let gh = script(FakeGh::default(), &s, &item)
            .once("pulls/7", &pr)
            .once("pulls/7", &pr)
            .on("pulls/7", &moved)
            .on("compare/", &compare(&["src/lib.rs"]));
        assert!(
            verify(&gh, &s, &item, &action, &route)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn routing_refuses_main_moving_during_verification() {
        let s = settings();
        let (item, action, route) = example();
        let pr = tiered_pr(&s, HEAD, MAIN, &["tier-2"]).to_string();

        let gh = FakeGh::default()
            .once(
                "git/ref/heads/main",
                &json!({"object":{"sha":MAIN}}).to_string(),
            )
            .on(
                "git/ref/heads/main",
                &json!({"object":{"sha":MOVED}}).to_string(),
            );
        let gh = script(gh, &s, &item)
            .on("pulls/7", &pr)
            .on("compare/", &compare(&["src/lib.rs"]));
        assert!(
            verify(&gh, &s, &item, &action, &route)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn routing_refuses_a_foreign_ready_or_wrong_seat_signature() {
        let s = settings();
        let (item, action, route) = example();
        let wrong_seat = item.note.body.replace("(w1)", "(w2)");
        for (author, body) in [
            ("stranger", item.note.body.as_str()),
            ("octo", wrong_seat.as_str()),
        ] {
            let gh = FakeGh::default().on("issues/7/comments?", &comments(author, body));
            assert!(
                verify(&gh, &s, &item, &action, &route)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(gh.calls().len(), 1);
        }
    }

    #[tokio::test]
    async fn routing_escalates_risk_high_and_only_copies_safe_diff_paths() {
        let s = settings();
        let (item, action, route) = example();
        let risk = tiered_pr(&s, HEAD, MAIN, &["risk-high"]);
        let safe = "src/lib.rs";
        let unsafe_path = "src/do-not-copy\n@fleet";
        let comparable = compare(&[safe, unsafe_path]);
        for (mut pr, routes) in [
            (risk, false),
            (tiered_pr(&s, HEAD, MAIN, &["tier-3"]), true),
        ] {
            pr["changed_files"] = Value::from(2);
            pr["title"] = "do-not-copy".into();
            let gh = script(FakeGh::default(), &s, &item)
                .on("pulls/7", &pr.to_string())
                .on("compare/", &comparable);
            let result = verify(&gh, &s, &item, &action, &route).await.unwrap();
            assert_eq!(result.is_some(), routes);
            if let Some(verified) = result {
                let review = verified.review_note(&action, &item.note);
                assert_eq!(review.head.as_deref(), Some(HEAD));
                assert!(review.body.contains("Tier 3. Round 1."));
                assert!(review.body.contains("2 changed files (src/lib.rs)"));
                assert!(!review.body.contains("do-not-copy"));
                assert!(!review.body.contains("@fleet"));
            }
        }
    }
}
