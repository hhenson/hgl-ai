//! The v3 release unit (hgl-ai#2401, designed on hgl-ai#4341). This piece is its frame
//! (hgl-ai#4348): the release list, `hgl-ai release status` and `hgl-ai release plan`. It
//! only reads: it pushes, tags and asks nothing.
pub mod command;
pub mod list;
pub mod plan;
pub mod redact;
pub mod run;
pub mod schema;
pub mod service;
pub mod status;

pub use list::List;
pub use service::start;
