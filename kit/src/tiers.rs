//! The two test tiers of a unit: the normal harness, and the integration one.

/// Leaves its cases out: the normal harness has none, even under `--all-features`.
///
/// A unit's crate root says `use hgl_ai_kit::integration_items;`, and its modules call
/// `crate::integration_items!` with items or with the name of a file of cases. Only the
/// unit's `integration/` harness, which includes the same sources, defines its own macro of
/// this name that compiles them.
#[macro_export]
macro_rules! integration_items {
    ($($items:tt)*) => {};
}

#[cfg(test)]
mod tests {
    /// As a unit's crate root has it.
    mod unit {
        use crate::integration_items;

        pub mod module {
            super::integration_items!("a_file_that_is_not_there.rs");
            super::integration_items! {
                use not_a_crate::Nothing;

                pub fn case() -> Nothing {
                    compile_error!("an integration case in the normal harness")
                }
            }

            pub fn case() -> &'static str {
                "normal"
            }
        }
    }

    #[test]
    fn the_normal_harness_has_no_integration_case() {
        assert_eq!(unit::module::case(), "normal");
    }
}
