//! The v3 release unit (hgl-ai#2401, designed on hgl-ai#4341): the release list,
//! `hgl-ai release status` and `plan` (hgl-ai#4348), and preparing a release up to what it
//! needs first (hgl-ai#4351), and the client of GitHub (hgl-ai#4349). It publishes, pushes,
//! tags and asks nothing yet: only the proof of the client does, on a scratch repository.
pub mod command;
pub mod cut;
pub mod figures;
pub mod forge;
pub mod git;
pub mod github;
pub mod list;
pub mod plan;
pub mod prepare;
pub mod redact;
pub mod run;
pub mod schema;
pub mod service;
pub mod sources;
pub mod status;
mod versions;

pub use list::List;
pub use service::start;
