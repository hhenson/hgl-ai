use super::StepRun;
use crate::cap::CapSpec;
use std::{io, path::Path};
/// The most bytes of a piped child's output kept in its log.
pub(crate) const PIPED_LOG_BYTES: u64 = 64 << 20;

/// Diagnostic line appended to a step's log when the tester stops it or cap
/// cuts it short on a resource limit.
pub(super) fn stop_diagnostic(r: &StepRun, spec: &CapSpec) -> Option<String> {
    let reason = match r.limit {
        Some("memory") => {
            let cap = crate::cap::format_size(spec.mem_bytes);
            format!("reached its {cap} memory cap")
        }
        Some("time") => match spec.time {
            Some(time) => {
                let limit = crate::cap::format_duration(time);
                format!("reached its {limit} time limit")
            }
            None => "reached its time limit".into(),
        },
        Some(other) => format!("reached its {other} limit"),
        None if r.stopped => "cancelled".into(),
        None => return None,
    };
    let mut details = Vec::new();
    if r.limit == Some("memory")
        && let Some(peak) = r.peak
    {
        details.push(format!("peak {}", crate::cap::format_size(peak)));
    }
    if let Some(exit) = r.exit {
        details.push(format!("exit {exit}"));
    }
    if details.is_empty() {
        Some(format!("hgl-ai tester: step stopped: {reason}"))
    } else {
        let details = details.join(", ");
        Some(format!("hgl-ai tester: step stopped: {reason} ({details})"))
    }
}

/// Append the stop or resource-limit diagnostic to an existing step log file
/// (creating it if absent) without disturbing earlier byte ranges.
pub(crate) fn append_stop_reason(path: &Path, r: &StepRun, spec: &CapSpec) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let Some(line) = stop_diagnostic(r, spec) else {
        return Ok(());
    };
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let needs_newline = if len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        last[0] != b'\n'
    } else {
        false
    };
    let prefix = if needs_newline { "\n" } else { "" };
    file.write_all(format!("{prefix}{line}\n").as_bytes())
}
