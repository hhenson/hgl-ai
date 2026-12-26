//! A turn's cap can have several wrappers. Only descendants below the agent
//! launched by the lock shell are candidates for an operator signal.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use hgl_ai_cap::procs::{self, Process};
use hgl_ai_proto::{EVENT_PROGRESS_MAX, redact::single_line, turns::ACTION_TEXT_MAX};

use super::TreeSlot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root {
    pid: u32,
    start: u64,
}

impl Root {
    pub(super) fn capture(pid: u32) -> Option<Self> {
        let start = Process::open(pid).ok()?.start_token().ok()?;
        Some(Self { pid, start })
    }
}

fn active(slot: &TreeSlot, turn: &str) -> Option<Root> {
    let guard = slot.lock().ok()?;
    let tree = guard.as_ref()?;
    if tree.marker.as_deref() != Some(turn) {
        return None;
    }
    tree.turn_root
}

// Follow live parent links, never process groups, inherited markers or a past census.
// Keep every handle through the second check so a reused PID cannot join two trees.
fn child<P>(
    root: Root,
    target: u32,
    start: u64,
    open: impl Fn(u32) -> Option<P>,
    inspect: impl Fn(&P) -> Option<(u32, u64, bool)>,
) -> Option<P> {
    let mut pid = target;
    let mut seen = BTreeSet::new();
    let mut chain = Vec::new();
    let mut below_agent = false;
    loop {
        if pid <= 1 || !seen.insert(pid) {
            return None;
        }
        let process = open(pid)?;
        let info @ (parent, token, wrapper) = inspect(&process)?;
        if pid == target && token != start {
            return None;
        }
        // The immediate children of the lock shell are the agent and the
        // prompt feeder. Neither can be ended with this command.
        below_agent |= wrapper && chain.len() >= 2;
        chain.push((process, info));
        if pid == root.pid {
            if token != root.start || !below_agent {
                return None;
            }
            break;
        }
        pid = parent;
    }
    for (process, info) in chain.iter().rev() {
        if inspect(process)? != *info {
            return None;
        }
    }
    Some(chain.into_iter().next()?.0)
}

fn inspect(process: &Process) -> Option<(u32, u64, bool)> {
    let row = procs::get(process.pid()).filter(|p| !p.zombie)?;
    let id = process.identity().ok()?;
    let wrapper = id.args.get(1).is_some_and(|a| a == "-c")
        && id.args.get(3).is_some_and(|a| a == super::TURN_SHELL);
    Some((row.ppid, process.start_token().ok()?, wrapper))
}

/// Signal exactly one verified process through its pidfd or macOS audit token.
pub fn kill(slot: &TreeSlot, turn: &str, pid: u32, start: u64) -> bool {
    let Some(root) = active(slot, turn) else {
        return false;
    };
    let Some(target) = child(root, pid, start, |p| Process::open(p).ok(), inspect) else {
        return false;
    };
    active(slot, turn) == Some(root) && target.signal(libc::SIGKILL).is_ok()
}

/// Show only executable basenames and process identifiers. Never include argv.
pub async fn describe(slot: &TreeSlot, turn: &str) -> String {
    let Some(root) = active(slot, turn) else {
        return "No live turn process found".into();
    };
    match tokio::task::spawn_blocking(move || describe_root(root)).await {
        Ok(text) if active(slot, turn) == Some(root) => text,
        _ => "Turn process unavailable".into(),
    }
}

fn describe_root(root: Root) -> String {
    if Root::capture(root.pid) != Some(root) {
        return "Turn process changed".into();
    }
    let mut children = BTreeMap::<_, Vec<_>>::new();
    for row in procs::list().into_iter().filter(|p| !p.zombie) {
        children.entry(row.ppid).or_default().push(row.pid);
    }
    let mut text = format!("Turn launcher PID {}", root.pid);
    let mut pending = vec![root.pid];
    while let Some(parent) = pending.pop() {
        for pid in children.remove(&parent).unwrap_or_default() {
            pending.push(pid);
            let Ok(process) = Process::open(pid) else {
                continue;
            };
            let name = process
                .identity()
                .ok()
                .and_then(|id| {
                    id.exe
                        .file_name()
                        .map(|name| single_line(&name.to_string_lossy(), ACTION_TEXT_MAX))
                })
                .unwrap_or_else(|| "unknown".into());
            let _ = write!(text, "\n{name} PID {pid} parent {parent}");
            if let Ok(start) = process.start_token()
                && child(root, pid, start, |p| Process::open(p).ok(), inspect).is_some()
            {
                let _ = write!(text, " start {start}");
            }
            if text.len() >= EVENT_PROGRESS_MAX {
                return hgl_ai_proto::turns::clip(text, EVENT_PROGRESS_MAX);
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_child_below_the_agent_is_eligible() {
        let root = Root {
            pid: 20,
            start: 200,
        };
        let inspect = |pid: &u32| match pid {
            20 => Some((1, 200, false)),  // cap
            21 => Some((20, 210, true)),  // lock shell
            22 => Some((21, 220, false)), // agent
            23 => Some((22, 230, false)), // tool
            24 => Some((23, 240, false)), // git
            25 => Some((1, 250, false)),  // unrelated
            26 => Some((26, 260, false)), // inconsistent parent
            _ => None,
        };
        for pid in [1, 20, 21, 22, 25, 26, 27] {
            assert_eq!(child(root, pid, u64::from(pid) * 10, Some, inspect), None);
        }
        assert_eq!(child(root, 23, 230, Some, inspect), Some(23));
        assert_eq!(child(root, 24, 240, Some, inspect), Some(24));
        assert_eq!(child(root, 24, 241, Some, inspect), None);
        assert_eq!(
            child(Root { start: 201, ..root }, 24, 240, Some, inspect),
            None
        );
        let changed = std::cell::Cell::new(false);
        assert_eq!(
            child(root, 24, 240, Some, |pid| {
                if *pid == 23 && changed.replace(true) {
                    return None;
                }
                inspect(pid)
            }),
            None
        );
    }
}
