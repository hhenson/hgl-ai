//! The copy on the disk: `<repository>/<number>.json` for each issue and pull request, and
//! `<repository>/copy.json`, which says how far the copy goes. Without that one the
//! repository is filled anew. A file that cannot be read counts as missing.
use crate::text::fold;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{ErrorKind, Result, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::PathBuf,
};

/// 2 has the labels, the authors and the times (hgl-ai#4550).
const VERSION: u32 = 2;
const MARK: &str = "copy.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Comment {
    pub id: u64,
    #[serde(flatten)]
    pub text: Text,
}

/// What somebody wrote, and where it is known who and when.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Text {
    pub body: String,
    pub by: Option<String>,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Item {
    pub number: u64,
    pub title: String,
    pub text: Text,
    pub state: String,
    pub labels: Vec<String>,
    /// It is a pull request.
    pub pull: bool,
    /// `YYYYMMDDTHHMMSSZ`, as the contract has it.
    pub created_at: String,
    pub updated_at: String,
    /// The comments that the forge counts.
    pub count: u64,
    pub comments: Vec<Comment>,
}

/// What a search needs of an item without its file.
pub(super) struct Entry {
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    pub pull: bool,
    pub created_at: String,
    pub updated_at: String,
    pub count: u64,
    /// All its texts as they are compared, each on a line, so that no phrase goes from one
    /// to the next.
    pub folded: String,
}

impl Entry {
    pub fn new(item: &Item) -> Self {
        let mut folded = fold(&item.title);
        let texts = item.comments.iter().map(|c| &c.text.body);
        for text in [&item.text.body].into_iter().chain(texts) {
            folded.push('\n');
            folded.push_str(&fold(text));
        }
        Self {
            title: item.title.clone(),
            state: item.state.clone(),
            labels: item.labels.clone(),
            pull: item.pull,
            created_at: item.created_at.clone(),
            updated_at: item.updated_at.clone(),
            count: item.count,
            folded,
        }
    }
}

/// How far the copy of a repository goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Mark {
    /// The start of the last full read that ended. Of the first read while it runs.
    pub since: String,
    /// A full read has ended.
    pub complete: bool,
}

/// A file's value, with the format and the repository on the forge that it is of.
#[derive(Serialize, Deserialize)]
struct Kept<T> {
    v: u32,
    of: String,
    value: T,
}

/// The files of one repository.
#[derive(Clone)]
pub(super) struct Files {
    dir: PathBuf,
    of: String,
}

impl Files {
    /// `of` is the repository's address on the forge: a copy of another one is not read.
    pub fn new(dir: PathBuf, of: String) -> Self {
        Self { dir, of }
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        let bytes = fs::read(self.dir.join(name)).ok()?;
        let kept: Kept<T> = serde_json::from_slice(&bytes).ok()?;
        (kept.v == VERSION && kept.of == self.of).then_some(kept.value)
    }

    // Whole or not at all. It is not synced: what a power cut takes is read again.
    fn write<T: Serialize>(&self, name: &str, value: T) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let kept = Kept {
            v: VERSION,
            of: self.of.clone(),
            value,
        };
        let half = self.dir.join(format!("{name}.half"));
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&half)?
            .write_all(&serde_json::to_vec(&kept)?)?;
        fs::rename(half, self.dir.join(name))
    }

    pub fn item(&self, number: u64) -> Option<Item> {
        let item: Item = self.read(&format!("{number}.json"))?;
        (item.number == number).then_some(item)
    }

    pub fn keep(&self, item: &Item) -> Result<()> {
        self.write(&format!("{}.json", item.number), item)
    }

    pub fn remove(&self, number: u64) -> Result<()> {
        match fs::remove_file(self.dir.join(format!("{number}.json"))) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn mark(&self) -> Option<Mark> {
        self.read(MARK)
    }

    pub fn set_mark(&self, mark: &Mark) -> Result<()> {
        self.write(MARK, mark)
    }

    /// Every item. One that is not given is read from the forge again.
    pub fn items(&self) -> Vec<Item> {
        let entries = fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let numbers = entries.filter_map(|entry| {
            let name = entry.file_name();
            name.to_str()?.strip_suffix(".json")?.parse().ok()
        });
        numbers.filter_map(|n| self.item(n)).collect()
    }
}
