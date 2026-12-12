//! JSON-lines files: whole files replaced atomically, and the append-only answer log.

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use anyhow::{Context as _, bail};
use serde::{Serialize, de::DeserializeOwned};

use super::replay::Answer;

/// Every line of `path`, each one JSON value. A blank line is an error, as is a missing file.
pub(super) fn read_lines<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Vec<T>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    parse_lines(BufReader::new(file), path)
}

fn parse_lines<T: DeserializeOwned>(
    r: impl std::io::BufRead,
    path: &Path,
) -> anyhow::Result<Vec<T>> {
    let mut out = Vec::new();
    for (i, line) in r.lines().enumerate() {
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        let value = serde_json::from_str(&line)
            .with_context(|| format!("{}: line {} is not a valid record", path.display(), i + 1))?;
        out.push(value);
    }
    Ok(out)
}

/// Refuse a path inside a git work tree. Archives, corpora and answers hold note and forge
/// text, which must not reach a tracked tree: write them outside the repository. The check
/// resolves symbolic links in the part of the path that exists.
pub(super) fn outside_work_tree(path: &Path) -> anyhow::Result<()> {
    let mut resolved =
        std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
    let base = loop {
        match resolved.canonicalize() {
            Ok(real) => break real,
            Err(_) if resolved.pop() => {}
            Err(_) => break resolved,
        }
    };
    if let Some(tree) = base.ancestors().find(|a| a.join(".git").exists()) {
        bail!(
            "{} is inside the git work tree {}: write note and forge text outside it \
             (for example under $HGL_AI_TASK_DIR)",
            path.display(),
            tree.display()
        );
    }
    Ok(())
}

/// Replace `path` with one JSON line per value: written beside it, then renamed over it,
/// so a reader or a crash sees the old file or the new one, never a part.
pub(super) fn write_lines<T: Serialize>(path: &Path, values: &[T]) -> anyhow::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut tmp = tempfile::Builder::new()
        .prefix(".backtest-")
        .tempfile_in(dir)
        .with_context(|| format!("creating a file in {}", dir.display()))?;
    {
        let mut w = std::io::BufWriter::new(tmp.as_file_mut());
        for v in values {
            serde_json::to_writer(&mut w, v)?;
            w.write_all(b"\n")?;
        }
        w.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Whether [`lock`] waits for a holder or refuses at once.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Wait {
    Yes,
    No,
}

/// Hold `path`'s exclusive lock for the life of the returned file. The lock is `flock`'s:
/// a process started while it is held keeps a copy until its exec, so a short holder can
/// briefly outlive the file's drop. Wait where the holder is short (an archive run).
pub(super) fn lock(path: &Path, wait: Wait) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    match wait {
        Wait::Yes => file
            .lock()
            .with_context(|| format!("locking {}", path.display()))?,
        Wait::No => {
            if file.try_lock().is_err() {
                bail!("{} is in use by another back-test command", path.display());
            }
        }
    }
    Ok(file)
}

/// The answers of one or more runs, one JSON line each, appended as each run ends. A crash
/// can leave only an unterminated last line; it is dropped (and cut from the file by the
/// next writer), so that item is replayed again.
pub(super) struct AnswerLog {
    file: File,
    answers: Vec<Answer>,
}

impl AnswerLog {
    /// Open for appending, under the file's own exclusive lock: one writer at a time, and a
    /// second is refused rather than kept waiting for a run that can last hours.
    pub(super) fn open(path: &Path) -> anyhow::Result<Self> {
        let mut file = lock(path, Wait::No)?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)
            .with_context(|| format!("reading {}", path.display()))?;
        let kept = complete_prefix(&text);
        let answers = parse_lines(&text[..kept], path)?;
        if kept < text.len() {
            file.set_len(kept as u64)?;
        }
        file.seek(SeekFrom::End(0))?;
        Ok(Self { file, answers })
    }

    /// The answers in `path` (none when it does not exist), without its torn last line.
    pub(super) fn read(path: &Path) -> anyhow::Result<Vec<Answer>> {
        let text = match fs::read(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        parse_lines(&text[..complete_prefix(&text)], path)
    }

    pub(super) fn answers(&self) -> &[Answer] {
        &self.answers
    }

    /// Append one answer as one write of one line, then sync it.
    pub(super) fn append(&mut self, answer: &Answer) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(answer)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.answers.push(answer.clone());
        Ok(())
    }
}

/// The length of `text` up to and including its last newline.
pub(super) fn complete_prefix(text: &[u8]) -> usize {
    text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
}
