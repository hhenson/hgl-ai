pub mod command;
pub mod dispatch_hold;
mod edit;
mod fleet;
mod flow;
mod glob;
pub mod health;
mod hold;
mod landing_check;
mod operating;
mod redact;
mod review_policy;
mod ruling;
pub mod runbook;
mod schedule;
pub mod schema;
pub mod screen;
mod standing;
mod store;
mod turn_programs;
pub mod usage_dispatch;
mod validate;
mod view;
mod waiver;
mod ways;

use hgl_ai_kit::{
    Ctx, Handled, Hub, Message, Reply, Running, Service, Unit, hub, settings::parse_duration,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const RULES: &str = "doc.rules.rules";
const ATTEMPTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Seat(String);
impl Seat {
    fn new(s: impl Into<String>) -> Result<Self, String> {
        s.into().try_into()
    }
    fn as_str(&self) -> &str {
        &self.0
    }
    fn is_reserved(&self) -> bool {
        matches!(
            self.as_str(),
            "all" | "owner" | "console" | "screen" | "precheck"
        )
    }
}
impl TryFrom<String> for Seat {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        if hub::is_seat(&s) {
            Ok(Self(s))
        } else {
            Err("invalid seat".into())
        }
    }
}
impl std::str::FromStr for Seat {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Self::new(s)
    }
}
fn check_repo(s: &str) -> Result<(), &'static str> {
    hub::is_repo(s).then_some(()).ok_or("invalid repository")
}
fn builder_inbox(label: &str) -> Result<Seat, String> {
    Seat::new(format!("builder-{label}"))
}

const ERROR_BYTES: usize = 256;

fn refusal_reply(err: &anyhow::Error) -> Reply {
    let mut reply = Reply::refused(redact::single_line(&err.to_string(), ERROR_BYTES));
    if err.is::<edit::NeedsTap>() {
        reply.value = Some(serde_json::json!({"needs":"tap"}));
    }
    reply
}

fn stuck(err: &anyhow::Error) -> Handled {
    Handled::Stuck(redact::single_line(
        &format!("rules change incomplete: {err:#}"),
        ERROR_BYTES,
    ))
}

pub struct Rules;
#[async_trait::async_trait]
impl Unit for Rules {
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        if m.env.kind != "req.rules.set" || m.env.v != 1 {
            return Reply::refused("invalid req.rules.set.v1");
        }
        if !schema::accepts("req.rules.set.v1", &m.body) {
            if let Err(err) = edit::check_pair_length(&m.body) {
                return refusal_reply(&err);
            }
            return Reply::refused("invalid req.rules.set.v1");
        }
        match store::request(ctx.hub.as_ref(), m).await {
            Ok(reply) => reply,
            Err(err) => refusal_reply(&err),
        }
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        self.handle_with_waiver_readers(ctx, m, waiver::READABLE_PROOFS)
            .await
    }
}

impl Rules {
    async fn handle_with_waiver_readers(
        &self,
        ctx: &Ctx,
        m: &Message,
        readable: &[&str],
    ) -> Handled {
        let h = ctx.hub.as_ref();
        if m.env.v != 1 || !schema::accepts(&format!("{}.v1", m.env.kind), &m.body) {
            return Handled::Refused("invalid event".into());
        }
        let result = match m.env.kind.as_str() {
            "evt.bridge.account" => {
                let Some(host) = m
                    .env
                    .sender
                    .strip_prefix("bridge.")
                    .filter(|s| hub::is_host(s))
                else {
                    return Handled::Refused("missing bridge host".into());
                };
                if m.body.get("host").is_some_and(|s| s != host) {
                    return Handled::Refused("wrong bridge host".into());
                }
                validate::observe(h, host, m).await
            }
            "evt.scheduler.tick" if m.env.sender == "scheduler" => {
                store::expire(h, m.env.time).await
            }
            "evt.forge.pr" if m.env.sender == "forge" && readable.is_empty() => Ok(()),
            "evt.forge.pr" if m.env.sender == "forge" => match m.body["kind"].as_str() {
                Some("pull-request-opened") => waiver::record_head(h, m).await,
                Some("pull-request-synchronized") => match waiver::record_head(h, m).await {
                    Ok(()) => {
                        store::apply_with_waiver_readers(h, store::Input::HeadChanged, readable)
                            .await
                            .map(|_| ())
                    }
                    Err(err) => Err(err),
                },
                _ => Ok(()),
            },
            _ => return Handled::Refused("unexpected sender or event".into()),
        };
        match result {
            Ok(()) => Handled::Done,
            Err(err) => stuck(&err),
        }
    }
}
pub async fn start(h: Arc<dyn Hub>) -> hub::Result<Running> {
    store::initialize(h.as_ref())
        .await
        .map_err(|e| hub::HubError::Invalid(e.to_string()))?;
    if let Some(doc) = h.doc_get(RULES).await? {
        for warning in flow::warnings(&doc.value["flow"]) {
            tracing::warn!(version = env!("CARGO_PKG_VERSION"), %warning, "live flow rules");
        }
    }
    Service::new("rules", env!("CARGO_PKG_VERSION"), h)
        .consume(&["evt.scheduler.tick", "evt.bridge.account", "evt.forge.pr"])
        .start(Rules)
        .await
}

#[cfg(test)]
mod tests;

include!("../../../ci/v3-unit.rs");
