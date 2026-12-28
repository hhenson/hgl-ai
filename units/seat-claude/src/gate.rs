//! The integration gate of the kit's process suite. The build script includes this file;
//! the library compiles it only for its tests.

/// Each form leaves the suite empty without the feature.
const GATES: [&str; 2] = [
    "#![cfg(all(unix, feature = \"integration\"))]",
    "#![cfg(feature = \"integration\")]",
];

/// What follows the gate, which has to be the first line after the leading crate
/// documentation and blank lines. `None` where that line is anything else.
pub fn items(source: &str) -> Option<&str> {
    let mut rest = source;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let line = line.trim_end();
        if GATES.contains(&line) {
            return Some(after);
        }
        if !line.is_empty() && !line.starts_with("//!") {
            return None;
        }
        rest = after;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{GATES, items};

    const ITEMS: &str = "\nuse a::b;\n\nfn c() {}\n";

    /// `source` with each kind of line end.
    fn both(source: &str) -> [String; 2] {
        [source.to_owned(), source.replace('\n', "\r\n")]
    }

    #[test]
    fn a_gate_after_the_documentation_keeps_the_items() {
        for gate in GATES {
            for docs in ["", "//! Docs.\n//!\n\n", &format!("//! {gate}\n")] {
                let sources = both(&format!("{docs}{gate}\n{ITEMS}"));
                for (source, kept) in sources.iter().zip(both(ITEMS)) {
                    assert_eq!(items(source), Some(kept.as_str()), "{source:?}");
                }
            }
        }
    }

    #[test]
    fn a_source_without_a_real_gate_is_refused() {
        let documented = GATES.map(|gate| format!("//! {gate}"));
        for header in [
            documented[0].as_str(),
            documented[1].as_str(),
            "//! Docs.",
            "",
            "// #![cfg(feature = \"integration\")]",
            "#![cfg(any(unix, feature = \"integration\"))]",
            "#![cfg_attr(feature = \"integration\", allow(dead_code))]",
            "#![cfg(not(feature = \"integration\"))]",
            "#![cfg(all(unix, not(feature = \"integration\")))]",
            // A gate below an item is not the header's.
            "use a::b;\n#![cfg(feature = \"integration\")]",
        ] {
            for source in both(&format!("{header}\n{ITEMS}")) {
                assert_eq!(items(&source), None, "{source:?}");
            }
        }
        assert_eq!(items(""), None);
    }
}
