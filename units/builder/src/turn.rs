//! Which of the builds that wait goes first (hgl-ai#3139), for the places on a host and
//! for the steps of the pool.

/// How a build stands in a line, by its purpose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Turn {
    /// The lander waits for it: it goes before each one that yields.
    Gate,
    /// A worker's build.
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

    /// One that has waited to its bound yields no more.
    pub fn when(self, overdue: bool) -> Self {
        match self {
            Self::Yields if overdue => Self::Asked,
            turn => turn,
        }
    }

    pub fn is_asked(&self) -> bool {
        *self == Self::Asked
    }
}

/// Put `line`, in the order asked, in the order to start: those that yield go behind the
/// last gate. All others keep their order, so a gate passes no other purpose.
pub(crate) fn gates_first<T>(mut line: Vec<T>, turn: impl Fn(&T) -> Turn) -> Vec<T> {
    let Some(last) = line.iter().rposition(|w| turn(w) == Turn::Gate) else {
        return line;
    };
    let rest = line.split_off(last + 1);
    let (yielding, mut first): (Vec<_>, Vec<_>) =
        line.into_iter().partition(|w| turn(w) == Turn::Yields);
    first.extend(yielding);
    first.extend(rest);
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_pass_only_the_builds_that_yield() {
        let order = |asked: &[&'static str]| gates_first(asked.to_vec(), |p| Turn::of(p));
        assert_eq!(
            order(&[
                "iterate", "artifact", "gate", "custom", "release", "gate", "ready"
            ]),
            [
                "artifact", "gate", "release", "gate", "iterate", "custom", "ready"
            ]
        );
        let without = ["ready", "artifact", "iterate"];
        assert_eq!(order(&without), without);
    }

    #[test]
    fn an_overdue_wait_is_not_passed() {
        let line = vec![("iterate", true), ("ready", false), ("gate", true)];
        let order = gates_first(line, |&(purpose, due)| Turn::of(purpose).when(due));
        let order: Vec<_> = order.into_iter().map(|w| w.0).collect();
        assert_eq!(order, ["iterate", "gate", "ready"]);
    }
}
