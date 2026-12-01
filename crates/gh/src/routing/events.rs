//! Durable decisions, serialized under the routing lease before effects.
use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{ROUTING_PREFIX, TaskKey, routing::RoutingEvent};
use sha2::{Digest, Sha256};

use crate::{Result, Settings, lock::LandLock};

fn safe_repo(repo: &str) -> String {
    if hgl_ai_proto::build::check_repo(repo).is_ok()
        && !crate::precheck::sensitive(repo)
        && crate::precheck::redact(repo) == repo
    {
        hgl_ai_proto::repo_key(repo)
    } else {
        "unknown".into()
    }
}

async fn publish(bus: &Bus, lease: &LandLock, event: &RoutingEvent) -> Result<()> {
    let token = hgl_ai_proto::routing::repo_token(&event.task.repo).expect("validated repository");
    let subject = format!("{ROUTING_PREFIX}.{token}.{}", event.task.issue);
    let payload = serde_json::to_vec(event).expect("event encodes");
    lease.confirm("routing").await?;
    bus.publish_routing(&subject, &payload, &event.id).await?;
    Ok(())
}

/// A train poll has no source note. Its decision ID binds the PR and both
/// commits, and the landing lease serializes lookup and publication.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_train(
    bus: &Bus,
    lease: &LandLock,
    settings: &Settings,
    repo: &str,
    pr: u64,
    id: &str,
    to: &str,
    stalled: bool,
) -> Result<()> {
    let id = format!("route-{id}");
    if bus.routing_find(&id).await?.is_some() {
        return Ok(());
    }
    let (rule, action, reason) = if stalled {
        (
            "train-merge-only-stalled",
            "alert",
            "merge request has waited 30 minutes",
        )
    } else {
        (
            "train-merge-conflict",
            "sendback",
            "next car conflicts with proposed main",
        )
    };
    publish(
        bus,
        lease,
        &RoutingEvent {
            id,
            at: hgl_ai_proto::utc_now_stamp(),
            task: TaskKey {
                repo: safe_repo(repo),
                issue: pr,
            },
            trigger: 0,
            rule: rule.into(),
            action: action.into(),
            to: Some(to.into()),
            reason: reason.into(),
            candidates: Vec::new(),
            state: "applied".into(),
            by: settings.coord_seat.to_string(),
            supersedes: None,
        },
    )
    .await
}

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
        let repo = safe_repo(repo);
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
        publish(bus, lease, &event).await
    })
}
