//! The `release` service: the kit's `health`, `up` and `override` with `skip` and
//! `unskip`, and with the unit's own ways; `req.release.run`; and the events that start a run or
//! move one on, or start the sync and the intake. An event of a landing or a review is kept, and one of a
//! build, a test run or an issue makes the runs be looked at. The runs themselves are
//! [`Preparer`]'s, the sync is [`Syncer`]'s and what comes in from GitHub is [`Intake`]'s, and all
//! go on beside the messages.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use hgl_ai_kit::{
    Ctx, Handled, Hub, HubError, Message, Reply, Running, Service, Time, Unit,
    clock::parse_stamp,
    hub::{self, Revision},
    way::{Changed, Check, Override, WayOutcome},
};

use crate::{
    ask::is_unit,
    installed::Installed,
    intake::Intake,
    list::{self, List},
    prepare::{Act, Asked, Preparer, Started, Waiver, Word},
    proof,
    redact::line,
    reviews::Renew,
    schema,
    sync::Syncer,
    way,
};

/// The tick that prepares what is due.
const TICK: &str = "release-prepare";
/// The tick that syncs GitHub with the forge, and takes in what the public opened there.
const SYNC_TICK: &str = "github-sync";

struct Release {
    preparer: Arc<Preparer>,
    syncer: Arc<Syncer>,
    intake: Arc<Intake>,
    installed: Installed,
    drives: [tokio::task::JoinHandle<()>; 3],
}

impl Drop for Release {
    fn drop(&mut self) {
        self.drives.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

/// The list that this program has, for its command. The service's own check also compares it
/// ([`Installed`]).
pub fn check(list: &Result<List>) -> Check {
    match list {
        Ok(list) => Check::ok("list", list::count(list)),
        Err(e) => Check::fail(
            "list",
            format!("{e:#}"),
            "install a version of the unit whose list can be read",
        ),
    }
}

/// What could not be started is tried again while the message counts. After that it is in
/// `health`, and the next tick tries it.
fn tried(failed: Vec<String>, now: Time, until: Option<Time>) -> Handled {
    match failed.is_empty() || until.is_none_or(|until| now >= until) {
        true => Handled::Done,
        false => Handled::Stuck(failed.join("; ")),
    }
}

/// What could not be written is written when the message comes again. A document that cannot
/// be read is not mended by that, and would hold every later message: it is passed by, as the
/// runs do, and `status` names a run that cannot be read.
fn kept(done: Result<()>, id: &str) -> Handled {
    match done {
        Ok(()) => Handled::Done,
        Err(e) if e.is::<HubError>() => Handled::Stuck(line(&format!("{e:#}"))),
        Err(e) => {
            tracing::warn!(%id, why = %line(&format!("{e:#}")), "an event is passed by");
            Handled::Done
        }
    }
}

#[async_trait]
impl Unit for Release {
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        let mut checks = vec![self.installed.check(&self.preparer.list)];
        checks.extend(self.preparer.checks());
        checks.extend(self.syncer.checks());
        checks.extend(self.intake.checks());
        checks
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let env = &msg.env;
        let refused = |why: &str| Handled::Refused(format!("{}: {why}", env.kind));
        let contract = format!("{}.v{}", env.kind, env.v);
        if !schema::accepts(&contract, &msg.body) {
            return refused("the body does not match its contract");
        }
        // The hub proves the sender, and each of these is one unit's statement. A receipt is
        // a bridge's, and is checked as it is kept.
        let unit = env.kind.split('.').nth(1).unwrap_or_default();
        if unit != "roles" && !is_unit(&env.sender, unit) {
            return refused("another unit sent it");
        }
        let now = ctx.hub.clock().now();
        let repo = env.about.as_ref().and_then(|about| about.repo.as_deref());
        match env.kind.as_str() {
            "evt.scheduler.tick" => {
                let until = msg.body["not_after"].as_str().and_then(parse_stamp);
                if until.is_none_or(|until| now > until) {
                    return Handled::Done;
                }
                match msg.body["schedule"].as_str() {
                    Some(TICK) => {
                        let failed = self.preparer.start_due(&env.id).await;
                        self.preparer.wake();
                        tried(failed, now, until)
                    }
                    // Done beside the messages. A stop of the service before its end loses
                    // nothing: the next start does both.
                    Some(SYNC_TICK) => {
                        self.syncer.ask_all();
                        self.intake.ask_all();
                        Handled::Done
                    }
                    _ => Handled::Done,
                }
            }
            "evt.lander.landed" => {
                let head = env.about.as_ref().and_then(|about| about.head.as_deref());
                if head.is_some_and(|head| head.bytes().all(|b| b == b'0')) {
                    return refused("the head is no commit");
                }
                if repo.is_none() {
                    return refused("it names no repository");
                }
                kept(self.preparer.landed(msg).await, &env.id)
            }
            "evt.roles.receipt" => kept(self.preparer.receipt(msg).await, &env.id),
            "evt.coordinator.decision" => kept(self.preparer.decided(msg).await, &env.id),
            "evt.forge.issue" => match repo {
                Some(repo) => kept(self.preparer.issue(repo, msg).await, &env.id),
                None => refused("it names no repository"),
            },
            "evt.owner.answer" => kept(self.preparer.answer(msg).await, &env.id),
            // The records say what came of it.
            "evt.tester.verdict" | "evt.tester.not_run" if proof::is_release(&msg.body) => {
                kept(self.preparer.tested(msg).await, &env.id)
            }
            "evt.tester.verdict" | "evt.tester.not_run" => Handled::Done,
            "evt.builder.built" | "evt.builder.not_run" => {
                if proof::is_release(&msg.body) {
                    self.preparer.wake();
                }
                Handled::Done
            }
            "evt.release.published" => {
                // The contract takes one without its repository: nothing can follow it.
                let Some(repo) = repo else {
                    tracing::warn!(id = %env.id, "a release names no repository");
                    return Handled::Done;
                };
                let until = env.time + self.preparer.figures().retry_for;
                let failed = self.preparer.start_after(repo, &env.id, env.time).await;
                self.preparer.wake();
                tried(failed, now, Some(until))
            }
            _ => refused("it is not read here"),
        }
    }

    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind != "req.release.run"
            || msg.env.v != 1
            || !schema::accepts("req.release.run.v1", &msg.body)
        {
            return Reply::refused(format!("{} does not match a contract here", msg.env.kind));
        }
        let word = |key: &str| msg.body[key].as_str();
        let repo = word("repo").unwrap_or_default();
        let act = match (word("action"), word("version")) {
            (Some("again"), _) => Some(Act::Again),
            (Some("withdraw"), _) => Some(Act::Withdraw),
            (Some("abandon"), Some(version)) => Some(Act::Abandon(version)),
            _ => None,
        };
        if let Some(act) = act {
            let asked = Asked {
                id: &msg.env.id,
                repo,
                run: word("run"),
                version: word("version"),
                reason: word("reason"),
                act,
            };
            return match self.preparer.act(&asked).await {
                Ok(Started::Yes) => Reply::accepted(),
                Ok(Started::No(why)) => Reply::refused(line(&why)),
                Err(e) => Reply::refused(format!(
                    "{}. Ask again, unless `hgl-ai release status` shows that it is done.",
                    line(&format!("{e:#}"))
                )),
            };
        }
        match word("action") {
            Some("prepare") => {
                let started = self.preparer.start(repo, &msg.env.id, word("version"));
                match started.await {
                    Ok(Started::Yes) => Reply::accepted(),
                    Ok(Started::No(why)) => Reply::refused(line(&why)),
                    Err(e) => {
                        let why = line(&format!("{e:#}"));
                        Reply::refused(format!(
                            "{why}. Ask again, unless `hgl-ai release status` shows the run."
                        ))
                    }
                }
            }
            // Both ways, each where its settings name the repository.
            Some("sync") => match (self.syncer.ask(repo), self.intake.ask(repo)) {
                (Err(why), false) => Reply::refused(line(&why)),
                _ => Reply::accepted(),
            },
            _ => Reply::refused("the action is not known here"),
        }
    }

    async fn way_or_later(&self, _ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        let refused = |why: &str| Some(WayOutcome::Refused(line(why)));
        if !way::serves(&ov.way, req.env.v) || !way::accepts(&req.body) {
            return refused("the override does not match its contract");
        }
        let item = &req.body["item"];
        let word = |key: &str| item[key].as_str().unwrap_or_default();
        // A refusal would be the last word on it, and it may have been done.
        let later = |e: anyhow::Error| {
            tracing::warn!(id = %req.env.id, why = %line(&format!("{e:#}")), "tried again");
            None
        };
        let waiver = match ov.way.as_str() {
            way::PUBLISH => Some(Waiver::Publish(word("head"))),
            way::SETTLE => Some(Waiver::Settle {
                step: word("step"),
                run: item["id"].as_str(),
            }),
            _ => None,
        };
        if let Some(waiver) = waiver {
            return match self.preparer.waive(&req.env.id, word("repo"), waiver).await {
                Ok(Ok(changed)) => Some(WayOutcome::Done(changed)),
                Ok(Err(why)) => refused(&why),
                Err(e) => later(e),
            };
        }
        if ov.way == way::RENEW {
            let asked = Renew {
                id: &req.env.id,
                repo: word("repo"),
                row: word("row"),
                at: Revision(item["at"].as_u64().unwrap_or_default()),
            };
            return match self.preparer.renew(&asked).await {
                Ok(Ok(done)) => {
                    let of = |issue| format!("the review that {}#{issue} asked for", asked.repo);
                    Some(WayOutcome::Done(Changed {
                        set_aside: done.issues.iter().map(of).collect(),
                        revision: Some(done.revision.0),
                        ..Changed::default()
                    }))
                }
                Ok(Err(why)) => refused(&why),
                Err(e) => later(e),
            };
        }
        let said = Word {
            id: &req.env.id,
            seq: req.place.seq,
            repo: word("repo"),
            commit: word("head"),
            tag: word("tag"),
        };
        match self.preparer.base(&said).await {
            Ok(Ok(())) => Some(WayOutcome::Done(Changed::default())),
            Ok(Err(why)) => refused(&why),
            Err(e) => later(e),
        }
    }
}

/// Start the service. Its open runs go on at once, and so do the sync and the intake.
pub async fn start(
    hub: Arc<dyn Hub>,
    preparer: Preparer,
    syncer: Syncer,
    intake: Intake,
    installed: Installed,
) -> hub::Result<Running> {
    let (syncer, intake) = (Arc::new(syncer), Arc::new(intake));
    let preparer = Arc::new(preparer.beside(syncer.clone()));
    let drives = [
        tokio::spawn(preparer.clone().drive()),
        tokio::spawn(syncer.clone().drive()),
        tokio::spawn(intake.clone().drive()),
    ];
    let unit = Release {
        preparer,
        syncer,
        intake,
        installed,
        drives,
    };
    Service::new("release", env!("CARGO_PKG_VERSION"), hub)
        .consume(&[
            "evt.scheduler.tick",
            "evt.lander.landed",
            "evt.release.published",
            "evt.roles.receipt",
            "evt.coordinator.decision",
            "evt.forge.issue",
            "evt.owner.answer",
            "evt.builder.built",
            "evt.builder.not_run",
            "evt.tester.verdict",
            "evt.tester.not_run",
        ])
        .ways(&[way::BASE, way::RENEW, way::PUBLISH, way::SETTLE])
        .override_versions(&way::READS)
        .start(unit)
        .await
}
