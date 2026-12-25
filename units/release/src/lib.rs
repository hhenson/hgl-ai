//! The v3 release unit (hgl-ai#2401, designed on hgl-ai#4341): the release list,
//! `hgl-ai release status` and `plan` (hgl-ai#4348), and preparing a release up to what it
//! needs first (hgl-ai#4351), its proofs, reviews and blockers (hgl-ai#4352), the client of
//! GitHub (hgl-ai#4349), the sync of GitHub with the forge (hgl-ai#4350), one alert
//! for each stop (hgl-ai#4564), the operator's ways past one (hgl-ai#4783), and the intake of
//! what the public opens on GitHub (hgl-ai#4359). It publishes, tags and asks nothing yet.
pub mod ask;
pub mod command;
pub mod cut;
pub mod figures;
pub mod forge;
pub mod git;
pub mod github;
pub mod installed;
pub mod intake;
pub mod issue;
pub mod list;
pub mod plan;
pub mod prepare;
pub mod proof;
pub mod redact;
pub mod reviews;
pub mod revoked;
pub mod run;
pub mod schema;
pub mod service;
pub mod sources;
pub mod status;
pub mod stops;
pub mod sync;
mod versions;
pub mod waits;
pub mod way;

pub use list::List;
pub use service::start;
