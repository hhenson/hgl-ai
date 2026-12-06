//! Version arithmetic, owned by [`crate::forge::version_only`] (`docs/design.md` §13,
//! hgl-ai#949) and re-exported here.

pub use crate::forge::version_only::Part;
#[allow(unused_imports)]
pub(super) use crate::forge::version_only::{calendar, stable};
