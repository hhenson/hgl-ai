//! A seat as this unit keys it: a control seat by its bare name, a worker or a
//! topic by its seat-parts key. Only a key holds a dot, so the two never meet.
use super::*;
use kit::hub::Seat;
use sha2::{Digest, Sha256};

pub(super) const SEATS: &str = "doc.bridge.seat.";

pub(super) fn is_bound(name: &str) -> bool {
    name.contains('.')
}

pub(super) fn parts(name: &str) -> Result<Seat> {
    let seat = if is_bound(name) {
        Seat::from_key(name).map_err(anyhow::Error::msg)?
    } else {
        Seat::Control { name: name.into() }
    };
    seat.check().map_err(anyhow::Error::msg)?;
    Ok(seat)
}

pub(super) fn key(seat: &Seat) -> Result<String> {
    match seat {
        Seat::Control { name } => Ok(name.clone()),
        _ => seat.key().map_err(anyhow::Error::msg),
    }
}

pub(super) fn document(name: &str) -> String {
    let prefix = if is_bound(name) {
        SEATS
    } else {
        dispatch::CONTROL
    };
    format!("{prefix}{name}")
}

pub(super) fn name_of(document: &str) -> &str {
    document
        .strip_prefix(dispatch::CONTROL)
        .or_else(|| document.strip_prefix(SEATS))
        .unwrap_or(document)
}

/// A file name for local state. A key can be longer than a file name may be.
pub(super) fn file(name: &str) -> String {
    if name.len() <= 128 {
        name.into()
    } else {
        format!("seat-{}", hex::encode(Sha256::digest(name)))
    }
}

/// The account and model of a worker's or a topic's binding.
#[derive(Clone, PartialEq, serde::Serialize, Deserialize)]
pub(super) struct Login {
    pub account: String,
    pub model: String,
}

impl Login {
    pub fn of(name: &str, binding: &Value) -> Option<Self> {
        if !is_bound(name) {
            return None;
        }
        Some(Self {
            account: binding["account"].as_str()?.into(),
            model: binding["model"].as_str()?.into(),
        })
    }
}

/// Stamp whose role sent the message. Nothing here comes from the role.
pub(super) fn stamp(draft: Draft, name: &str, role: &str, login: Option<&Login>) -> Result<Draft> {
    if !is_bound(name) {
        return Ok(draft.from_seat(name, role));
    }
    let draft = draft.from_parts(parts(name)?, role);
    Ok(match login {
        Some(l) => draft.binding(&l.account, &l.model),
        None => draft,
    })
}

/// v2's roles, by the role in a worker's name.
pub(super) fn role(worker: &str) -> &'static str {
    match worker {
        "impl" => "implementor",
        "debug" => "debugger",
        "test" => "test-writer",
        "pin" => "pin-updater",
        _ => "reviewer",
    }
}

/// The tree that a worker's turns use: the task's, or its debug or test tree.
pub(super) fn tree(seat: &Seat, host: &str) -> Option<String> {
    let Seat::Worker { role, repo, issue } = seat else {
        return None;
    };
    let tree = task_tree(&json!({"repo":repo,"issue":issue}), host)?;
    Some(match role.as_str() {
        "debug" | "test" => format!("{tree}={role}"),
        _ => tree,
    })
}

/// The task's own tree, as roles names its claim.
pub(super) fn task_tree(task: &Value, host: &str) -> Option<String> {
    let (repo, issue) = (task["repo"].as_str()?, task["issue"].as_u64()?);
    Some(format!("{host}={repo}={issue}"))
}

pub(super) fn task(seat: &Seat) -> Value {
    match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => {
            json!({"repo":repo,"issue":issue})
        }
        Seat::Control { .. } => Value::Null,
    }
}
