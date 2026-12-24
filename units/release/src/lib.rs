//! The v3 release unit (hgl-ai#2401, designed on hgl-ai#4341): the release list,
//! `hgl-ai release status` and `plan` (hgl-ai#4348), and preparing a release up to what it
//! needs first (hgl-ai#4351), the client of GitHub (hgl-ai#4349), and the sync of GitHub
//! with the forge (hgl-ai#4350). It publishes, tags and asks nothing yet.
pub mod command;
pub mod cut;
pub mod figures;
pub mod forge;
pub mod git;
pub mod github;
pub mod issue;
pub mod list;
pub mod plan;
pub mod prepare;
pub mod redact;
pub mod run;
pub mod schema;
pub mod service;
pub mod sources;
pub mod status;
pub mod sync;
mod versions;

pub use list::List;
pub use service::start;
