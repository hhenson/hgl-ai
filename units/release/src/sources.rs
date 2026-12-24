//! What a release is prepared from: the forge, where changes land, and GitHub, where they
//! are published. The unit reads both through these, so its tests run on a scripted one.

use anyhow::{Result, bail};
use async_trait::async_trait;
use hgl_ai_kit::{Time, way::Check};

/// Something that trying again does not mend, such as a file at the cut that names
/// nothing. Any other error of a read is tried again.
#[derive(Debug)]
pub struct Wrong(pub String);

impl std::fmt::Display for Wrong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Wrong {}

pub fn wrong(why: impl Into<String>) -> anyhow::Error {
    Wrong(why.into()).into()
}

/// The forge's repository as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub main: String,
    /// The names of its tags. A release's tag comes here last, so it means "published".
    pub tags: Vec<String>,
}

/// One commit of the first-parent line of `main`: a landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub commit: String,
    pub tree: String,
    pub subject: String,
}

/// A submodule of a commit, with its URL in `.gitmodules`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub path: String,
    pub commit: String,
    pub url: Option<String>,
}

#[async_trait]
pub trait Forge: Send + Sync {
    /// Read the repository anew. The other reads are of what this one saw.
    async fn look(&self, repo: &str) -> Result<Seen>;

    /// The first-parent line up to `upto`, the oldest first.
    async fn line(&self, repo: &str, upto: &str) -> Result<Vec<Landing>>;

    /// The text of each file at a commit. `None`: there is no such file.
    async fn texts(&self, repo: &str, files: &[(&str, &str)]) -> Result<Vec<Option<String>>>;

    async fn pins(&self, repo: &str, commit: &str) -> Result<Vec<Pin>>;

    /// The title of a pull request.
    async fn title(&self, repo: &str, pr: u64) -> Result<String>;
}

/// What a tag stands on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tagged {
    pub commit: String,
    pub tree: String,
    /// When the commit was made.
    pub at: Time,
}

/// GitHub as a preparation reads it. [`crate::github::Client`] is the real one.
#[async_trait]
pub trait Github: Send + Sync {
    /// The names of all tags.
    async fn tags(&self, repo: &str) -> Result<Vec<String>>;

    /// The commit under a tag, through an annotated one too.
    async fn tagged(&self, repo: &str, tag: &str) -> Result<Tagged>;

    /// Whether GitHub's `main` holds the commit.
    async fn on_main(&self, repo: &str, commit: &str) -> Result<bool>;

    /// For `health`: whether it can be asked, without asking it.
    fn check(&self) -> Option<Check> {
        None
    }
}

/// In place of a source that this service does not have. Every read fails with the reason,
/// so nothing is prepared on a guess.
pub struct Absent(pub &'static str);

#[async_trait]
impl Forge for Absent {
    async fn look(&self, _: &str) -> Result<Seen> {
        bail!(self.0)
    }
    async fn line(&self, _: &str, _: &str) -> Result<Vec<Landing>> {
        bail!(self.0)
    }
    async fn texts(&self, _: &str, _: &[(&str, &str)]) -> Result<Vec<Option<String>>> {
        bail!(self.0)
    }
    async fn pins(&self, _: &str, _: &str) -> Result<Vec<Pin>> {
        bail!(self.0)
    }
    async fn title(&self, _: &str, _: u64) -> Result<String> {
        bail!(self.0)
    }
}

#[async_trait]
impl Github for Absent {
    async fn tags(&self, _: &str) -> Result<Vec<String>> {
        bail!(self.0)
    }
    async fn tagged(&self, _: &str, _: &str) -> Result<Tagged> {
        bail!(self.0)
    }
    async fn on_main(&self, _: &str, _: &str) -> Result<bool> {
        bail!(self.0)
    }
}
