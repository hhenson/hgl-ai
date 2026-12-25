//! What is new since the last release, which commit is released, and the words for both.
//! Nothing here writes.

use std::fmt::Write as _;

use anyhow::{Context as _, Result};
use hgl_ai_kit::hub::is_head;

use crate::{
    figures::Figures,
    list::{Cut, Entry, How, List, Names, Next, Scheme, Source},
    prepare::Stands,
    redact::line,
    run::{Change, Need, Run, Since},
    sources::{Forge, Github, Landing, Pin, Seen, Tagged, wrong, wrong_by},
    way::BASE,
};

/// The last release: the highest tag on GitHub that was not abandoned.
#[derive(Clone, Debug)]
pub struct Last {
    pub version: String,
    pub since: Since,
    pub at: hgl_ai_kit::Time,
    /// Its place on the forge's line. v2 tagged a sync commit that only GitHub has: that
    /// stands for the landing that it brought there.
    base: usize,
}

/// One repository as it is now.
pub struct View {
    pub seen: Seen,
    /// The first-parent line of `main`, the oldest first. Its last one is `main`.
    pub line: Vec<Landing>,
    pub last: Option<Last>,
    /// Each version that has a tag, there or here.
    pub tagged: Vec<String>,
}

pub fn scheme(r: &Entry) -> Result<Scheme> {
    r.how
        .counted()
        .ok_or_else(|| wrong("its versions are a script's, which the unit does not count"))
}

/// It is not known which landing GitHub's tag stands for: the context of that error.
#[derive(Debug)]
pub struct Unknown {
    repo: String,
    tag: String,
    why: String,
}

impl std::fmt::Display for Unknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl Unknown {
    /// The operator's way past it. COMMIT is for a person to find.
    pub fn command(&self) -> String {
        let Self { repo, tag, .. } = self;
        format!("hgl-ai release override {BASE} {repo} COMMIT {tag} --reason REASON")
    }

    fn error(self) -> anyhow::Error {
        let (repo, command) = (&self.repo, self.command());
        let way = format!("`{command}` says it, while {repo} has no open run");
        wrong(way).context(self)
    }
}

/// How it is known which landing the last tag stands for.
#[derive(Clone, Copy, Debug)]
pub enum From<'a> {
    /// By the tag itself, and only where that does not say it by the operator's word.
    Tag(Option<&'a Stands>),
    /// By the open run, which has it fixed.
    Fixed(&'a Stands),
}

/// The two sides as they were read.
struct Sides {
    /// The names of GitHub's tags.
    public: Vec<String>,
    seen: Seen,
    line: Vec<Landing>,
    last: Option<Tag>,
}

/// A release's tag on GitHub.
struct Tag {
    version: String,
    tag: String,
    on: Tagged,
}

/// Read the repository. `since` is the tag that a run started from; without one the last
/// tag is looked for, past the `abandoned` numbers: those were never released.
pub async fn view(
    forge: &dyn Forge,
    github: &dyn Github,
    r: &Entry,
    since: Option<&str>,
    abandoned: &[String],
    from: From<'_>,
) -> Result<View> {
    let sides = read(forge, github, r, since, abandoned).await?;
    let Sides {
        public,
        seen,
        line,
        last,
    } = sides;
    let last = match last {
        None => None,
        Some(Tag { version, tag, on }) => {
            let place = |commit: &str| line.iter().position(|l| l.commit == commit);
            let base = match from {
                From::Fixed(own) if own.on != on.commit => {
                    return Err(wrong(format!(
                        "GitHub's tag {tag} was on {} when the run started, and is on {} now",
                        own.on, on.commit
                    )));
                }
                From::Fixed(own) => place(&own.commit).ok_or_else(|| {
                    wrong(format!(
                        "the forge's main has no landing {} any more, which the run counts from",
                        own.commit
                    ))
                })?,
                From::Tag(said) => match base(&line, &tag, &on) {
                    Ok(at) => at,
                    Err(why) => {
                        let said = said.filter(|s| s.tag == tag && s.on == on.commit);
                        let at = said.and_then(|s| place(&s.commit));
                        at.ok_or_else(|| {
                            let (repo, tag) = (r.repo.clone(), tag.clone());
                            Unknown { repo, tag, why }.error()
                        })?
                    }
                },
            };
            Some(Last {
                version,
                since: Since {
                    tag,
                    commit: on.commit,
                },
                at: on.at,
                base,
            })
        }
    };
    let tagged = public.iter().chain(&seen.tags);
    let tagged = tagged.filter_map(|tag| r.how.version_of(tag).map(str::to_owned));
    let tagged = tagged.collect();
    Ok(View {
        seen,
        line,
        last,
        tagged,
    })
}

/// Whether the operator can say that GitHub's last tag, `tag`, stands for `commit`: the commit
/// that the tag is on, or why not.
pub async fn on(
    forge: &dyn Forge,
    github: &dyn Github,
    r: &Entry,
    abandoned: &[String],
    tag: &str,
    commit: &str,
) -> Result<Result<String, String>> {
    let repo = &r.repo;
    let Sides { line, last, .. } = read(forge, github, r, None, abandoned).await?;
    let Some(last) = last else {
        return Ok(Err(format!("GitHub has no release tag of {repo}")));
    };
    if last.tag != tag {
        let last = last.tag;
        return Ok(Err(format!(
            "GitHub's last tag of {repo} is {last}, not {tag}"
        )));
    }
    if let Ok(at) = base(&line, tag, &last.on) {
        let own = &line[at].commit;
        return Ok(Err(format!(
            "GitHub's tag {tag} itself says that it stands for the landing {own}"
        )));
    }
    if !line.iter().any(|l| l.commit == commit) {
        return Ok(Err(format!(
            "{commit} is no landing of the forge's main of {repo}"
        )));
    }
    Ok(Ok(last.on.commit))
}

async fn read(
    forge: &dyn Forge,
    github: &dyn Github,
    r: &Entry,
    since: Option<&str>,
    abandoned: &[String],
) -> Result<Sides> {
    let scheme = scheme(r)?;
    let public = github
        .tags(&r.repo)
        .await
        .context("GitHub's tags cannot be read")?;
    let seen = forge
        .look(&r.repo)
        .await
        .context("the forge cannot be read")?;
    let line = forge.line(&r.repo, &seen.main).await?;
    let version_of = |tag: &str| r.how.version_of(tag).map(str::to_owned);
    let version = match since {
        Some(tag) => version_of(tag),
        None => {
            let released = public.iter().filter_map(|tag| r.how.version_of(tag));
            let released = released.filter(|v| !abandoned.iter().any(|a| a == v));
            scheme.last(released).map(str::to_owned)
        }
    };
    let last = match version {
        None => None,
        Some(version) => {
            let tag = r.how.tag_of(&version);
            let on = github
                .tagged(&r.repo, &tag)
                .await
                .with_context(|| format!("GitHub's tag {tag} cannot be read"))?;
            Some(Tag { version, tag, on })
        }
    };
    Ok(Sides {
        public,
        seen,
        line,
        last,
    })
}

/// The landing that a tag of GitHub stands for: its commit, or the second parent of a sync
/// commit, which is the forge's side and has its tree. The first is what GitHub had before,
/// and says nothing. A tree alone can be of several landings, as after a revert. None of
/// those is guessed: what is taken for released is never reviewed. An error says why it is not
/// known.
fn base(line: &[Landing], tag: &str, on: &Tagged) -> Result<usize, String> {
    if let Some(at) = line.iter().position(|l| l.commit == on.commit) {
        return Ok(at);
    }
    let like = line.iter().enumerate().filter(|(_, l)| l.tree == on.tree);
    let like: Vec<_> = like.collect();
    let parent = on.parents.get(1);
    let parent = like.iter().find(|(_, l)| Some(&l.commit) == parent);
    match (parent, &like[..]) {
        (Some((at, _)), _) | (None, [(at, _)]) => Ok(*at),
        (None, []) => Err(format!(
            "GitHub's tag {tag} is at a commit that the forge's main never had, and no landing has \
             its tree: which one was released is not known"
        )),
        (None, several) => {
            let (n, first) = (several.len(), &several[0].1.commit);
            Err(format!(
                "GitHub's tag {tag} is at a commit of its own, and {n} landings of the forge's \
                 main have its tree, the first {first}: which one was released is not known"
            ))
        }
    }
}

impl View {
    pub fn version(&self) -> Option<&str> {
        self.last.as_ref().map(|l| l.version.as_str())
    }

    /// The first landing after the last release.
    fn from(&self) -> usize {
        self.last.as_ref().map_or(0, |l| l.base + 1)
    }

    /// What the last tag stands for.
    pub fn stands(&self) -> Option<Stands> {
        let last = self.last.as_ref()?;
        Some(Stands {
            tag: last.since.tag.clone(),
            on: last.since.commit.clone(),
            commit: self.line[last.base].commit.clone(),
        })
    }

    /// The first landing after the last release, where there is one.
    pub fn next(&self) -> Option<&Landing> {
        self.line.get(self.from())
    }

    /// The landings after the last release, up to `cut` and with it.
    pub fn up_to(&self, cut: usize) -> &[Landing] {
        self.line.get(self.from()..=cut).unwrap_or_default()
    }

    /// What is out: the line up to the last release.
    pub fn released(&self) -> &[Landing] {
        &self.line[..self.from()]
    }

    /// Whether something landed since. A release that is cut before its version landing
    /// leaves that landing behind it: alone it is not new.
    pub async fn is_new(&self, forge: &dyn Forge, r: &Entry) -> Result<bool> {
        let new = &self.line[self.from()..];
        let (Cut::BeforeVersionLanding, Some(last), [only]) = (r.cut, &self.last, new) else {
            return Ok(!new.is_empty());
        };
        let at = [&self.line[last.base], only];
        let versions = first_file(forge, r, &at).await?;
        Ok(versions[0] == versions[1])
    }

    /// The version that `main` holds, where files hold it.
    pub async fn held(&self, forge: &dyn Forge, r: &Entry) -> Result<String> {
        let main = self.line.last().context("main has no commit")?;
        let held = first_file(forge, r, &[main]).await?.remove(0);
        held.ok_or_else(|| {
            let files = r.how.files();
            let file = files.first().copied().unwrap_or("the version file");
            wrong(format!("main has no version that can be read in {file}"))
        })
    }

    /// The version that has landed and is to be released, with the place of its cut on the
    /// line. `None`: it has not landed, or not whole. `after`: the place that a new cut has
    /// to be at or after, and the first one there counts.
    pub async fn landed(
        &self,
        forge: &dyn Forge,
        r: &Entry,
        abandoned: &[String],
        after: Option<usize>,
    ) -> Result<Option<(String, usize)>> {
        let scheme = scheme(r)?;
        let free = |v: &str| scheme.after(self.version(), v) && !abandoned.iter().any(|a| a == v);
        // The change before the first new one is read too, to see what that one changed.
        let from = self.from().saturating_sub(1);
        let line: Vec<&Landing> = self.line[from..].iter().collect();
        let versions = first_file(forge, r, &line).await?;
        let min = after.unwrap_or_default();
        if r.cut == Cut::BeforeVersionLanding {
            let mut places: Vec<_> = (1..line.len()).filter(|at| from + at > min).collect();
            if after.is_none() {
                places.reverse();
            }
            for at in places {
                let (Some(version), Some(next)) = (&versions[at - 1], &versions[at]) else {
                    continue;
                };
                // Where the number was only changed, its note went with it.
                if free(version)
                    && scheme.after(Some(version), next)
                    && whole(forge, r, &line[at - 1].commit, version).await?
                    && has_note(forge, r, &line[at].commit, version).await?
                {
                    return Ok(Some((version.clone(), from + at - 1)));
                }
            }
            return Ok(None);
        }
        let Some(Some(version)) = versions.last().filter(|v| v.as_deref().is_some_and(free)) else {
            return Ok(None);
        };
        let same = versions.iter().rev();
        let same = same.take_while(|v| v.as_ref() == Some(version)).count();
        for (at, landing) in line.iter().enumerate().skip(line.len() - same) {
            if from + at >= min && whole(forge, r, &landing.commit, version).await? {
                return Ok(Some((version.clone(), from + at)));
            }
        }
        Ok(None)
    }
}

/// The version in the first version file at each commit. `None`: it cannot be read there.
async fn first_file(forge: &dyn Forge, r: &Entry, at: &[&Landing]) -> Result<Vec<Option<String>>> {
    let files = r.how.files();
    let file = files
        .first()
        .ok_or_else(|| wrong("the list names no version file"))?;
    let asked: Vec<_> = at.iter().map(|l| (l.commit.as_str(), *file)).collect();
    let texts = forge.texts(&r.repo, &asked).await?;
    let read = |text: Option<String>| r.how.read(0, &text?).ok();
    Ok(texts.into_iter().map(read).collect())
}

/// Whether every version file at the commit has the version, and its note is there.
async fn whole(forge: &dyn Forge, r: &Entry, commit: &str, version: &str) -> Result<bool> {
    let files = r.how.files();
    let asked: Vec<_> = files.iter().map(|file| (commit, *file)).collect();
    let texts = forge.texts(&r.repo, &asked).await?;
    let same = |(at, text): (usize, &Option<String>)| {
        let text = text.as_deref();
        text.is_some_and(|text| r.how.read(at, text).is_ok_and(|v| v == version))
    };
    Ok(texts.iter().enumerate().all(same) && has_note(forge, r, commit, version).await?)
}

async fn has_note(forge: &dyn Forge, r: &Entry, commit: &str, version: &str) -> Result<bool> {
    let Some(path) = note_path(r, version) else {
        return Ok(true);
    };
    let texts = forge.texts(&r.repo, &[(commit, &path)]).await?;
    let text = texts.into_iter().next().flatten();
    Ok(text.is_some_and(|text| !text.trim().is_empty()))
}

fn note_path(r: &Entry, version: &str) -> Option<String> {
    Some(r.note.as_ref()?.replace("{version}", version))
}

/// The landings by their headlines. `known` has those that were read before.
pub async fn changes(
    forge: &dyn Forge,
    repo: &str,
    landings: &[Landing],
    known: &[Change],
    figures: &Figures,
) -> Result<Vec<Change>> {
    if landings.len() > figures.max_changes {
        return Err(wrong(format!(
            "{} landings are more than max_changes of [release.prepare], {}",
            landings.len(),
            figures.max_changes
        )));
    }
    let mut changes = Vec::new();
    for landing in landings {
        if let Some(change) = known.iter().find(|c| c.commit == landing.commit) {
            changes.push(change.clone());
            continue;
        }
        let (title, pr) = headline(&landing.subject);
        let title = match (title, pr) {
            (Some(title), _) => title.to_owned(),
            (None, Some(pr)) => forge
                .title(repo, pr)
                .await
                .with_context(|| format!("the title of {repo}#{pr} cannot be read"))?,
            (None, None) => String::new(),
        };
        let mut title = line(title.trim());
        if title.chars().count() > figures.max_title {
            title = title.chars().take(figures.max_title - 1).collect();
            title.push('…');
        }
        changes.push(Change {
            commit: landing.commit.clone(),
            pr,
            title,
        });
    }
    Ok(changes)
}

/// The words of a landing's subject, and its pull request. v3's lander writes only
/// `Merge pull request #N`: the words are then the pull request's title.
pub(crate) fn headline(subject: &str) -> (Option<&str>, Option<u64>) {
    if let Some(rest) = subject.strip_prefix("Merge pull request #") {
        let number = rest.split(' ').next().and_then(|n| n.parse().ok());
        if number.is_some() {
            return (None, number);
        }
    }
    let numbered = subject
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" (#"))
        .and_then(|(title, n)| Some((title, n.parse().ok()?)));
    match numbered {
        Some((title, pr)) => (Some(title), Some(pr)),
        None => (Some(subject), None),
    }
}

/// The note, as the owner is shown it: the file at the cut, or the headlines.
pub async fn note(
    forge: &dyn Forge,
    r: &Entry,
    commit: &str,
    version: &str,
    changes: &[Change],
    figures: &Figures,
) -> Result<String> {
    let note = match note_path(r, version) {
        Some(path) => {
            let texts = forge.texts(&r.repo, &[(commit, &path)]).await?;
            let text = texts.into_iter().next().flatten();
            text.ok_or_else(|| wrong(format!("the cut has no note {path}")))?
        }
        None => {
            let mut note = format!("## {version}\n\n");
            for change in changes {
                writeln!(note, "- {}", change.title).unwrap();
            }
            note
        }
    };
    if note.len() > figures.max_note_bytes {
        return Err(wrong(format!(
            "the note has {} bytes, more than max_note_bytes of [release.prepare], {}",
            note.len(),
            figures.max_note_bytes
        )));
    }
    Ok(note)
}

/// What the cut needs first: what the listed files name, then the submodules. A submodule
/// of a repository that the list does not have is another's, and GitHub has it.
pub async fn needs(forge: &dyn Forge, list: &List, r: &Entry, commit: &str) -> Result<Vec<Need>> {
    let mut needs: Vec<Need> = Vec::new();
    let mut add = |repo: &str, names: Names, value: &str| {
        let need = Need {
            repo: repo.to_owned(),
            names,
            value: value.to_owned(),
            met: false,
        };
        if !needs.contains(&need) {
            needs.push(need);
        }
    };
    let asked: Vec<_> = r.needs.iter().map(|n| (commit, n.path.as_str())).collect();
    let texts = forge.texts(&r.repo, &asked).await?;
    for (need, text) in r.needs.iter().zip(texts) {
        let named = text.and_then(|text| match &need.key {
            None => Some(text.trim().to_owned()),
            Some(key) => {
                let table: toml::Value = text.parse().ok()?;
                let mut keys = key.split('.');
                let value = keys.try_fold(&table, |at, key| at.get(key))?;
                Some(value.as_str()?.trim().to_owned())
            }
        });
        let value = named.as_deref().and_then(|value| match need.names {
            Names::Commit => is_head(value).then_some(value),
            Names::Release => {
                let how = &list.release(&need.repo)?.how;
                let version = how.version_of(value).unwrap_or(value);
                how.counted()?.parts(version).map(|_| version)
            }
        });
        let value = value.ok_or_else(|| {
            let what = match need.names {
                Names::Release => "release",
                Names::Commit => "commit",
            };
            wrong(format!(
                "{} at the cut names no {what} of {}",
                need.path, need.repo
            ))
        })?;
        add(&need.repo, need.names, value);
    }
    for (repo, commit) in pins(forge, list, &r.repo, commit).await? {
        add(&repo, Names::Commit, &commit);
    }
    Ok(needs)
}

/// The submodules of `repo` at `commit` that are repositories of the list, each with the
/// commit that is pinned.
pub async fn pins(
    forge: &dyn Forge,
    list: &List,
    repo: &str,
    commit: &str,
) -> Result<Vec<(String, String)>> {
    listed(list, commit, &forge.pins(repo, commit).await?)
}

/// Of `all` pins of a commit, those of a repository in the list.
pub fn listed(list: &List, commit: &str, all: &[Pin]) -> Result<Vec<(String, String)>> {
    let mut pins = Vec::new();
    for pin in all {
        let url = pin.url.as_deref().ok_or_else(|| {
            let path = line(&pin.path);
            let why = format!("the submodule {path} at {commit} has no URL in .gitmodules");
            wrong_by("submodule", Some(&path), why)
        })?;
        let name = url.trim_end_matches('/').rsplit(['/', ':']).next();
        let name = name.unwrap_or_default();
        let name = name.strip_suffix(".git").unwrap_or(name);
        if list.release(name).is_some() || list.synced(name).is_some() {
            pins.push((name.to_owned(), pin.commit.clone()));
        }
    }
    Ok(pins)
}

/// Whether a need is met. A release is out once the forge has its tag, which it gets last.
pub async fn met(forge: &dyn Forge, github: &dyn Github, list: &List, need: &Need) -> Result<bool> {
    match need.names {
        Names::Commit => github
            .on_main(&need.repo, &need.value)
            .await
            .with_context(|| format!("GitHub's main of {} cannot be read", need.repo)),
        Names::Release => {
            let Some(needed) = list.release(&need.repo) else {
                return Ok(false);
            };
            let seen = forge
                .look(&need.repo)
                .await
                .with_context(|| format!("the forge's {} cannot be read", need.repo))?;
            Ok(seen.tags.contains(&needed.how.tag_of(&need.value)))
        }
    }
}

/// What has to land after a mend so that a new cut has it, in the words of a stop. `None`: the
/// next cut is `main` as it is. By a version file it is where the version landed, so the same
/// version gives the same cut again.
pub fn moves(r: &Entry) -> Option<String> {
    let files = r.how.files();
    let file = files.first().filter(|_| r.how.next() == Next::File)?;
    Some(match r.cut {
        Cut::BeforeVersionLanding => format!(
            ", and after it a landing that sets the next version in {file}, since the cut is just \
             before that"
        ),
        Cut::Main | Cut::VersionLanding => format!(
            ", with or before a landing that sets a new version in {file}, since the cut is where \
             the version landed"
        ),
    })
}

/// The issue that asks an author for the version: title and body. Both are from the run and
/// the list alone, so that asking again after a restart is the same write.
pub fn issue(r: &Entry, run: &Run, version: &str) -> (String, String) {
    let repo = &r.repo;
    let note = note_path(r, version);
    let title = match note {
        Some(_) => format!("Release {version}: land the version and its note"),
        None => format!("Release {version}: land the version"),
    };
    let files: Vec<String> = match &r.how {
        How::Sources(release) => release
            .version
            .sources
            .iter()
            .map(|source| match source {
                Source::CargoLock { path, packages } => {
                    format!("`{path}`, for the {} workspace packages", packages.len())
                }
                Source::TomlKey { path, key } => format!("`{path}`, key `{key}`"),
                other => format!("`{}`", other.path()),
            })
            .collect(),
        How::Adapter(_) => r.how.files().iter().map(|f| format!("`{f}`")).collect(),
    };
    let files = files.join("; ");
    let mut body =
        format!("The release unit prepares {repo} {version} and waits for its version.\n\n");
    match r.cut {
        Cut::BeforeVersionLanding => {
            writeln!(body, "Wanted, on `main` in this order:\n").unwrap();
            writeln!(body, "1. {version} in {files}{}.", with_note(&note)).unwrap();
            writeln!(
                body,
                "2. A change that sets the version after {version} there and keeps the note. \
                 The commit just before it is released as {version}."
            )
            .unwrap();
        }
        Cut::Main | Cut::VersionLanding => {
            writeln!(
                body,
                "Wanted, in one change: {version} in {files}{}. That landing is what is released.",
                with_note(&note)
            )
            .unwrap();
        }
    }
    let after = match &run.since {
        Some(since) => format!(" after {}", since.tag),
        None => String::new(),
    };
    writeln!(
        body,
        "\nThe unit goes on by itself once this has landed. It takes the number that lands, so \
         another free one{after} will do. To give it up: `hgl-ai release withdraw {repo}`."
    )
    .unwrap();
    if let Some(since) = &run.since {
        writeln!(body, "\nNew since {}:\n", since.tag).unwrap();
        for change in &run.changes {
            // A name in a headline is not to be notified.
            let title = change.title.replace('@', "@<!-- -->");
            match change.pr {
                Some(pr) => writeln!(body, "- {title} (#{pr})").unwrap(),
                None => writeln!(body, "- {title}").unwrap(),
            }
        }
    }
    (title, body)
}

fn with_note(note: &Option<String>) -> String {
    match note {
        Some(path) => format!(", and the release note `{path}`"),
        None => String::new(),
    }
}
