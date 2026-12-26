//! A bridge serves the control seats assigned to one host and the workers bound
//! to it. The host loop owns admission, binding and drain decisions. Only the
//! roles and adaptor commands run concurrently.

include!("lib.rs");
