//! Which of the builds that wait goes first (hgl-ai#3139), for the places on a host and
//! for the steps of the pool.

/// How a build stands in a line, by its purpose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Turn {
    /// The lander waits for it: it goes before every ordinary build.
    Gate,
    /// A worker's build. Retained for ledger compatibility.
    Yields,
    /// In the order in which it asked.
    #[default]
    Asked,
}

impl Turn {
    pub fn of(purpose: &str) -> Self {
        match purpose {
            "gate" => Self::Gate,
            "iterate" | "custom" | "ready" => Self::Yields,
            _ => Self::Asked,
        }
    }

    pub fn is_asked(&self) -> bool {
        *self == Self::Asked
    }
}

/// Gate builds first, in arrival order within each class.
pub(crate) fn gates_first<T>(line: Vec<T>, turn: impl Fn(&T) -> Turn) -> Vec<T> {
    let (mut gates, others): (Vec<_>, Vec<_>) =
        line.into_iter().partition(|w| turn(w) == Turn::Gate);
    gates.extend(others);
    gates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_pass_every_ordinary_build_in_order() {
        let order = |asked: &[&'static str]| gates_first(asked.to_vec(), |p| Turn::of(p));
        assert_eq!(
            order(&[
                "iterate", "artifact", "gate", "custom", "release", "gate", "ready"
            ]),
            [
                "gate", "gate", "iterate", "artifact", "custom", "release", "ready"
            ]
        );
        let without = ["ready", "artifact", "iterate"];
        assert_eq!(order(&without), without);
    }
}
