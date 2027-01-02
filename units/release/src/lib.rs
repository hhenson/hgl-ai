//! The v3 release unit (hgl-ai#2401, designed on hgl-ai#4341): the release list,
//! `hgl-ai release status` and `plan` (hgl-ai#4348), preparing a release up to what it
//! needs first (hgl-ai#4351), its proofs, reviews and blockers (hgl-ai#4352), the client of
//! GitHub (hgl-ai#4349), the sync of GitHub with the forge (hgl-ai#4350), the rehearsal on
//! GitHub (hgl-ai#4353), the setting `approval`, the recheck and the question to the owner
//! where one is needed (hgl-ai#4354), one alert for each stop (hgl-ai#4564), the operator's
//! ways past one (hgl-ai#4783, hgl-ai#4985, hgl-ai#5029), and the intake of what the public opens on GitHub
//! (hgl-ai#4359). Once a release may go out it tags the cut, makes the release page where the list
//! has one, and waits for the workflows that publish (hgl-ai#4355). Then it checks what came out,
//! merges the tap's pull request, tags the forge and says that the release is out (hgl-ai#4356).
//! [`hosted`] is what the workflow on GitHub does (hgl-ai#8210).
pub mod ask;
pub mod assets;
pub mod command;
pub mod cut;
mod doc;
pub mod figures;
pub mod forge;
pub mod formula;
pub mod git;
pub mod github;
mod heard;
pub mod hosted;
pub mod installed;
pub mod intake;
pub mod issue;
pub mod list;
pub mod plan;
pub mod prepare;
pub mod proof;
pub mod published;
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
pub mod tap;
mod versions;
pub mod waits;
mod want;
pub mod way;

pub use list::List;
pub use service::start;
