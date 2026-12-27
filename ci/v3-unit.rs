// The normal harness has no integration cases, even under --all-features.
#[allow(unused_macros, unused_imports)]
mod normal {
    macro_rules! integration_items {
        ($($items:tt)*) => {};
    }
    pub(crate) use integration_items;
}
#[allow(unused_imports)]
use normal::*;
