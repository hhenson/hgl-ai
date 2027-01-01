//! Object queries in the private, full-history workspace. Admission only.
//! The journal's final proof, ref updates and recovery never enter this scope.
use super::*;
use std::{ffi::OsString, sync::Mutex};

tokio::task_local! { static PREVIEW: (); }

pub(crate) async fn preview<T>(work: impl Future<Output = T>) -> T {
    PREVIEW.scope((), work).await
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct Query {
    args: Vec<OsString>,
    input: Vec<u8>,
    limit: StdoutLimit,
    identity: Vec<(OsString, Option<OsString>)>,
}

impl Query {
    fn new(
        cmd: &tokio::process::Command,
        input: Option<&[u8]>,
        name: &str,
        limit: StdoutLimit,
    ) -> Option<Self> {
        PREVIEW.try_with(|_| ()).ok()?;
        let cmd = cmd.as_std();
        let input = input.unwrap_or_default();
        let args = cmd
            .get_args()
            .skip_while(|arg| *arg != name)
            .map(|arg| arg.to_str())
            .collect::<Option<Vec<_>>>()?;
        let object = |s: &str| full_head(s.split_once(':').map_or(s, |(id, _)| id));
        let range = |s: &str| {
            s.split_once("..")
                .is_some_and(|(a, b)| full_head(a) && full_head(b))
        };
        // Only the forms used for object reads. In particular, resolving a
        // scratch ref after fetch must always reach Git.
        let fixed = match args.as_slice() {
            ["merge-tree", "--write-tree", "--no-messages", a, b]
            | ["merge-base", "--is-ancestor" | "--all", a, b] => full_head(a) && full_head(b),
            ["diff", opts @ .., a, b, "--"] => {
                opts.iter().all(|o| o.starts_with('-')) && full_head(a) && full_head(b)
            }
            ["rev-parse", "--is-shallow-repository"] => true,
            ["rev-parse", "--verify", tree] => tree.strip_suffix("^{tree}").is_some_and(full_head),
            ["rev-list", "--parents", "-n", "1", commit]
            | ["ls-tree", "-z", commit]
            | ["ls-tree", "-z", "--full-tree", commit, "--", _]
            | ["ls-tree", "-l", "-z", "--full-tree", commit, "--", _]
            | ["cat-file", "blob", commit] => full_head(commit),
            ["rev-list", "--topo-order", r]
            | ["log", "--topo-order", "-z", "--format=%H%n%B", r] => range(r),
            [
                "show",
                "-s",
                "--no-notes",
                "--format=%ct",
                parents @ ..,
                "--",
            ] => !parents.is_empty() && parents.iter().all(|p| full_head(p)),
            ["cat-file", batch] if batch.starts_with("--batch") && !input.is_empty() => {
                std::str::from_utf8(input).ok()?.lines().all(object)
            }
            ["mktree"] => input.is_empty(),
            ["commit-tree", tree, parents @ ..] => {
                full_head(tree)
                    && parents
                        .chunks(2)
                        .all(|p| matches!(p,["-p",id] if full_head(id)))
            }
            _ => false,
        };
        if !fixed {
            return None;
        }
        let identity = if name == "commit-tree" {
            cmd.get_envs()
                .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
                .collect()
        } else {
            Vec::new()
        };
        Some(Self {
            args: cmd.get_args().map(OsString::from).collect(),
            input: input.to_vec(),
            limit,
            identity,
        })
    }
}

#[derive(Default)]
struct Entries {
    bytes: usize,
    rows: BTreeMap<Query, Output>,
}

#[derive(Default)]
pub(super) struct Memo {
    entries: Mutex<Entries>,
    build: tokio::sync::Mutex<()>,
}

impl GitWorkspace {
    pub(super) async fn exec_limited(
        &self,
        cmd: tokio::process::Command,
        stdin: Option<&[u8]>,
        name: &str,
        limit: StdoutLimit,
    ) -> Result<Output> {
        let Some(key) = Query::new(&cmd, stdin, name, limit) else {
            return self.execute(cmd, stdin, name, limit).await;
        };
        // Concurrent receiver questions build the same empty commit.
        let _build = match name {
            "mktree" | "commit-tree" => Some(self.memo.build.lock().await),
            _ => None,
        };
        if let Some(out) = self
            .memo
            .entries
            .lock()
            .expect("Git queries")
            .rows
            .get(&key)
        {
            return Ok(out.clone());
        }
        let out = self.execute(cmd, stdin, name, limit).await?;
        // A conflict or a negative ancestry test is definitive. Missing objects
        // may arrive with a later fetch, and process failures are retryable.
        let negative = out.status.code() == Some(1)
            && (name == "merge-tree"
                || (name == "merge-base" && key.args.iter().any(|a| a == "--is-ancestor")));
        if (out.status.success() || negative)
            && !(name == "cat-file"
                && !key.input.contains(&b':')
                && out.stdout.ends_with(b" missing\n"))
        {
            let bytes = out.stdout.len()
                + out.stderr.len()
                + key.input.len()
                + key.args.iter().map(|a| a.len()).sum::<usize>();
            let mut memo = self.memo.entries.lock().expect("Git queries");
            if memo.bytes + bytes > MOST_STDOUT || memo.rows.len() >= 16384 {
                *memo = Entries::default();
            }
            if bytes <= MOST_STDOUT {
                memo.bytes += bytes;
                memo.rows.insert(key, out.clone());
            }
        }
        Ok(out)
    }
}
