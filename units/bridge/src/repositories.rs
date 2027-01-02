//! Whether the seats of this host can read the repositories that their turns start from
//! (hgl-ai#6418): those of the context layers in the live rules, and those of
//! `[roles] record_repos`. A turn that cannot goes on without the layer or the record, so
//! health says so.
//!
//! `roles` runs a turn as the bridge's own user, and reads these with that user's Git
//! login. So the bridge asks with the same Git, address and environment. What Git says and
//! the address can hold a credential: neither leaves this file.
use super::*;
use kit::{Check, Clock};
use std::{collections::BTreeSet, path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command, sync::watch};

const NAME: &str = "repositories";
/// Those who read the core layer and the records.
const EVERY: &str = "every seat";
/// Repositories that are asked for at once.
pub(super) const AT_ONCE: usize = 4;
/// Far more than the one line that names a branch.
const MOST_OUTPUT: u64 = 4096;

/// The seats that read a repository, by its name.
type Readers = BTreeMap<String, BTreeSet<String>>;

/// What the live rules name. None until they were read.
#[derive(Clone, Default)]
pub(super) struct Named(Arc<watch::Sender<Option<Readers>>>);

impl Named {
    /// Take the places of the context layers from `rules`.
    pub fn set(&self, rules: &Value) {
        let next = Some(layers(rules));
        self.0.send_if_modified(|named| {
            let new = *named != next;
            if new {
                *named = next;
            }
            new
        });
    }
}

fn layers(rules: &Value) -> Readers {
    let context = &rules["context"];
    let mut readers = Readers::new();
    let mut add = |place: &Value, seats: String| {
        if let Some(repo) = place["repo"].as_str() {
            readers.entry(repo.into()).or_default().insert(seats);
        }
    };
    add(&context["core"], EVERY.into());
    for (role, place) in context["layers"].as_object().into_iter().flatten() {
        // No turn has a worker's role of seat-parts.v1, so nobody reads such a row.
        let unread = matches!(role.as_str(), "impl" | "review" | "debug" | "test" | "pin");
        if !unread && !role.starts_with("review-") {
            add(place, format!("{role} seats"));
        }
    }
    readers
}

/// Of `[roles]` of the host file, what this goes by. `roles` checks the rest.
#[derive(Default, Deserialize)]
struct Roles {
    clone_url: Option<String>,
    #[serde(default)]
    record_repos: Vec<String>,
}

#[derive(Default, Deserialize)]
struct Tree {
    clone_url: Option<String>,
}

/// What health says: all is well, or what is wrong and how to mend it.
type Finding = Result<String, (String, &'static str)>;

const NO_ADDRESS: (&str, &str) = (
    "the host file has no clone_url in [roles] or [tree], so no turn here reads a context \
     layer or a record",
    "set [tree] clone_url in the host file, or [roles] clone_url where it differs",
);

/// The forge's address with `{repo}` in it, and `record_repos`, as `roles` takes them. No
/// error has a text of the file.
fn settings(file: &Path) -> Result<(String, Vec<String>), (String, &'static str)> {
    let unread = |table: &str| {
        (
            format!("[{table}] of the host file cannot be read"),
            "correct the host file: `hgl-ai roles health` says what is wrong",
        )
    };
    let roles: Roles = kit::settings::load_from(file, "roles").map_err(|_| unread("roles"))?;
    let (table, address) = match roles.clone_url {
        Some(url) => ("roles", Some(url)),
        None => {
            let tree: Tree = kit::settings::load_from(file, "tree").map_err(|_| unread("tree"))?;
            ("tree", tree.clone_url)
        }
    };
    let address = address.ok_or_else(|| (NO_ADDRESS.0.to_owned(), NO_ADDRESS.1))?;
    if !address.contains("{repo}") {
        return Err((
            format!("[{table}] clone_url of the host file is not an address with {{repo}}"),
            "correct that clone_url in the host file",
        ));
    }
    if !roles.record_repos.iter().all(|repo| is_name(repo)) {
        return Err((
            "[roles] record_repos is not a list of names of repositories".into(),
            "correct record_repos in the host file",
        ));
    }
    Ok((address, roles.record_repos))
}

/// As the contracts have the name of a repository.
fn is_name(repo: &str) -> bool {
    let plain = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
    repo.len() <= 100
        && repo.bytes().next().is_some_and(plain)
        && repo.bytes().all(|c| plain(c) || c == b'.')
}

#[async_trait::async_trait]
trait Forge: Send + Sync {
    /// Whether the login reads `main` of the repository at `url`.
    async fn reads(&self, url: &str) -> bool;
}

struct Git;

/// What Git is asked for the repository at `url`.
fn words(url: &str) -> [&str; 4] {
    ["ls-remote", "--", url, "refs/heads/main"]
}

/// What a test plays for Git.
struct PlayedGit(PlayedCommand);

#[async_trait::async_trait]
impl Forge for PlayedGit {
    async fn reads(&self, url: &str) -> bool {
        (self.0)("git", &json!(words(url))).is_ok_and(|said| !said.is_empty())
    }
}

/// Ends a Git that is not waited for any more, with the helper that it started for the
/// address.
struct Group(Option<i32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            // SAFETY: kill takes no memory. The group is the child's own, and the child is
            // not reaped yet.
            unsafe { libc::kill(-id, libc::SIGKILL) };
        }
    }
}

#[async_trait::async_trait]
impl Forge for Git {
    async fn reads(&self, url: &str) -> bool {
        let run = async {
            // As `roles` calls it (its git.rs), and outside every repository.
            let mut command = Command::new("git");
            nofile::keep(&mut command);
            let mut child = command
                .args(words(url))
                .current_dir("/")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()?;
            let mut group = Group(child.id().and_then(|id| id.try_into().ok()));
            let mut out = Vec::new();
            let pipe = child.stdout.take().unwrap();
            pipe.take(MOST_OUTPUT).read_to_end(&mut out).await?;
            let status = child.wait().await?;
            group.0 = None;
            // A repository without a main lists nothing, and Git calls that a success.
            std::io::Result::Ok(status.success() && !out.is_empty())
        };
        run.await.unwrap_or(false)
    }
}

/// For health.
#[derive(Clone)]
struct Shown(Arc<watch::Sender<Finding>>);

impl Shown {
    fn new() -> Self {
        Self(Arc::new(watch::Sender::new(Ok("not checked yet".into()))))
    }

    fn set(&self, next: Finding) {
        self.0.send_if_modified(|shown| {
            let new = *shown != next;
            if new {
                if let Err((why, _)) = &next {
                    tracing::warn!("the repositories of the seats here: {why}");
                }
                *shown = next;
            }
            new
        });
    }

    fn check(&self) -> Check {
        match &*self.0.borrow() {
            Ok(detail) => Check::ok(NAME, detail),
            Err((why, fix)) => Check::warn(NAME, why, *fix),
        }
    }
}

/// Dropping it stops the checks.
pub(super) struct Repositories {
    task: tokio::task::JoinHandle<()>,
    shown: Shown,
}

impl Drop for Repositories {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Repositories {
    pub fn start(
        clock: Arc<dyn Clock>,
        host: &str,
        file: Option<PathBuf>,
        named: &Named,
        tuning: &tuning::Shown,
        played: Option<PlayedCommand>,
    ) -> Self {
        let forge: Arc<dyn Forge> = match played {
            Some(played) => Arc::new(PlayedGit(played)),
            None => Arc::new(Git),
        };
        Self::of(clock, host, file, named, tuning, forge)
    }

    fn of(
        clock: Arc<dyn Clock>,
        host: &str,
        file: Option<PathBuf>,
        named: &Named,
        tuning: &tuning::Shown,
        forge: Arc<dyn Forge>,
    ) -> Self {
        let shown = Shown::new();
        let Some(file) = file else {
            // A test's bridge: the program always has the path of one.
            shown.set(Ok("no host file".into()));
            let task = tokio::spawn(async {});
            return Self { task, shown };
        };
        let checker = Checker {
            clock,
            host: host.into(),
            file,
            forge,
            shown: shown.clone(),
        };
        let task = tokio::spawn(checker.run(named.0.subscribe(), tuning.follow()));
        Self { task, shown }
    }

    pub fn check(&self) -> Check {
        self.shown.check()
    }
}

struct Checker {
    clock: Arc<dyn Clock>,
    host: String,
    file: PathBuf,
    forge: Arc<dyn Forge>,
    shown: Shown,
}

impl Checker {
    /// The host file is read at each beat. The forge is asked where that or the rules
    /// changed what is to be read, and else every `repositories_every_s`.
    async fn run(
        self,
        mut named: watch::Receiver<Option<Readers>>,
        tuning: watch::Receiver<tuning::Effective>,
    ) {
        let mut last: Option<(Time, String, Readers)> = None;
        loop {
            let (figures, at_once) = {
                let current = tuning.borrow();
                (current.0, current.2.repositories_at_once)
            };
            let layers = named.borrow_and_update().clone();
            match (settings(&self.file), layers) {
                (Err(wrong), _) => {
                    last = None;
                    self.shown.set(Err(wrong));
                }
                // Which layers there are is not known yet.
                (Ok(_), None) => self.shown.set(Ok("the rules are not read yet".into())),
                (Ok((address, records)), Some(mut readers)) => {
                    for repo in records {
                        readers.entry(repo).or_default().insert(EVERY.into());
                    }
                    let now = self.clock.now();
                    let every = chrono::Duration::seconds(figures.repositories_every_s.into());
                    let stands = last.as_ref().is_some_and(|(at, url, of)| {
                        now < *at + every && *url == address && *of == readers
                    });
                    if !stands {
                        let found = self.look(&address, &readers, figures, at_once).await;
                        self.shown.set(found);
                        last = Some((now, address, readers));
                    }
                }
            }
            let next = self.clock.now() + tuning::beat();
            tokio::select! {
                biased;
                () = self.clock.until(next) => {}
                changed = named.changed() => if changed.is_err() {
                    return;
                },
            }
        }
    }

    async fn look(
        &self,
        address: &str,
        readers: &Readers,
        tuning: Tuning,
        at_once: usize,
    ) -> Finding {
        let wait_s = tuning.repositories_wait_s;
        let asks = readers.iter().map(|(repo, seats)| {
            let (forge, clock) = (self.forge.clone(), self.clock.clone());
            let url = address.replace("{repo}", repo);
            let of = format!("{repo} ({})", shown_seats(seats));
            async move {
                let until = clock.now() + chrono::Duration::seconds(wait_s.into());
                tokio::select! {
                    biased;
                    reads = forge.reads(&url) => (!reads).then_some(of),
                    () = clock.until(until) => Some(format!("{of}: no answer in {wait_s} s")),
                }
            }
        });
        // A list of its own first: the stream then borrows nothing of `readers`.
        let asks: Vec<_> = asks.collect();
        let unread: Vec<String> = futures::stream::iter(asks)
            .buffered(at_once)
            .filter_map(std::future::ready)
            .collect()
            .await;
        let every_s = tuning.repositories_every_s;
        if unread.is_empty() {
            let n = readers.len();
            return Ok(format!(
                "the seats' Git login reads main of all {n} that the rules and [roles] name,                  asked every {every_s} s"
            ));
        }
        Err((
            format!(
                "the Git login of the seats on {} cannot read main of {}, asked every {every_s} s",
                self.host,
                unread.join(", ")
            ),
            "give the Git login of the bridge's user read access to each, or correct its place \
             in the rules or in [roles] of the host file",
        ))
    }
}

/// The roles add nothing where every seat reads it.
fn shown_seats(seats: &BTreeSet<String>) -> String {
    if seats.contains(EVERY) {
        return EVERY.into();
    }
    seats.iter().cloned().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests;
