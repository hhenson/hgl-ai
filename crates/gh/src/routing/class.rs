use hgl_ai_proto::{Capability, Complexity, Family, Risk, Role, Seat};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Requirement {
    pub(crate) complexity: Complexity,
    pub(crate) risk: Risk,
}

impl Requirement {
    pub(crate) fn parse(labels: &[String]) -> Option<Self> {
        Some(Self {
            complexity: one(labels, "complexity", Complexity::Any)?,
            risk: one(labels, "risk", Risk::Any)?,
        })
    }

    pub(crate) fn review_tier(self, assessed: u8) -> u8 {
        if self.risk == Risk::Sensitive {
            assessed.max(3)
        } else {
            assessed
        }
    }

    pub(crate) fn permits(
        self,
        capabilities: &[Capability],
        seat: &Seat,
        role: Role,
        family: Family,
    ) -> bool {
        capabilities.iter().any(|cell| {
            cell.seat == *seat
                && cell.role == role
                && cell.family.is_none_or(|allowed| allowed == family)
                && cell
                    .complexity
                    .is_some_and(|c| c == Complexity::Any || c == self.complexity)
                && cell.risk.is_some_and(|r| r == Risk::Any || r == self.risk)
        })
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
    use hgl_ai_proto::{CAP_VERSION, Seat};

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

    #[test]
    fn capability_matches_class_wildcards_and_family() {
        let seat = Seat::new("w1").unwrap();
        let cell = |complexity, risk, family| Capability {
            v: CAP_VERSION,
            seat: seat.clone(),
            role: Role::Implementor,
            complexity: Some(complexity),
            risk: Some(risk),
            family,
        };
        let requirement = Requirement {
            complexity: Complexity::Standard,
            risk: Risk::Ordinary,
        };
        for capability in [
            cell(Complexity::Standard, Risk::Ordinary, None),
            cell(Complexity::Any, Risk::Any, None),
            cell(Complexity::Standard, Risk::Any, Some(Family::Kimi)),
        ] {
            assert!(requirement.permits(&[capability], &seat, Role::Implementor, Family::Kimi));
        }
        for capability in [
            cell(Complexity::Simple, Risk::Ordinary, None),
            cell(Complexity::Standard, Risk::Low, None),
            cell(Complexity::Standard, Risk::Ordinary, Some(Family::Gpt)),
        ] {
            assert!(!requirement.permits(&[capability], &seat, Role::Implementor, Family::Kimi));
        }
        assert!(!requirement.permits(&[], &seat, Role::Implementor, Family::Kimi));
        assert!(!requirement.permits(
            &[cell(Complexity::Any, Risk::Any, None)],
            &Seat::new("w2").unwrap(),
            Role::Implementor,
            Family::Kimi
        ));
        assert!(!requirement.permits(
            &[cell(Complexity::Any, Risk::Any, None)],
            &seat,
            Role::Reviewer,
            Family::Kimi
        ));
    }
}
