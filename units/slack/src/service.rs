//! The kit service for `units/slack/`: serves `req.slack.health` and
//! `req.slack.override` (`skip`, `unskip`) while the Slack adapter runs beside it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use hgl_ai_kit::service::Quiesce;
use hgl_ai_kit::{Check, Ctx, Hub, Running, Service, Unit, hub};
use tokio::time::sleep;

use crate::retry::Backoff;
use crate::settings::Slack;
use crate::web::Web;
use crate::{Adapter, startup_failure};

/// Shared live status reported by `req.slack.health`.
#[derive(Default)]
pub struct HealthState {
    inner: Mutex<Status>,
}

#[derive(Default)]
struct Status {
    connected: bool,
    startup_error: Option<String>,
    refused: BTreeSet<String>,
    rules_unavailable: bool,
}

impl HealthState {
    fn lock(&self) -> MutexGuard<'_, Status> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_startup_error(&self, error: Option<String>) {
        let mut status = self.lock();
        status.connected = error.is_none();
        status.startup_error = error;
    }

    pub(crate) fn set_refused(&self, doc: &str, refused: bool) {
        let mut status = self.lock();
        if refused {
            status.refused.insert(doc.to_owned());
        } else {
            status.refused.remove(doc);
        }
    }

    pub(crate) fn set_rules_unavailable(&self, unavailable: bool) {
        self.lock().rules_unavailable = unavailable;
    }

    fn check_connection(&self) -> Check {
        let status = self.lock();
        if status.connected {
            return Check::ok("slack", "connected to Slack");
        }
        let detail = status
            .startup_error
            .clone()
            .unwrap_or_else(|| "connecting to Slack".into());
        Check::warn(
            "slack",
            detail,
            "check [slack] tokens, scopes, channel membership and api_base",
        )
    }

    fn check_documents(&self) -> Check {
        let status = self.lock();
        if status.rules_unavailable {
            return Check::warn(
                "documents",
                "could not refresh Slack operating rules",
                "check access to doc.rules.rules and hub connectivity",
            );
        }
        if let Some(first) = status.refused.first() {
            let n = status.refused.len();
            return Check::warn(
                "documents",
                format!("{n} documents not as their contract, first {first}"),
                "the unit that writes the document corrects it",
            );
        }
        Check::ok("documents", "all read documents match their contracts")
    }
}

struct SlackUnit {
    cfg: Slack,
    health: Arc<HealthState>,
}

#[async_trait]
impl Unit for SlackUnit {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let mut detail = format!("team {}, channel {}", self.cfg.team, self.cfg.channel);
        if let Some(design) = &self.cfg.design_channel {
            detail.push_str(&format!(", design_channel {design}"));
        }
        if let Some(status) = &self.cfg.status_channel {
            detail.push_str(&format!(", status_channel {status}"));
        }
        vec![
            Check::ok("settings", detail),
            self.health.check_connection(),
            self.health.check_documents(),
        ]
    }
}

/// Runs the Slack adapter beside the kit service.
pub struct Runner {
    pub(crate) quiesce: Arc<Quiesce>,
    hub: Arc<dyn Hub>,
    cfg: Slack,
    web: Option<Web>,
    health: Arc<HealthState>,
}

impl Runner {
    /// Connect to Slack with retry/backoff, then run the thread watcher, Socket Mode
    /// loop and status report watcher until cancelled.
    pub async fn run(self) {
        let Some(web) = self.web else {
            std::future::pending::<()>().await;
            return;
        };
        let web = web.with_rules(self.hub.clone(), self.health.clone());
        let mut slack_retry = Backoff::default();
        let mut adapter = loop {
            match Adapter::new(
                self.hub.clone(),
                self.cfg.clone(),
                web.clone(),
                self.health.clone(),
            )
            .await
            {
                Ok(adapter) => break adapter,
                Err(e) => {
                    let cap = web.operating().await.reconnect_cap;
                    let delay =
                        startup_failure(self.hub.as_ref(), &self.health, &mut slack_retry, &e, cap)
                            .await;
                    sleep(delay).await;
                }
            }
        };
        adapter.quiesce = self.quiesce;
        tokio::join!(
            adapter.threads_loop(),
            adapter.socket_loop(),
            adapter.status_loop(),
        );
    }
}

/// Start the kit service (`req.slack.health`, `req.slack.override`, `evt.slack.up`,
/// `doc.slack.alive.<host>`). Pass `web = None` in contract tests without a Slack server.
pub async fn start(
    hub: Arc<dyn Hub>,
    cfg: Slack,
    web: Option<Web>,
) -> hub::Result<(Running, Runner)> {
    let health = Arc::new(HealthState::default());
    if web.is_none() {
        health.set_startup_error(None);
    }
    let unit = SlackUnit {
        cfg: cfg.clone(),
        health: health.clone(),
    };
    let running = Service::new("slack", env!("CARGO_PKG_VERSION"), hub.clone())
        .start(unit)
        .await?;
    let runner = Runner {
        quiesce: Arc::default(),
        hub,
        cfg,
        web,
        health,
    };
    Ok((running, runner))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_refresh_failure_takes_precedence_over_a_previous_refusal() {
        let health = HealthState::default();
        health.set_refused(crate::RULES_DOC, true);
        health.set_rules_unavailable(true);
        assert_eq!(
            health.check_documents().detail,
            "could not refresh Slack operating rules"
        );

        health.set_rules_unavailable(false);
        assert_eq!(
            health.check_documents().detail,
            format!(
                "1 documents not as their contract, first {}",
                crate::RULES_DOC
            )
        );
    }
}
