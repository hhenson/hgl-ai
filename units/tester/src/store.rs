use crate::build::Summary;
use crate::summary::bounded;
use std::path::Path;
const RECEIPT_LIMIT: usize = 512 << 10;
/// The body of a build receipt: the summary as JSON, bounded when large.
pub fn receipt_body(s: &Summary) -> String {
    let full = serde_json::to_string(&crate::summary::portable(s)).unwrap_or_default();
    if full.len() <= RECEIPT_LIMIT {
        full
    } else {
        serde_json::to_string(&bounded(s)).unwrap_or_default()
    }
}
pub const STATUS_FILE: &str = "status.json";
pub const SUMMARY_FILE: &str = "summary.json";
pub(crate) const LOG_INDEX: &str = "log-index.jsonl";
fn write_atomic(p: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, bytes)?;
    if sync {
        file.sync_all()?;
    }
    std::fs::rename(&tmp, p)
}

/// `<log_dir>/status.json`, rewritten as the run goes.
pub fn write_status(log_dir: &Path, s: &Summary) -> std::io::Result<()> {
    let v = serde_json::to_vec_pretty(s).map_err(std::io::Error::other)?;
    publish_status(log_dir, s, &v)
}

fn publish_status(dir: &Path, s: &Summary, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if bytes.len() as u64 > crate::log::MAX_STATUS {
        // Publish a small header followed by individually readable inventory
        // entries. The complete status remains available for local consumers.
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let mut out = std::io::BufWriter::new(&mut tmp);
        let mut header = s.clone();
        header.errors.clear();
        header.warnings.clear();
        header.tests.failures.clear();
        for row in &mut header.steps {
            row.artifacts.clear();
            if let Some(first) = &mut row.first_attempt {
                first.artifacts.clear();
            }
        }
        serde_json::to_writer(&mut out, &header)?;
        writeln!(out)?;
        for (i, row) in s.steps.iter().enumerate() {
            let first = row.first_attempt.iter().flat_map(|a| &a.artifacts);
            for (earlier, path) in first
                .map(|p| (true, p))
                .chain(row.artifacts.iter().map(|p| (false, p)))
            {
                serde_json::to_writer(&mut out, &(i, earlier, path))?;
                writeln!(out)?;
            }
        }
        out.flush()?;
        drop(out);
        tmp.persist(dir.join(LOG_INDEX))?;
    }
    // Rewritten often, and read only as a hint.
    write_atomic(&dir.join(STATUS_FILE), bytes, false)
}

/// `<log_dir>/summary.json` and the final `status.json`.
pub fn write_final(log_dir: &Path, s: &Summary) -> std::io::Result<()> {
    write_final_files(log_dir, s, s)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BuilderResult<S> {
    #[serde(flatten)]
    summary: S,
    delivery: Option<u64>,
}

pub fn write_builder_final(dir: &Path, s: &Summary, seq: u64) -> std::io::Result<()> {
    write_final_files(
        dir,
        s,
        &BuilderResult {
            summary: s,
            delivery: Some(seq),
        },
    )
}

pub fn saved_builder_result(
    dir: &Path,
    id: &str,
    required_delivery: Option<u64>,
) -> Option<Summary> {
    saved_builder_generation(dir, id)
        .filter(|(_, delivery)| required_delivery.is_none_or(|seq| *delivery == Some(seq)))
        .map(|(summary, _)| summary)
}

pub(crate) fn saved_builder_generation(dir: &Path, id: &str) -> Option<(Summary, Option<u64>)> {
    let bytes = std::fs::read(dir.join(SUMMARY_FILE)).ok()?;
    let saved: BuilderResult<Summary> = serde_json::from_slice(&bytes).ok()?;
    (saved.summary.id == id && saved.summary.status.is_final())
        .then_some((saved.summary, saved.delivery))
}

fn write_final_files(
    log_dir: &Path,
    s: &Summary,
    result: &impl serde::Serialize,
) -> std::io::Result<()> {
    let v = serde_json::to_vec_pretty(result).map_err(std::io::Error::other)?;
    // The next start reads the outcome here. Its data must precede its name.
    write_atomic(&log_dir.join(SUMMARY_FILE), &v, true)?;
    publish_status(log_dir, s, &v)
}

pub fn read_status(log_dir: &Path) -> Option<Summary> {
    let b = std::fs::read(log_dir.join(STATUS_FILE)).ok()?;
    serde_json::from_slice(&b).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_result_after_handoff_belongs_to_the_redelivered_generation() {
        let dir = tempfile::tempdir().unwrap();
        let s: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
            "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
        }))
        .unwrap();
        write_final(dir.path(), &s).unwrap();
        assert!(saved_builder_result(dir.path(), &s.id, None).is_some());
        assert!(saved_builder_result(dir.path(), &s.id, Some(12)).is_none());
        write_builder_final(dir.path(), &s, 12).unwrap();
        assert!(saved_builder_result(dir.path(), &s.id, Some(12)).is_some());
        assert!(saved_builder_result(dir.path(), &s.id, Some(18)).is_none());
    }
}
