//! In-memory commit graphs for shared tests and local bare repositories for landing.
use super::*;
use std::collections::BTreeSet;
#[cfg(feature = "integration-tests")]
use std::path::{Path, PathBuf};
#[cfg(feature = "integration-tests")]
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[cfg(feature = "integration-tests")]
pub(crate) fn git_ok(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .status
        .success()
}

#[cfg(feature = "integration-tests")]
pub(crate) struct Repos {
    _root: tempfile::TempDir,
    pub(crate) work: PathBuf,
    pub(crate) forge: PathBuf,
    pub(crate) mirror: PathBuf,
    /// `main` before any landing.
    pub(crate) base: String,
}

#[cfg(feature = "integration-tests")]
impl Repos {
    /// `main` at one commit; pull requests 7 and 8 each change their own file on it.
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let forge = root.path().join("forge.git");
        let mirror = root.path().join("second-host.git");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "base"]);
        let base = git(&work, &["rev-parse", "HEAD"]);
        git(root.path(), &["init", "-q", "--bare", "forge.git"]);
        git(
            &work,
            &[
                "push",
                "-q",
                forge.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        git(root.path(), &["init", "-q", "--bare", "second-host.git"]);
        git(
            &work,
            &[
                "push",
                "-q",
                mirror.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        let r = Self {
            _root: root,
            work,
            forge,
            mirror,
            base,
        };
        r.pull(7, "b.txt");
        r.pull(8, "c.txt");
        r
    }

    /// A commit on `main`'s base that adds `file`, as pull request `n`'s head.
    pub(crate) fn pull(&self, n: u64, file: &str) -> String {
        self.pull_with(n, file, &format!("{n}\n"))
    }

    /// As [`Self::pull`], `file` holding `text` (`file` may be in a directory).
    pub(crate) fn pull_with(&self, n: u64, file: &str, text: &str) -> String {
        self.pull_with_message(n, file, text, &format!("change {n}"))
    }

    /// As [`Self::pull_with`], with an explicit commit message.
    pub(crate) fn pull_with_message(
        &self,
        n: u64,
        file: &str,
        text: &str,
        message: &str,
    ) -> String {
        git(&self.work, &["checkout", "-q", "--detach", &self.base]);
        let at = self.work.join(file);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", message]);
        let head = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{head}:refs/pull/{n}/head");
        git(
            &self.work,
            &["push", "-q", "-f", self.forge.to_str().unwrap(), &spec],
        );
        head
    }

    /// A new commit on pull request `n`'s head (a push after review).
    pub(crate) fn push_to_pull(&self, n: u64) -> String {
        let head = self
            .at(&self.forge, &format!("refs/pull/{n}/head"))
            .unwrap();
        git(
            &self.work,
            &["fetch", "-q", self.forge.to_str().unwrap(), &head],
        );
        git(&self.work, &["checkout", "-q", "--detach", &head]);
        std::fs::write(self.work.join(format!("late-{n}.txt")), "late\n").unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", "late push"]);
        let new = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{new}:refs/pull/{n}/head");
        git(
            &self.work,
            &["push", "-q", "-f", self.forge.to_str().unwrap(), &spec],
        );
        new
    }

    /// Another commit on the forge's `main` (someone else's landing).
    pub(crate) fn advance_main(&self) -> String {
        let main = self.at(&self.forge, "refs/heads/main").unwrap();
        git(
            &self.work,
            &["fetch", "-q", self.forge.to_str().unwrap(), &main],
        );
        git(&self.work, &["checkout", "-q", "--detach", &main]);
        std::fs::write(self.work.join("other.txt"), "other\n").unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", "other landing"]);
        let new = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{new}:refs/heads/main");
        git(
            &self.work,
            &["push", "-q", self.forge.to_str().unwrap(), &spec],
        );
        new
    }

    pub(crate) fn at(&self, repo: &Path, r: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
    }

    pub(crate) fn head(&self, n: u64) -> String {
        self.at(&self.forge, &format!("refs/pull/{n}/head"))
            .unwrap()
    }

    pub(crate) fn main(&self) -> String {
        self.at(&self.forge, "refs/heads/main").unwrap()
    }

    pub(crate) fn mirror_main(&self) -> String {
        self.at(&self.mirror, "refs/heads/main").unwrap()
    }

    pub(crate) fn staged(&self, n: u64) -> Option<String> {
        self.at(&self.mirror, &format!("refs/landing/{n}"))
    }

    pub(crate) fn parents(&self, repo: &Path, c: &str) -> Vec<String> {
        git(repo, &["rev-list", "--parents", "-n", "1", c])
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect()
    }

    /// Commits `main` gained since `base`, first-parent: the landings made.
    pub(crate) fn landings(&self) -> usize {
        git(
            &self.forge,
            &[
                "rev-list",
                "--first-parent",
                "--count",
                &format!("{}..main", self.base),
            ],
        )
        .parse()
        .unwrap()
    }
    /// A commit as Forgejo gives it: its ID, commit message, and parents.
    fn commit_json(&self, sha: &str) -> Value {
        let parents = self.parents(&self.forge, sha);
        let msg = git(&self.forge, &["log", "-1", "--format=%B", sha]);
        json!({
            "sha": sha,
            "commit": {"message": msg.trim_end_matches('\n')},
            "parents": parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>(),
        })
    }
    fn blob(&self, spec: &str) -> Option<Vec<u8>> {
        if !git_ok(&self.forge, &["cat-file", "-e", spec]) {
            return None;
        }
        Some(
            std::process::Command::new("git")
                .current_dir(&self.forge)
                .args(["cat-file", "blob", spec])
                .output()
                .unwrap()
                .stdout,
        )
    }

    fn contents(&self, file: &str, rev: &str) -> Reply {
        // As Forgejo's contents API: a file's blob id and base64 content.
        let spec = format!("{}:{file}", rev);
        let Some(content) = self.blob(&spec) else {
            return missing();
        };
        use base64::Engine as _;
        ok(json!({"type": "file", "encoding": "base64",
                    "sha": git(&self.forge, &["rev-parse", &spec]),
                    "content": base64::engine::general_purpose::STANDARD.encode(content)}))
    }
}

impl Repo {
    /// Forgejo derives the tree ID from the root listing, including subtree IDs.
    #[cfg(feature = "integration-tests")]
    pub fn root_from_git(&mut self, path: &Path, head: &str, tree: &str) {
        let entries = git(path, &["ls-tree", "-z", tree])
            .split_terminator('\0')
            .map(|entry| {
                let (fields, name) = entry.split_once('\t').unwrap();
                let [mode, kind, sha] = fields.split_whitespace().collect::<Vec<_>>()[..] else {
                    panic!("unexpected ls-tree entry {entry:?}");
                };
                json!({"mode": mode, "type": kind, "sha": sha, "path": name})
            })
            .collect();
        self.trees.insert(head.into(), entries);
    }

    pub fn commit(&mut self, sha: &str, parent: &str) {
        self.parents.insert(sha.into(), vec![parent.into()]);
    }

    pub fn file(&mut self, rev: &str, path: &str, text: &str) {
        use sha1::{Digest, Sha1};
        let id = hex::encode(Sha1::digest(format!("blob {}\0{text}", text.len())));
        self.blobs.insert(id.clone(), text.into());
        self.trees
            .entry(rev.into())
            .or_default()
            .push(json!({"type":"blob","mode":"100644","path":path,"sha":id}));
    }

    pub fn gitlink(&mut self, rev: &str, path: &str, id: &str) {
        self.trees
            .entry(rev.into())
            .or_default()
            .push(json!({"type":"commit","mode":"160000","path":path,"sha":id}));
    }

    fn contents(&self, path: &str, rev: &str) -> Reply {
        use base64::Engine as _;
        let rev = if rev == "main" { &self.main } else { rev };
        let Some(entry) = self
            .trees
            .get(rev)
            .and_then(|t| t.iter().find(|e| e["path"] == path))
        else {
            return missing();
        };
        let sha = entry["sha"].as_str().unwrap();
        match entry["type"].as_str().unwrap() {
            "commit" => ok(json!({"type":"submodule", "sha":sha})),
            "blob" => {
                let text = &self.blobs[sha];
                ok(
                    json!({"type":"file","encoding":"base64","sha":sha,"size":text.len(),
                    "content":base64::engine::general_purpose::STANDARD.encode(text)}),
                )
            }
            other => panic!("unmodelled contents type {other}"),
        }
    }

    fn known_commit(&self, sha: &str) -> bool {
        // Roots can be named only as parents after main advances.
        sha == self.main
            || self.parents.contains_key(sha)
            || self.parents.values().flatten().any(|p| p == sha)
    }

    pub(super) fn merge_base(&self, base: &str, head: &str) -> Option<String> {
        #[cfg(feature = "integration-tests")]
        if let Some(local) = &self.local {
            let bases = git(&local.forge, &["merge-base", "--all", base, head]);
            return (bases.lines().count() == 1).then_some(bases);
        }
        let base: BTreeSet<_> = self.history(base).into_iter().collect();
        let head: BTreeSet<_> = self.history(head).into_iter().collect();
        let mut common: BTreeSet<_> = base.intersection(&head).copied().collect();
        // Every ancestor of a common commit is common too. Remove all such parents
        // and report a base only if the graph has a unique best common ancestor.
        for child in base.intersection(&head) {
            if let Some(parents) = self.parents.get(*child) {
                for parent in parents {
                    common.remove(parent.as_str());
                }
            }
        }
        (common.len() == 1).then(|| common.pop_first().unwrap().to_owned())
    }

    fn commit_json(&self, sha: &str) -> Value {
        let parents = self
            .parents
            .get(sha)
            .into_iter()
            .flatten()
            .map(|p| json!({"sha":p}))
            .collect::<Vec<_>>();
        json!({"sha": sha, "commit": {"message":"Fix the retry"}, "author":{"login":"octo"}, "parents": parents})
    }

    fn history<'a>(&'a self, head: &'a str) -> Vec<&'a str> {
        let mut pending = vec![head];
        let mut seen = BTreeSet::new();
        let mut commits = vec![];
        while let Some(id) = pending.pop() {
            if seen.insert(id) {
                commits.push(id);
                if let Some(parents) = self.parents.get(id) {
                    pending.extend(parents.iter().map(String::as_str));
                }
            }
        }
        commits
    }

    // Recursive listings store complete paths. A commit read requests only the root
    // and reconstructs its Git ID, so directories must carry real child tree IDs.
    fn root_tree(entries: &[Value]) -> Vec<Value> {
        use sha1::{Digest, Sha1};
        let mut children: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        let mut root = BTreeMap::new();
        for entry in entries {
            let path = entry["path"].as_str().unwrap();
            if let Some((dir, rest)) = path.split_once('/') {
                let mut child = entry.clone();
                child["path"] = json!(rest);
                children.entry(dir).or_default().push(child);
            } else {
                root.insert(path.to_owned(), entry.clone());
            }
        }
        for (dir, files) in children {
            let mut bytes = vec![];
            for e in Self::root_tree(&files) {
                let mode = e["mode"].as_str().unwrap().trim_start_matches('0');
                let name = e["path"].as_str().unwrap();
                bytes.extend(format!("{mode} {name}\0").as_bytes());
                bytes.extend(hex::decode(e["sha"].as_str().unwrap()).unwrap());
            }
            let mut hash = Sha1::new();
            hash.update(format!("tree {}\0", bytes.len()));
            hash.update(bytes);
            root.insert(format!("{dir}/"),json!({"type":"tree","mode":"040000","path":dir,"sha":hex::encode(hash.finalize())}));
        }
        root.into_values().collect()
    }

    pub(super) fn git(&self, req: Request<'_>, path: &[&str]) -> Reply {
        let q = |k| query(req.url, k).unwrap();
        #[cfg(feature = "integration-tests")]
        if let Some(local) = &self.local {
            return match path {
                ["commits"] => {
                    let (from, not) = (q("sha"), q("not"));
                    if local.at(&local.forge, from).is_none()
                        || local.at(&local.forge, not).is_none()
                    {
                        return missing();
                    }
                    let list = git(&local.forge, &["rev-list", from, &format!("^{not}")]);
                    self.page(req, list.lines().map(|c| local.commit_json(c)).collect())
                }
                ["git", "commits", sha] if local.at(&local.forge, sha).is_some() => {
                    ok(local.commit_json(sha))
                }
                ["git", "trees", sha] if local.at(&local.forge, sha).is_some() => {
                    let mut args = vec!["ls-tree", "--full-tree"];
                    if query(req.url, "recursive") == Some("true") {
                        args.push("-r");
                    }
                    args.push(sha);
                    let tree: Vec<Value> = git(&local.forge, &args)
                        .lines()
                        .filter_map(|line| {
                            let (meta, file) = line.split_once('\t')?;
                            let [mode, kind, oid] = meta.split_whitespace().collect::<Vec<_>>()[..]
                            else {
                                return None;
                            };
                            Some(json!({"type": kind, "mode": mode, "path": file, "sha": oid}))
                        })
                        .collect();
                    ok(json!({
                        "sha": sha,
                        "page": 1,
                        "total_count": tree.len(),
                        "truncated": false,
                        "tree": tree
                    }))
                }
                ["git", "blobs", sha] => {
                    use base64::Engine as _;
                    let Some(content) = local.blob(&format!("{sha}^{{blob}}")) else {
                        return missing();
                    };
                    ok(json!({
                        "sha": sha,
                        "encoding": "base64",
                        "size": content.len(),
                        "content": base64::engine::general_purpose::STANDARD.encode(&content)
                    }))
                }
                ["contents", file @ ..] if !file.is_empty() => {
                    local.contents(&file.join("/"), q("ref"))
                }
                ["git", "commits", _] => missing(),
                _ => panic!("unrouted local Git request {req:?}"),
            };
        }
        match path {
            ["commits"] => {
                let (from, not) = (q("sha"), q("not"));
                if !self.known_commit(from) || !self.known_commit(not) {
                    return missing();
                }
                let exclude: BTreeSet<_> = self.history(not).into_iter().collect();
                self.page(
                    req,
                    self.history(from)
                        .into_iter()
                        .filter(|c| !exclude.contains(c))
                        .map(|c| self.commit_json(c))
                        .collect(),
                )
            }
            ["git", "commits", sha] if self.known_commit(sha) => ok(self.commit_json(sha)),
            ["git", "trees", sha] if self.known_commit(sha) => {
                let entries = self.trees.get(*sha).map_or(&[][..], Vec::as_slice);
                let root;
                let tree = if query(req.url, "recursive") == Some("true") {
                    entries
                } else {
                    root = Self::root_tree(entries);
                    &root
                };
                ok(
                    json!({"sha":sha,"page":1,"total_count":tree.len(),"truncated":false,"tree":tree}),
                )
            }
            ["git", "blobs", sha] => {
                use base64::Engine as _;
                let Some(text) = self.blobs.get(*sha) else {
                    return missing();
                };
                ok(json!({"sha":sha,"encoding":"base64","size":text.len(),
                    "content":base64::engine::general_purpose::STANDARD.encode(text)}))
            }
            ["git", "trees" | "commits", _] => missing(),
            ["contents", file @ ..] if !file.is_empty() => self.contents(&file.join("/"), q("ref")),
            _ => panic!("unrouted Git request {req:?}"),
        }
    }
}

#[tokio::test]
#[should_panic(expected = "unrouted Git request")]
async fn an_unmodelled_git_route_is_not_an_absent_object() {
    Fixture::new(&["alpha"]).get("git/typo/unknown").await;
}

#[tokio::test]
async fn unknown_range_endpoints_and_trees_are_missing_even_for_identical_tips() {
    use crate::forge::Forge;
    let fx = Fixture::new(&["alpha"]);
    let main = fx.api.state().main.clone();
    let absent = "f".repeat(40);
    for (from, not) in [(&absent, &main), (&main, &absent), (&absent, &absent)] {
        let response = fx.get(&format!("commits?sha={from}&not={not}")).await;
        assert_eq!(response.status, 404);
    }
    for object in ["trees", "commits"] {
        assert_eq!(fx.get(&format!("git/{object}/{absent}")).await.status, 404);
        assert_eq!(fx.get(&format!("git/{object}/{main}")).await.status, 200);
    }
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        assert!(!f.is_ancestor("alpha", &absent, &absent).await.unwrap());
    })
    .await;
}
