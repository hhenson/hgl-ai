//! Builds without agents (docs/build.md): recipes, output parsers, bounded summaries,
//! executors (this host, or a remote over ssh driven by a proxy builder), the build
//! driver, and the builder service that takes `build` jobs from the bus.

pub mod admit;
mod cache;
pub mod driver;
pub mod exec;
pub mod flakes;
pub mod fleet_health;
pub mod live;
pub mod lock;
pub mod log;
pub mod orphan;
pub mod parse;
pub mod preflight;
pub mod recipe;
pub mod request;
mod selection;
pub mod service;
pub mod store;
pub mod summary;
pub mod worktree;

pub use recipe::{Need, ParserKind, Recipe, RecipeError, Step, StepTrigger};
