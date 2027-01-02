use hgl_ai_kit::clock::{Clock, UtcClock, utc_stamp};
use hgl_ai_kit::redact;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

mod act;
mod ask;
mod bare;
mod base;
mod child;
pub mod client;
mod close;
mod debug;
mod deputy;
mod distil;
mod elsewhere;
mod endpoint;
mod escalate;
mod git;
mod git_patch;
mod groups;
pub mod health;
#[cfg(test)]
#[path = "../tests/support/inputs.rs"]
mod inputs;
mod issue;
mod job;
mod launch;
mod limits;
mod lines;
mod links;
mod main_failure;
mod mend;
mod merge_again;
mod merge_loss;
mod note_checks;
mod note_send;
mod open;
mod owner_ways;
mod pin;
mod place;
mod prepared;
mod programs;
mod prompt;
mod record;
mod relay;
mod replies;
mod review;
mod run_build;
mod run_lock;
mod said;
#[cfg(test)]
mod scripted;
#[cfg(test)]
#[path = "../tests/support/service.rs"]
mod service;
mod soft_limit;
mod standing;
mod target;
mod test_writer;
mod texts;
mod triage;
mod turn;
mod unknown;
mod way;
pub mod work;
pub use git::Git;

fn utc_now_stamp() -> String {
    utc_stamp(UtcClock.now())
}

fn check_head(head: &str) -> Result<()> {
    if head.len() == 40
        && head
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(TreeError::Invalid("expected a full commit id".into()))
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct TaskFile {
    pub repo: String,
    pub issue: u64,
    pub start: String,
    pub branch: Option<String>,
    pub local_branch: Option<String>,
    #[serde(default)]
    pub review: bool,
}

impl TaskFile {
    fn local(&self) -> Option<&str> {
        self.local_branch.as_deref().or(self.branch.as_deref())
    }
}

type UnitCache = std::sync::Arc<std::sync::Mutex<Option<(String, Vec<String>)>>>;

#[derive(Debug, Clone)]
pub struct Trees {
    units: UnitCache,
    git: git::TreeGit,
    checkout: PathBuf,
}

impl Trees {
    pub fn new(checkout: PathBuf, git: Git) -> Self {
        Self {
            checkout,
            units: Default::default(),
            git: git::TreeGit {
                git,
                stop: child::Stop::new(&Env::new()),
                answer: Some(&limits::FORGE_ANSWER),
            },
        }
    }
    fn rev(&self, cwd: &Path, rev: impl AsRef<OsStr>) -> Result<String> {
        let mut commit = rev.as_ref().to_os_string();
        commit.push("^{commit}");
        Ok(self
            .git
            .run(
                cwd,
                [OsStr::new("rev-parse"), OsStr::new("--verify"), &commit],
            )?
            .trim()
            .to_string())
    }
}
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    #[error("{0}")]
    Invalid(String),
    /// Another git holds the checkout, and a journaled commit waits for its end.
    #[error("{0}")]
    Busy(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("git {args} failed ({code:?}): {stderr}")]
    Git {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
}
impl TreeError {
    pub fn io(path: &Path, source: std::io::Error) -> Self {
        TreeError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, TreeError>;
fn nul_paths(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|p| !p.is_empty())
}
fn git_dir(src: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(src.join(".git")).ok()?;
    let p = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if p.is_absolute() { p } else { src.join(p) })
}
/// Read `p` as a regular file: never through a symlink, never waiting on a FIFO, whole up
/// to 1 MiB.
pub(crate) fn read_regular(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    const MAX_BYTES: u64 = 1 << 20;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts.open(p)?;
    let metadata = f.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    if metadata.len() > MAX_BYTES {
        return Err(std::io::Error::other(format!(
            "file has {} bytes, over {MAX_BYTES}",
            metadata.len()
        )));
    }
    let mut bytes = Vec::new();
    (&f).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        let size = f.metadata()?.len().max(bytes.len() as u64);
        return Err(std::io::Error::other(format!(
            "file has {size} bytes, over {MAX_BYTES}"
        )));
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(all(test, feature = "integration"))]
pub mod testing {
    use std::path::{Path, PathBuf};

    use crate::Git;

    pub const IDENTITY: [&str; 6] = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ];

    /// A git runner isolated from the user's configuration, with its empty config in `dir`.
    pub fn git(dir: &Path) -> Git {
        let cfg = dir.join("gitconfig");
        std::fs::write(&cfg, "").unwrap();
        Git::isolated(&cfg)
    }

    /// `<dir>/<repo>.git` (bare, branch `main` with one commit) and its seed checkout `<dir>/<repo>-seed`.
    pub fn remote(git: &Git, dir: &Path, repo: &str) -> (PathBuf, PathBuf) {
        let bare = dir.join(format!("{repo}.git"));
        let seed = dir.join(format!("{repo}-seed"));
        std::fs::create_dir_all(&bare).unwrap();
        git.run(&bare, ["init", "--quiet", "--bare", "-b", "main"])
            .unwrap();
        git.run(
            dir,
            [
                "clone".as_ref(),
                "--quiet".as_ref(),
                bare.as_os_str(),
                seed.as_os_str(),
            ],
        )
        .unwrap();
        git.run(&seed, ["checkout", "--quiet", "-b", "main"])
            .unwrap();
        commit(git, &seed, "README", "hello\n", "initial");
        git.run(&seed, ["push", "--quiet", "origin", "main"])
            .unwrap();
        (bare, seed)
    }

    /// Write `file` and commit it in `repo`; returns the new HEAD.
    pub fn commit(git: &Git, repo: &Path, file: &str, text: &str, msg: &str) -> String {
        std::fs::write(repo.join(file), text).unwrap();
        git.run(repo, ["add", file]).unwrap();
        let mut args = IDENTITY.to_vec();
        args.extend(["commit", "--quiet", "-m", msg]);
        git.run(repo, args).unwrap();
        git.run(repo, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }
}

type Env = std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>;

#[derive(Default)]
pub struct Roles<'a> {
    pub env: Env,
    /// Supply the descriptor of a live control pipe. In-memory readers
    /// and regular files need no readiness notification.
    pub input_fd: Option<std::os::fd::BorrowedFd<'a>>,
}

fn parse_turn(
    request: &serde_json::Value,
) -> anyhow::Result<(Option<close::Closing>, Option<job::Job>)> {
    replies::check_matches(request)?;
    // A worker's closing note never reaches a model's turn.
    if close::is_closing(request) {
        Ok((Some(close::Closing::parse(request)?), None))
    } else {
        Ok((None, Some(job::Job::parse(request)?)))
    }
}

impl hgl_ai_kit::command::Command for Roles<'_> {
    fn unit(&self) -> &str {
        "roles"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, ctx: &hgl_ai_kit::command::Ctx) -> Vec<hgl_ai_kit::way::Check> {
        let env = if ctx.env.is_empty() {
            &self.env
        } else {
            &ctx.env
        };
        health::checks(env, ctx.host_file.as_deref())
    }
    fn words(&self, id: &str) -> Vec<String> {
        match id {
            "cmd.roles.follow.v1" | "cmd.roles.follow-check.v1" => vec!["roles".into()],
            "cmd.roles.turn.v3" | "cmd.roles.turn.v5" => vec!["roles".into(), "turn".into()],
            "cmd.roles.note-send.v1" => vec!["note".into(), "send".into()],
            "cmd.roles.ask.v1" => vec!["ask".into()],
            "cmd.roles.ask-reply.v1" => vec!["ask".into(), "reply".into()],
            "cmd.roles.ask-withdraw.v1" => vec!["ask".into(), "withdraw".into()],
            "cmd.roles.act.v1" => vec!["act".into()],
            "cmd.roles.issue.v1" => vec!["issue".into(), "new".into()],
            _ => vec![],
        }
    }
    fn run(&self, ctx: &hgl_ai_kit::command::Ctx) -> anyhow::Result<hgl_ai_kit::command::Done> {
        self.run_with_io(ctx, &mut std::io::empty(), &mut std::io::stdout())
    }
    fn run_with_io(
        &self,
        ctx: &hgl_ai_kit::command::Ctx,
        input: &mut dyn std::io::BufRead,
        out: &mut dyn std::io::Write,
    ) -> anyhow::Result<hgl_ai_kit::command::Done> {
        if let Some(done) = health::try_run(self, ctx) {
            return done;
        }
        let env = if ctx.env.is_empty() {
            &self.env
        } else {
            &ctx.env
        };
        use anyhow::Context;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let args = ctx.args.as_slice();
        let (words, bound) = match args.split_last() {
            Some((last, words)) if last == prepared::FLAG => (words, true),
            _ => (args, false),
        };
        // The kit consumed --host-file. Give tree and the other children
        // the same override, ahead of the inherited file and XDG defaults.
        let mut host_env = std::borrow::Cow::Borrowed(env);
        if let Some(path) = &ctx.host_file {
            host_env.to_mut().insert(
                hgl_ai_kit::settings::HOST_FILE_ENV.into(),
                path.as_os_str().to_owned(),
            );
        }
        if args == ["roles", "follow"] || args == ["follow"] {
            let request = ctx.request.as_ref().context("missing request")?;
            let result = rt.block_on(turn::follow::run(&host_env, request))?;
            return Ok(hgl_ai_kit::command::Done::new(result, ""));
        }
        if args == ["roles", "follow-check"] || args == ["follow-check"] {
            let request = ctx.request.as_ref().context("missing request")?;
            let result = rt.block_on(turn::follow::check(&host_env, request))?;
            return Ok(hgl_ai_kit::command::Done::new(result, ""));
        }
        if words == ["roles", "turn"] || words == ["turn"] {
            let request = ctx.request.as_ref().context("missing request")?;
            let unknown = unknown::kind(request);
            if let Some(kind) = unknown
                && !unknown::owes(request)
            {
                return Ok(hgl_ai_kit::command::Done::new(
                    unknown::result(request, kind),
                    "",
                ));
            }
            let alone;
            let parsed = if unknown.is_some() {
                alone = unknown::without_notes(request);
                &alone
            } else {
                request
            };
            let (closing, j) = parse_turn(parsed)?;
            let env = host_env;
            // The bridge gives its flag to a bound turn alone. A triage turn is not one, and
            // prepares nothing, but all that it does goes through its bridge.
            let relayed = j.as_ref().is_some_and(|j| j.triage.is_some());
            let bridge = (bound || relayed)
                .then(|| prepared::Bridge::new(&env))
                .transpose()?;
            if let Some(c) = &closing {
                // No model runs, but a turn-level end still applies.
                let result = rt.block_on(async {
                    let (tx, rx) = tokio::sync::mpsc::channel(8);
                    let turn = close::turn(&env, c, rx, bridge);
                    tokio::pin!(turn);
                    tokio::select! {
                        done = &mut turn => done,
                        () = soft_limit::input(input, self.input_fd, tx) => turn.await,
                    }
                });
                return Ok(hgl_ai_kit::command::Done::new(result, ""));
            }
            let j = j.expect("a model's turn");
            // Without a number the bridge asks for no `prepared`. It still serves the run.
            let bridge = if j.has_lines() || j.deputy() || j.reported() {
                prepared::Bridge::new(&env).ok()
            } else {
                bridge
            };
            let mut result = rt.block_on(async {
                let (tx, rx) = tokio::sync::mpsc::channel(8);
                let turn = turn::turn(&env, &j, out, rx, bridge);
                tokio::pin!(turn);
                tokio::select! {
                    done = &mut turn => done,
                    () = soft_limit::input(input, self.input_fd, tx) => turn.await,
                }
            });
            if let Some(kind) = unknown {
                unknown::finish(request, kind, &mut result);
            }
            Ok(hgl_ai_kit::command::Done::new(result, ""))
        } else if args.starts_with(&["note".into(), "send".into()]) {
            rt.block_on(note_send::send_in_turn(env, &args[2..], ctx.json, input))
        } else if args.first().is_some_and(|word| word == "ask") {
            rt.block_on(ask::send_in_turn(env, &args[1..], input))
        } else if args.first().is_some_and(|word| word == "act") {
            rt.block_on(act::send_in_turn(env, &args[1..], input))
        } else if args.starts_with(&["issue".into(), "new".into()]) {
            rt.block_on(issue::send_in_turn(env, &args[2..], input))
        } else if args.first().is_some_and(|word| word == "record") {
            rt.block_on(open::send_in_turn(env, &args[1..]))
        } else if let Some(at) = args.iter().take(2).position(|word| word == "merge-again")
            && args[..at].iter().all(|word| word == "roles")
        {
            rt.block_on(merge_again::send_in_turn(env, &args[at + 1..]))
        } else if let Some(at) = args.iter().take(2).position(|word| word == "run-tests")
            && args[..at].iter().all(|word| word == "roles")
        {
            rt.block_on(test_writer::send_in_turn(env, &args[at + 1..]))
        } else if let Some(at) = args.iter().take(2).position(|word| word == "run-build")
            && args[..at].iter().all(|word| word == "roles")
        {
            rt.block_on(run_build::send_in_turn(env, &args[at + 1..]))
        } else if let Some(at) = args.iter().take(2).position(|word| word == "text")
            && args[..at].iter().all(|word| word == "roles")
        {
            rt.block_on(texts::send_in_turn(env, &args[at + 1..]))
        } else {
            anyhow::bail!(
                "expected roles turn, roles follow, roles health, roles merge-again, roles run-tests, roles \
                 run-build, roles text, note send, ask, act, issue new or record"
            )
        }
    }
}

include!("../../../ci/v3-unit.rs");
