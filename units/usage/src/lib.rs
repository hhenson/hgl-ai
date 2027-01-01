//! The v3 usage unit (hgl-ai#2398): account availability (#2636), what each task has
//! cost so far (#2979), the turns of each control seat by day (#3991), what each pull
//! request cost (#2398, #2449), quota refusals (`evt.usage.spent.v1`), and per-model and
//! per-host usage records (#5368).
pub mod command;
pub mod cost;
pub mod display;
pub mod fold;
pub mod program;
pub mod record;
pub mod rollup;
pub mod run;
pub mod schema;
pub mod seat;
pub mod service;
pub mod spent;
pub mod store;
pub mod task;
pub mod way;

pub use display::{Stale, hours_to, stale, table, window_minutes};
pub use record::{
    ACCOUNT_HEX, ForecastEntry, MAX_UNPARSED, MAX_UNPARSED_CHARS, OperatorHold, OperatorLimit,
    OperatorWindow, Runtime, UsageBucket, UsageExhaustion, UsageLabel, UsageRecord,
    account_fingerprint, check_account, check_label, forgotten_doc_name, label_doc_name,
    rewrite_doc_name, usage_doc_name, usage_key,
};
pub use service::{UsageService, start, start_with};
pub use spent::QuotaRefusal;
