//! What a release is prepared from: the forge, where changes land, and GitHub, where they
//! are published. The unit reads both through these, so its tests run on a scripted one.

use anyhow::{Result, bail};
use async_trait::async_trait;
use hgl_ai_kit::{Time, way::Check};

use crate::{
    list::Entry,
    published::{IndexFile, Indexed, Page, Sum},
    tap::{Changed, Checked, Pull},
};

/// Something that trying again does not mend, such as a file at the cut that names
/// nothing. Any other error of a read is tried again.
#[derive(Debug)]
pub struct Wrong {
    why: String,
    /// The cause by which `evt.release.stopped` tells it from others, and what that names.
    pub cause: Option<(&'static str, Option<String>)>,
}

impl std::fmt::Display for Wrong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Wrong {}

pub fn wrong(why: impl Into<String>) -> anyhow::Error {
    let why = why.into();
    Wrong { why, cause: None }.into()
}

/// One that a sync can stop at.
pub fn wrong_by(cause: &'static str, of: Option<&str>, why: impl Into<String>) -> anyhow::Error {
    let cause = Some((cause, of.map(str::to_owned)));
    let why = why.into();
    Wrong { why, cause }.into()
}

/// An answer that is no success, with its HTTP status.
#[derive(Debug)]
pub struct Answered {
    pub status: u16,
    pub why: String,
}

impl std::fmt::Display for Answered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Answered {}

/// A write was sent and its answer was not read, so it may have been done: the context of its
/// error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unanswered;

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitHub's answer was not read")
    }
}

/// Where in an act on GitHub's `main` it failed, for what of that act went well before: the
/// context of its error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// Whether it holds the forge's.
    Range,
    Tree,
    Fetch,
    /// It holds no commit of its own.
    Push,
    /// It took the push.
    After,
}

impl At {
    /// What is wrong says so itself.
    pub fn of<T>(self, went: Result<T>) -> Result<T> {
        went.map_err(|e| match e.is::<Wrong>() {
            true => e,
            false => e.context(self),
        })
    }
}

impl std::fmt::Display for At {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Range => "GitHub's main cannot be compared with the forge's",
            Self::Tree => "the tree of GitHub's main cannot be compared",
            Self::Fetch => "GitHub's main cannot be fetched",
            Self::Push => "GitHub's main cannot be pushed",
            Self::After => "GitHub's main cannot be read after the push",
        })
    }
}

/// The forge's repository as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub main: String,
    /// The names of its tags. A release's tag comes here last, so it means "published".
    pub tags: Vec<String>,
}

/// A commit that one side of a sync has and the other does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extra {
    pub commit: String,
    pub tree: String,
    pub at: Time,
    /// Its second parent, with the tree of that.
    pub second: Option<(String, String)>,
}

/// The side that a sync brings up holds a commit of its own, so nothing is pushed there.
/// Only a person can put that right: trying again does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreign {
    pub commit: String,
    pub at: Time,
}

impl std::fmt::Display for Foreign {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the commit {} is on one side only", self.commit)
    }
}

impl std::error::Error for Foreign {}

/// One commit of the first-parent line of `main`: a landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub commit: String,
    pub tree: String,
    /// The second parent of a merge: the head that was merged.
    pub second: Option<String>,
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

    /// The commits that `of` holds and `without` does not, the oldest first. The copy has
    /// both: from [`Forge::look`] and [`Github::take_main`].
    async fn beyond(&self, repo: &str, of: &str, without: &str) -> Result<Vec<Extra>>;

    /// Move the forge's `main` forward from `from` to `commit`: for a repository that
    /// changes on GitHub first.
    async fn push_main(&self, repo: &str, commit: &str, from: &str) -> Result<()>;

    /// The commit under a tag, as [`Self::look`] saw it. `None`: there is no such tag.
    async fn own_tag(&self, repo: &str, tag: &str) -> Result<Option<String>>;

    /// Put the tag of a release on `commit`, which the copy has, where the forge has none of
    /// that name. It is the last thing of a release, since a tag here means "published".
    async fn push_tag(&self, repo: &str, tag: &str, commit: &str) -> Result<()>;
}

/// What a tag stands on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tagged {
    pub commit: String,
    pub tree: String,
    pub parents: Vec<String>,
    /// When the commit was made.
    pub at: Time,
}

/// One run of a workflow at GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRun {
    /// A later one has a higher number.
    pub id: u64,
    /// From 1 on: one more each time that its jobs run again, under the same id.
    pub attempt: u64,
    pub url: String,
    /// `None`: it is not over. An error says how it ended, if not with success.
    pub over: Option<Result<(), String>>,
}

/// An issue or a pull request that somebody outside has open on GitHub. Each text is a
/// stranger's, as GitHub has it: [`crate::intake`] makes it safe to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    pub number: u64,
    pub pull: bool,
    pub title: String,
    pub body: String,
    /// The login. `None`: the account is gone.
    pub by: Option<String>,
    pub at: Time,
    /// Its page, by the settings.
    pub url: String,
}

/// GitHub as a preparation and the intake read it, and a sync and a rehearsal write it.
/// [`crate::github::Client`] is the real one.
#[async_trait]
pub trait Github: Send + Sync {
    /// The names of all tags.
    async fn tags(&self, repo: &str) -> Result<Vec<String>>;

    /// The commit under a tag, through an annotated one too.
    async fn tagged(&self, repo: &str, tag: &str) -> Result<Tagged>;

    /// Whether GitHub's `main` holds the commit.
    async fn on_main(&self, repo: &str, commit: &str) -> Result<bool>;

    /// Whether GitHub's `main` holds `main`, the forge's as [`Forge::look`] saw it, so that a
    /// sync has nothing to do. [`Wrong`]: it holds it and has another tree, or there is no
    /// `main` on GitHub.
    async fn is_synced(&self, repo: &str, main: &str) -> Result<bool>;

    /// Bring GitHub's `main` up to `main`, the forge's as [`Forge::look`] saw it, by one
    /// commit of `by` that has its tree. It gives the commit where GitHub's is then.
    /// [`Foreign`]: GitHub's holds a commit of its own.
    async fn bring_up(&self, repo: &str, main: &str, by: &str) -> Result<String>;

    /// Bring GitHub's `main` into the copy, and say where it is.
    async fn take_main(&self, repo: &str) -> Result<String>;

    /// Put the branch at `commit`, which the copy has: made, or moved forward.
    async fn branch(&self, repo: &str, branch: &str, commit: &str) -> Result<()>;

    /// The newest run of the workflow with this name that was started by hand on the branch, at
    /// `commit`.
    async fn rehearsal(
        &self,
        repo: &str,
        workflow: &str,
        branch: &str,
        commit: &str,
    ) -> Result<Option<WorkflowRun>>;

    /// Start the workflow with this name on the branch, also where it ran there before.
    /// [`Unanswered`]: it may have been started. With any other error it was not.
    async fn rehearse(&self, repo: &str, workflow: &str, branch: &str) -> Result<()>;

    /// What the public opened from `from` on and is open now: all of it, or an error.
    async fn opened(&self, repo: &str, from: Time) -> Result<Vec<Opened>>;

    /// For `health`: whether it can be asked, without asking it.
    fn check(&self) -> Option<Check> {
        None
    }
}

/// GitHub as a release writes it once it was let out (hgl-ai#4355), and the places where what it
/// published is read (hgl-ai#4356), apart from [`Github`], so that nothing before that can tag or
/// publish. A tag is named as the repository has it. [`crate::github::Client`] is the real one.
#[async_trait]
pub trait Publisher: Send + Sync {
    /// The commit under the tag. `None`: there is no such tag.
    async fn tag_at(&self, repo: &str, tag: &str) -> Result<Option<String>>;

    /// Put the tag on `commit`, which the copy has, unless it is there. [`Wrong`]: it is at
    /// another one, and stays there.
    async fn put_tag(&self, repo: &str, tag: &str, commit: &str) -> Result<()>;

    /// Whether the tag has its release page, whatever its title. [`Wrong`]: it is for another
    /// commit, or a draft where the token can see one.
    async fn has_page(&self, repo: &str, tag: &str, commit: &str) -> Result<bool>;

    /// Make the release page of the tag, unless it is there.
    async fn make_page(
        &self,
        repo: &str,
        tag: &str,
        commit: &str,
        title: &str,
        note: &str,
    ) -> Result<()>;

    /// The newest run of the workflow with this name that `event` started for the tag, at
    /// `commit`. One of a branch with the same name is not it.
    async fn run_of(
        &self,
        repo: &str,
        workflow: &str,
        event: &str,
        tag: &str,
        commit: &str,
    ) -> Result<Option<WorkflowRun>>;

    /// Whether GitHub has the run of this number, whatever its list shows.
    async fn has_run(&self, repo: &str, run: u64) -> Result<bool>;

    /// Start the workflow with this name on the tag. [`Unanswered`]: it may have been started.
    /// With any other error it was not. From `until` on nothing is sent, however long what comes
    /// before it takes.
    async fn start_on_tag(
        &self,
        repo: &str,
        workflow: &str,
        tag: &str,
        until: Option<Time>,
    ) -> Result<()>;

    /// Run the failed jobs of a run again. `until` and errors as for [`Self::start_on_tag`].
    async fn rerun_failed(&self, repo: &str, run: u64, until: Option<Time>) -> Result<()>;

    /// Whether what the release publishes can be checked, by the list and the settings. It is
    /// asked before the tag, and asks nobody.
    fn can_check(&self, r: &Entry) -> Result<()>;

    /// The release page of the tag with its files. `None`: none is out.
    async fn released(&self, repo: &str, tag: &str) -> Result<Option<Page>>;

    /// Read a file of a release page whole, by its number.
    async fn file(&self, repo: &str, id: u64) -> Result<Sum>;

    /// What the package index has of a package at a version. `None`: nothing.
    async fn indexed(&self, package: &str, version: &str) -> Result<Option<Indexed>>;

    /// Read a file of the package index whole.
    async fn index_file(&self, file: &IndexFile) -> Result<Sum>;

    /// The page of the plugin at the Marketplace. `None`: it does not have the version.
    async fn marketed(&self, plugin: &str, version: &str) -> Result<Option<String>>;

    /// The pull requests of the tap from this branch of its own to `main` that are open or were
    /// merged.
    async fn pulls(&self, tap: &str, branch: &str) -> Result<Vec<Pull>>;

    /// The files that a pull request changes at its head: all of them, or an error.
    async fn changed(&self, tap: &str, pull: &Pull) -> Result<Vec<Changed>>;

    /// The first commit of a pull request.
    async fn first_commit(&self, tap: &str, number: u64) -> Result<String>;

    /// The text of a file of the tap at a commit, or at `main`. `None`: there is no such file.
    async fn text(&self, tap: &str, path: &str, at: &str) -> Result<Option<String>>;

    /// The runs of the checks at a head.
    async fn checked(&self, tap: &str, head: &str) -> Result<Vec<Checked>>;

    /// Merge the pull request, only at `head`. [`Wrong`]: it is at another one, or closed.
    async fn merge(&self, tap: &str, number: u64, head: &str) -> Result<()>;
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
    async fn beyond(&self, _: &str, _: &str, _: &str) -> Result<Vec<Extra>> {
        bail!(self.0)
    }
    async fn push_main(&self, _: &str, _: &str, _: &str) -> Result<()> {
        bail!(self.0)
    }
    async fn own_tag(&self, _: &str, _: &str) -> Result<Option<String>> {
        bail!(self.0)
    }
    async fn push_tag(&self, _: &str, _: &str, _: &str) -> Result<()> {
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
    async fn is_synced(&self, _: &str, _: &str) -> Result<bool> {
        bail!(self.0)
    }
    async fn bring_up(&self, _: &str, _: &str, _: &str) -> Result<String> {
        bail!(self.0)
    }
    async fn take_main(&self, _: &str) -> Result<String> {
        bail!(self.0)
    }
    async fn branch(&self, _: &str, _: &str, _: &str) -> Result<()> {
        bail!(self.0)
    }
    async fn rehearsal(&self, _: &str, _: &str, _: &str, _: &str) -> Result<Option<WorkflowRun>> {
        bail!(self.0)
    }
    async fn rehearse(&self, _: &str, _: &str, _: &str) -> Result<()> {
        bail!(self.0)
    }
    async fn opened(&self, _: &str, _: Time) -> Result<Vec<Opened>> {
        bail!(self.0)
    }
}
