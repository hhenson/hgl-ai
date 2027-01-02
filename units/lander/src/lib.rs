//! Landing decisions and recovery.
use hgl_ai_kit::redact;

/// An example of the contracts, by its path without `.json`.
#[cfg(test)]
macro_rules! fixture {
    ($path:literal) => {
        serde_json::from_str::<serde_json::Value>(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/",
            $path,
            ".json"
        )))
        .unwrap()
    };
}

mod ahead;
pub mod attempt;
pub mod builds;
mod closing;
mod compile_plan;
mod contract_read;
pub mod count;
pub mod evidence;
mod flow;
mod follow;
pub mod git;
pub mod history;
mod hygiene;
pub mod journal;
pub mod judgement;
pub mod landing;
mod libs;
mod loss;
pub mod overrides;
pub mod past;
mod plan;
pub mod queue;
mod required;
pub mod review_facts;
pub mod review_judge;
pub mod review_policy;
pub mod risk;
mod schema;
pub mod service;
pub mod settings;
mod stack;
pub mod standing;
pub mod tier;
mod unread;
pub mod visits;
