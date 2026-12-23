//! Task labels from routing/class.rs. The mix is keyed by class alone.
use serde::{Deserialize, Serialize};

macro_rules! labels {
    ($name:ident, $($variant:ident),+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all="lowercase")]
        pub enum $name { $($variant),+ }

        impl std::str::FromStr for $name {
            type Err = ();
            fn from_str(s: &str) -> Result<Self, ()> {
                $(if s.eq_ignore_ascii_case(stringify!($variant)) {return Ok(Self::$variant);})+
                Err(())
            }
        }

        impl $name {
            /// The label's value, as the review policy names it.
            pub fn text(self) -> String {
                format!("{self:?}").to_ascii_lowercase()
            }
        }
    };
}
labels!(Complexity, Simple, Standard, Complex, Any);
labels!(Risk, Low, Ordinary, Sensitive, Any);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub complexity: Complexity,
    pub risk: Risk,
}

impl Requirement {
    pub fn parse(labels: &[String]) -> Option<Self> {
        Some(Self {
            complexity: one(labels, "complexity", Complexity::Any)?,
            risk: Self::risk(labels)?,
        })
    }

    pub fn risk(labels: &[String]) -> Option<Risk> {
        one(labels, "risk", Risk::Any)
    }
}
fn one<T>(labels: &[String], scope: &str, wildcard: T) -> Option<T>
where
    T: std::str::FromStr + Copy + PartialEq,
{
    let mut found = None;
    for label in labels {
        let Some((prefix, value)) = label.split_once(':') else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case(scope) {
            continue;
        }
        let value = value.parse().ok().filter(|value| *value != wildcard)?;
        if found.is_some_and(|previous| previous != value) {
            return None;
        }
        found = Some(value);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_owned()).collect()
    }

    #[test]
    fn parses_only_one_complete_unambiguous_requirement() {
        for (raw, expected) in [
            (
                &["complexity:simple", "risk:low"][..],
                Some(Requirement {
                    complexity: Complexity::Simple,
                    risk: Risk::Low,
                }),
            ),
            (
                &["risk:sensitive", "ready", "complexity:complex"][..],
                Some(Requirement {
                    complexity: Complexity::Complex,
                    risk: Risk::Sensitive,
                }),
            ),
            (&["complexity:standard"][..], None),
            (&["risk:ordinary"][..], None),
            (&[][..], None),
            (
                &["complexity:simple", "complexity:complex", "risk:low"][..],
                None,
            ),
            (
                &["complexity:simple", "risk:low", "risk:ordinary"][..],
                None,
            ),
            (&["complexity:any", "risk:low"][..], None),
            (&["complexity:simple", "risk:any"][..], None),
            (&["complexity:unknown", "risk:low"][..], None),
        ] {
            assert_eq!(Requirement::parse(&labels(raw)), expected, "{raw:?}");
        }
    }
}
