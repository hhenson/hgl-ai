//! A binding, as `run --binding FILE`, `where`, `forget`, `export` and `import` take it:
//! the seat it serves by its parts (`contracts/bridge/seat-parts.v1`) and its number.
//! Written new: v2 has no binding (its session was a seat's, `crates/seats/src/adapter.rs`
//! `TurnInput::resume`). Every adaptor keeps a binding's copy of a session in a directory
//! of its own, so this is of the shared half.

use std::fmt::Write as _;

use serde_json::Value;

/// A seat by its parts: a worker, one topic, or a control seat by its name alone (a pass
/// with no topic, e.g. triage; #4801). Which control seat may run without a topic is the
/// role's check, not the kit's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Serves {
    Worker {
        role: String,
        repo: String,
        issue: u64,
    },
    Topic {
        name: String,
        repo: String,
        issue: u64,
    },
    Control {
        name: String,
    },
}

/// A binding: what it serves and its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub serves: Serves,
    pub number: u64,
}

fn token(s: &str, first: impl Fn(char) -> bool, rest: impl Fn(char) -> bool, max: usize) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(first) && s.len() <= max && c.all(rest)
}

fn role_ok(r: &str) -> bool {
    matches!(r, "impl" | "review" | "debug" | "test" | "pin")
        || r.strip_prefix("review-").is_some_and(|stage| {
            token(
                stage,
                |c| c.is_ascii_lowercase(),
                |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-',
                31,
            )
        })
}

fn name_ok(n: &str) -> bool {
    let tail = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
    token(
        n,
        |c| c.is_ascii_lowercase() || c.is_ascii_digit(),
        tail,
        32,
    )
}

fn repo_ok(r: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    token(r, word, |c| word(c) || c == '.', 100)
}

impl Binding {
    /// Read a binding from its JSON value; `Err` says why it is not one.
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let seat = v.get("seat").ok_or("the binding has no seat")?;
        let number = v
            .get("number")
            .and_then(Value::as_u64)
            .filter(|n| *n >= 1)
            .ok_or("the binding has no number")?;
        let seat = seat
            .as_object()
            .ok_or("the binding's seat is not its parts (seat-parts.v1)")?;
        let text = |k: &str| seat.get(k).and_then(Value::as_str);
        let issue = seat
            .get("issue")
            .and_then(Value::as_u64)
            .filter(|n| *n >= 1);
        let serves = match text("kind") {
            Some("worker") => {
                if seat.get("name").is_some_and(|n| n != "") {
                    return Err("a worker has no name".into());
                }
                let role = text("role").filter(|r| role_ok(r)).ok_or("bad role")?;
                let repo = text("repo").filter(|r| repo_ok(r)).ok_or("bad repo")?;
                Serves::Worker {
                    role: role.into(),
                    repo: repo.into(),
                    issue: issue.ok_or("bad issue")?,
                }
            }
            Some("topic") => {
                if seat.get("role").is_some_and(|r| r != "") {
                    return Err("a topic has no role".into());
                }
                let name = text("name").filter(|n| name_ok(n)).ok_or("bad name")?;
                let repo = text("repo").filter(|r| repo_ok(r)).ok_or("bad repo")?;
                Serves::Topic {
                    name: name.into(),
                    repo: repo.into(),
                    issue: issue.ok_or("bad issue")?,
                }
            }
            Some("control") => {
                // Empty, or 0 for the issue, counts as absent here (ruling on
                // hgl-ai#4555, point 4). seat-parts.v1 takes neither: a writer leaves
                // all three out.
                if seat.get("role").is_some_and(|r| r != "") {
                    return Err("a control seat has no role".into());
                }
                if seat.get("repo").is_some_and(|r| r != "") {
                    return Err("a control seat has no repo".into());
                }
                if seat.get("issue").is_some_and(|i| i != 0) {
                    return Err("a control seat has no issue".into());
                }
                let name = text("name").filter(|n| name_ok(n)).ok_or("bad name")?;
                Serves::Control { name: name.into() }
            }
            _ => return Err("the seat's kind is not worker, control or topic".into()),
        };
        Ok(Binding { serves, number })
    }

    /// The directory name of this binding's copy: the parts, each a token of its own,
    /// then the number (`worker.impl.demo.12.2`). Neither a role nor a name holds a `.`
    /// and the issue and number are digits, so a repository with dots reads back alone;
    /// a review of `final-x` and a final review of `x` are two (seat-parts.v1).
    /// For a repo with uppercase letters, the key is lowercase with a `~` suffix
    /// recording the uppercase positions, so case-insensitive volumes keep it distinct.
    pub fn key(&self) -> String {
        let (kind, name, repo, issue) = match &self.serves {
            Serves::Worker { role, repo, issue } => ("worker", role, repo, issue),
            Serves::Topic { name, repo, issue } => ("topic", name, repo, issue),
            Serves::Control { name } => return format!("control.{name}.{}", self.number),
        };
        // One bit per repo byte fits in a u128 (repo_ok allows up to 100).
        // `~` is outside every valid part, so this suffix cannot alias another key.
        let uppercase = repo.bytes().fold(0_u128, |mask, byte| {
            (mask << 1) | u128::from(byte.is_ascii_uppercase())
        });
        let mut key = format!("{kind}.{name}.{repo}.{issue}.{}", self.number);
        if uppercase != 0 {
            key.make_ascii_lowercase();
            write!(key, "~{uppercase:x}").expect("writing to a String cannot fail");
        }
        key
    }

    /// The written name of what it serves, for a person and the session's name only
    /// (`impl-demo#12`, `designer-hgl-ai#2445`).
    pub fn written(&self) -> String {
        match &self.serves {
            Serves::Worker { role, repo, issue } => format!("{role}-{repo}#{issue}"),
            Serves::Topic { name, repo, issue } => format!("{name}-{repo}#{issue}"),
            Serves::Control { name } => name.clone(),
        }
    }

    /// The session's name: `<model>-[<written>]`, no account in it (seat adaptors card).
    pub fn session_name(&self, model: &str) -> String {
        session_name(model, &self.written())
    }
}

pub fn session_name(model: &str, serves: &str) -> String {
    format!("{model}-[{serves}]")
}

/// A model as the contracts allow it: `^[A-Za-z0-9._:/+-]{1,128}$`.
pub fn model_ok(m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 128
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/+-".contains(c))
}

/// An account as the contracts allow it: `^[a-z0-9][a-z0-9_-]{0,31}$`. It names a
/// directory, so this is also what keeps a path out of it.
pub fn account_ok(a: &str) -> bool {
    name_ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn binding(seat: Value, number: u64) -> Result<Binding, String> {
        Binding::from_value(&json!({ "seat": seat, "number": number }))
    }

    #[test]
    fn a_worker_and_a_topic_have_a_key_and_a_name() {
        let w = binding(
            json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}),
            2,
        )
        .unwrap();
        assert_eq!(w.key(), "worker.impl.demo.12.2");
        assert_eq!(w.written(), "impl-demo#12");
        assert_eq!(
            w.session_name("example-model-1"),
            "example-model-1-[impl-demo#12]"
        );
        let t = binding(
            json!({"kind": "topic", "name": "designer", "repo": "hgl-ai", "issue": 2445}),
            1,
        )
        .unwrap();
        assert_eq!(t.key(), "topic.designer.hgl-ai.2445.1");
        assert_eq!(t.written(), "designer-hgl-ai#2445");
    }

    #[test]
    fn a_key_can_record_uppercase_at_either_end_of_a_full_length_repo() {
        let middle = "a._-012".repeat(14);
        let key = |repo| {
            binding(
                json!({"kind": "topic", "name": "x".repeat(32), "repo": repo, "issue": u64::MAX}),
                u64::MAX,
            )
            .unwrap()
            .key()
        };
        let first = key(format!("A{middle}a"));
        let last = key(format!("a{middle}A"));
        assert_ne!(first, last);
        for key in [first, last] {
            assert_eq!(key, key.to_ascii_lowercase());
            assert!(key.len() <= 255);
        }
    }

    /// A review of `final-x` and a final review of `x` share a written name and are two
    /// bindings (seat-parts.v1).
    #[test]
    fn two_seats_with_one_written_name_have_two_keys() {
        let a = binding(
            json!({"kind": "worker", "role": "review", "repo": "final-x", "issue": 3}),
            1,
        )
        .unwrap();
        let b = binding(
            json!({"kind": "worker", "role": "review-final", "repo": "x", "issue": 3}),
            1,
        )
        .unwrap();
        assert_eq!(a.written(), b.written());
        assert_ne!(a.key(), b.key());
    }

    /// #4801 (ruling on #4555): a control seat is taken by its name, without a topic.
    #[test]
    fn a_control_seat_has_a_key_and_a_name() {
        let c = binding(json!({"kind": "control", "name": "triage"}), 1).unwrap();
        assert_eq!(
            c.serves,
            Serves::Control {
                name: "triage".into()
            }
        );
        assert_eq!(c.key(), "control.triage.1");
        assert_eq!(c.written(), "triage");
        assert_eq!(
            c.session_name("example-model-1"),
            "example-model-1-[triage]"
        );
        // Taken as absent by the ruling on hgl-ai#4555, though not valid seat-parts.v1.
        let empty = binding(
            json!({"kind": "control", "name": "triage", "role": "", "repo": "", "issue": 0}),
            1,
        )
        .unwrap();
        assert_eq!(empty, c);
    }

    #[test]
    fn a_control_seat_refuses_a_role_a_repo_an_issue_a_bad_name_and_no_number() {
        for seat in [
            json!({"kind": "control", "name": "triage", "role": "impl"}),
            json!({"kind": "control", "name": "triage", "repo": "demo"}),
            json!({"kind": "control", "name": "triage", "issue": 3}),
            json!({"kind": "control"}),
            json!({"kind": "control", "name": ""}),
            json!({"kind": "control", "name": "Triage"}),
            json!({"kind": "control", "name": "a.b"}),
            json!({"kind": "control", "name": "../x"}),
            json!({"kind": "control", "name": "x".repeat(33)}),
        ] {
            assert!(binding(seat.clone(), 1).is_err(), "{seat}");
        }
        let seat = json!({"kind": "control", "name": "triage"});
        assert!(binding(seat.clone(), 0).is_err());
        assert!(Binding::from_value(&json!({"seat": seat})).is_err());
    }

    /// A topic of the same seat has its own key, so a topic sent with the wrong kind
    /// does not get the control seat's directory.
    #[test]
    fn a_topic_of_the_same_seat_has_another_key() {
        let c = binding(json!({"kind": "control", "name": "triage"}), 1).unwrap();
        let t = binding(
            json!({"kind": "topic", "name": "triage", "repo": "demo", "issue": 1}),
            1,
        )
        .unwrap();
        assert_ne!(c.key(), t.key());
        assert!(t.key().starts_with("topic."));
    }

    #[test]
    fn what_is_not_a_binding_is_refused() {
        for (seat, number) in [
            (json!("impl-demo#12"), 1),
            (json!({"kind": "worker", "role": "impl", "repo": "demo"}), 1),
            (
                json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}),
                0,
            ),
            (
                json!({"kind": "worker", "role": "impl.x", "repo": "demo", "issue": 1}),
                1,
            ),
            (
                json!({"kind": "worker", "role": "impl", "repo": "../x", "issue": 1}),
                1,
            ),
            (json!({"kind": "topic", "name": "designer", "issue": 1}), 1),
            (
                json!({"kind": "worker", "role": "impl", "name": "w", "repo": "d", "issue": 1}),
                1,
            ),
        ] {
            assert!(binding(seat.clone(), number).is_err(), "{seat} {number}");
        }
        assert!(Binding::from_value(&json!({"seat": {"kind": "worker"}})).is_err());
    }

    #[test]
    fn accounts_and_models() {
        assert!(account_ok("login-a") && account_ok("0x"));
        for bad in ["", "Login", "a/b", "..", "-a", &"a".repeat(33)] {
            assert!(!account_ok(bad), "{bad}");
        }
        assert!(model_ok("example-model-1") && model_ok("example/m3.1-pro"));
        assert!(!model_ok("a b") && !model_ok(""));
    }
}
