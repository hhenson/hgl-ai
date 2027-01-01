// This target alone includes the cases that need private state.
macro_rules! integration_items {
    ($file:literal) => { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/integration/cases/", $file)); };
    ($($items:item)*) => { $($items)* };
}
pub(crate) use integration_items;
include!("alone.rs");
include!("../tests/contracts.rs");
