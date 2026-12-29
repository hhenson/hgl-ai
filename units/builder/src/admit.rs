//! BUILD-26. Equality is of the inputs and the selected build plan.
//! TEST work stays separate even when only the tester's selection differs.
use crate::build::{ReuseKind, Reused, Summary};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// What a lane's result depends on besides the job: its platform and toolchain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneFacts {
    /// The lane's label: part of every identity, so no job shares another lane's build.
    pub label: String,
    /// `[builder.sdk]`: SDK names and prefixes. A prefix is no verified identity of
    /// the SDK in it.
    pub sdks: BTreeMap<String, String>,
    pub sdk_commits: BTreeMap<String, String>,
    pub platform: String,
    pub arch: String,
    pub executor: String,
    pub image_digest: Option<String>,
    pub toolchains: BTreeMap<String, String>,
}

fn tools(lane: &LaneFacts) -> Vec<String> {
    lane.toolchains
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}
pub struct Identity(String);
impl Identity {
    pub fn of(
        body: &Value,
        inputs: &Value,
        recipe: &crate::Recipe,
        lane: &LaneFacts,
        without: Option<&str>,
        packed: &Value,
    ) -> Self {
        let trigger = crate::request::trigger(body);
        let purpose = body["purpose"].as_str().unwrap_or_default().into();
        let skipped: Vec<_> = recipe
            .steps
            .iter()
            .filter(|s| {
                trigger != crate::build::Trigger::Manual
                    && s.trigger_skip_for(&trigger, purpose).is_some()
            })
            .map(|s| &s.name)
            .collect();
        let text = json!({
            "skipped":skipped,
            "v":4,"iterate":body["purpose"] == "iterate",
            "repo":body["repo"],"unit":body["unit"],"inputs":inputs,
            "recipe":recipe,"steps":body["steps"],"without":without,"packed":packed,
            "keep_going":body["keep_going"].as_bool().unwrap_or(false),
            "for":body["for"],"host":lane.label,"platform":lane.platform,"arch":lane.arch,
            "sdks":lane.sdks,"sdk_commits":lane.sdk_commits,
            "executor":lane.executor,"image":lane.image_digest,"tools":tools(lane)
        });
        Self(hex::encode(Sha256::digest(text.to_string())))
    }
    pub fn key(&self) -> String {
        format!("doc.builder.admit.{}", self.0)
    }
}
pub fn answer(mut own: Summary, leader: &Summary, how: ReuseKind, now: DateTime<Utc>) -> Summary {
    own.status = leader.status;
    own.reason = leader.reason.clone();
    own.not_run_cause = leader.not_run_cause;
    own.recipe_rev = leader.recipe_rev;
    own.checkout_sha = leader.checkout_sha.clone();
    own.tree = leader.tree.clone();
    own.source_head = leader.source_head.clone();
    // The base this job asked for is its own: a gate's merge base never describes an
    // author job with none (`reused.from` names the gate).
    if own.base == leader.base {
        own.base_sha = leader.base_sha.clone();
    }
    own.slot = leader.slot;
    own.slot_reason.clone_from(&leader.slot_reason);
    own.log_dir = leader.log_dir.clone();
    own.steps = leader.steps.clone();
    own.resources.clone_from(&leader.resources);
    own.total_steps = leader.total_steps;
    own.errors = leader.errors.clone();
    own.errors_total = leader.errors_total;
    own.tests = leader.tests.clone();
    own.warnings_total = leader.warnings_total;
    own.warnings = leader.warnings.clone();
    own.cxx_cache_unsaved.clone_from(&leader.cxx_cache_unsaved);
    own.reused = Some(Reused {
        from: leader.id.clone(),
        host: leader.host.clone(),
        how,
    });
    own.wall_ms = hgl_ai_kit::clock::parse_stamp(&own.started_at)
        .and_then(|at| u64::try_from((now - at).num_milliseconds()).ok())
        .unwrap_or(0);
    own.ended_at = Some(hgl_ai_kit::clock::utc_stamp(now));
    own
}
impl Identity {
    pub fn include_packages(&mut self, packed: &Value) {
        self.0 = hex::encode(Sha256::digest(format!("{}:{packed}", self.0)));
    }
}

#[cfg(test)]
mod tests;
