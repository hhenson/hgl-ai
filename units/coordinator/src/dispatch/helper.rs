//! An ask for a debugger or a test writer whose role the mix lacks (#4333). No
//! later event serves it, so the asker is told at once by `note.report.v3`,
//! which ends its wait and starts its turn. No limit is waited for.
//!
//! The IDs come from the ask's place. The decision goes out first and keeps the
//! reason, so a cut refusal is finished with the same words, also under other
//! rules.
use super::routing::published;
use super::*;
use crate::events::HelperAsk;
use hgl_ai_kit::{About, Draft};
use serde_json::json;

const RULE: &str = "helper-not-in-mix";

impl Handling<'_> {
    /// Refuse the ask if the mix lacks its role. Nothing routes any other yet.
    pub(super) async fn helper_asked(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        ask: &HelperAsk,
    ) -> Result<()> {
        let task = &ask.task;
        let (role, title, action) = if ask.tests {
            ("test", "test writer", "write-tests")
        } else {
            ("debug", "debugger", "debug")
        };
        let id = format!("helper-{trigger}-{}", crate::review::scope(task));
        let about = About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..About::default()
        };
        let reason = match hub.fetch(&id).await? {
            Some(decision) => {
                ensure!(
                    decision.env.sender == hub.identity() && decision.body["rule"] == RULE,
                    "helper decision id already used"
                );
                let reason = decision.body["reason"].as_str();
                reason.context("missing reason")?.to_owned()
            }
            None => {
                // Another system starts the work of a repository that is followed.
                if self.landing.followed(&task.repo) {
                    return Ok(());
                }
                let class = Box::pin(Row::newest(hub, task)).await?.work.class;
                let rules = rules(hub).await?;
                let Some(why) = rules.not_in_mix(&task.worker(role), class) else {
                    return Ok(());
                };
                let reason = why.to_string();
                // Nothing is issued for the task itself, so it is not acted on.
                let body = json!({"trigger":trigger,"rule":RULE,"action":action,"to":null,
                    "reason":reason,"candidates":[],"state":"not-acted"});
                let decision = Draft::new("evt.coordinator.decision", body)
                    .v(2)
                    .id(id.as_str())
                    .about(about.clone());
                hub.publish(decision).await?;
                reason
            }
        };
        let mut body = json!({"of":if ask.tests {"tests"} else {"debug"},"ask":ask.id,
            "text":format!("[coord] No {title} starts for {}#{}: {reason}. Go on without one.",
                task.repo, task.issue)});
        let (field, work) = &ask.work;
        body[*field] = json!(work);
        let note = Draft::new("note.report", body)
            .v(3)
            .id(format!("note-{id}"))
            .about(About {
                ask: Some(ask.id.clone()),
                ..about
            });
        if published(hub, &note, Some(&ask.asker)).await?.is_none() {
            self.notes.send(hub, &ask.asker, note).await?;
        }
        Ok(())
    }
}
