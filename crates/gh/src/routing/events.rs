//! Durable decisions, serialized under the routing lease before effects.
use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{ROUTING_PREFIX, TaskKey, routing::RoutingEvent};
use sha2::{Digest, Sha256};

use crate::{Result, Settings, lock::LandLock};

#[allow(clippy::too_many_arguments)]
pub(super) fn record<'a>(
    bus: &'a Bus,
    lease: &'a LandLock,
    settings: &'a Settings,
    item: &'a StreamNote,
    repo: &'a str,
    number: u64,
    rule: &'a str,
    action: &'a str,
    to: Option<&'a str>,
    reason: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        // Never put source text, branch names or error strings in the event.
        let repo = if hgl_ai_proto::build::check_repo(repo).is_ok()
            && !crate::precheck::sensitive(repo)
            && crate::precheck::redact(repo) == repo
        {
            hgl_ai_proto::repo_key(repo)
        } else {
            "unknown".to_string()
        };
        let token = hgl_ai_proto::routing::repo_token(&repo).expect("validated repository");
        let subject = format!("{ROUTING_PREFIX}.{token}.{number}");
        lease.confirm("routing").await?;
        let previous = bus.routing_last(item.seq).await?;
        let mut event = RoutingEvent {
            id: String::new(),
            at: hgl_ai_proto::utc_now_stamp(),
            task: TaskKey {
                repo,
                issue: number,
            },
            trigger: item.seq,
            rule: rule.into(),
            action: action.into(),
            to: to.map(str::to_owned),
            reason: reason.into(),
            candidates: Vec::new(),
            state: "applied".into(),
            by: settings.coord_seat.to_string(),
            supersedes: None,
        };
        if let Some(old) = previous {
            if old.rule == event.rule
                && old.action == event.action
                && old.to == event.to
                && old.reason == event.reason
                && old.state == event.state
                && old.task == event.task
            {
                return Ok(());
            }
            event.supersedes = Some(old.id);
        }
        let key = serde_json::to_vec(&(
            event.trigger,
            &event.task,
            &event.rule,
            &event.action,
            &event.to,
            &event.reason,
            &event.supersedes,
        ))
        .expect("event key encodes");
        event.id = format!("route-{:x}", Sha256::digest(key));
        let payload = serde_json::to_vec(&event).expect("event encodes");
        lease.confirm("routing").await?;
        bus.publish_routing(&subject, &payload, &event.id).await?;
        Ok(())
    })
}
