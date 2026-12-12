//! Seat-side worktree snapshots and the builder-side lifetime of their staged bundles.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use hgl_ai_proto::build::{BuildJob, BuilderRecord, check_build_id};
use hgl_ai_tree::Git;

/// Both accounts must see the same directory at the same canonical path.
/// Keep host paths out of builder heartbeats and notice a replaced directory.
fn root_id(root: &Path, builder: bool) -> Option<String> {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let path = root.canonicalize().ok()?;
    let meta = path.metadata().ok()?;
    if !meta.is_dir() {
        return None;
    }
    // In a sticky directory only its owner can remove another user's bundles.
    // SAFETY: geteuid has no preconditions.
    if builder && meta.mode() & 0o1000 != 0 && meta.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    accessat(
        CWD,
        &path,
        Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .ok()?;
    let mut hash = Sha256::new();
    hash.update(meta.dev().to_be_bytes());
    hash.update(meta.ino().to_be_bytes());
    hash.update(path.as_os_str().as_encoded_bytes());
    Some(hex::encode(hash.finalize()))
}

pub(crate) fn builder_root_id(root: &Path) -> Option<String> {
    root_id(root, true)
}

/// Seat-side check shared by doctor and submission. Never stage a bundle on
/// the strength of a missing advertisement, including from an older builder.
pub fn check_builder(work_root: &Path, builder: &BuilderRecord) -> Result<(), String> {
    let label = &builder.label;
    let Some(served) = &builder.snapshot_root_id else {
        return Err(format!(
            "builder {label} does not advertise a usable snapshot directory; check its version and access to paths.work_root/snapshots"
        ));
    };
    let Some(local) = root_id(&work_root.join(hgl_ai_tree::layout::SNAPSHOTS), false) else {
        return Err("the seat cannot access paths.work_root/snapshots for staging; provision the shared snapshot directory".into());
    };
    if &local != served {
        return Err(format!(
            "builder {label} and the seat use different snapshot directories; configure a shared paths.work_root before submitting"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub head: String,
    pub source_head: String,
    pub tree: String,
    pub source: PathBuf,
}

pub fn staged_path(work_root: &Path, id: &str) -> Result<PathBuf, String> {
    check_build_id(id).map_err(|e| e.to_string())?;
    Ok(work_root.join("snapshots").join(format!("{id}.bundle")))
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Commit `src` as it stands through a private index, then export that otherwise
/// unreferenced commit through a temporary repository and ref. Neither the checkout's real
/// index nor any of its refs is written.
pub fn stage(src: &Path, work_root: &Path, id: &str) -> Result<Snapshot, String> {
    use std::os::unix::fs::PermissionsExt as _;

    let source = staged_path(work_root, id)?;
    let root = hgl_ai_tree::layout::ensure_snapshot_root(work_root).map_err(|e| e.to_string())?;
    let source = root.join(source.file_name().expect("a bundle file name"));
    let scratch = root.join(format!(".{id}.{}.tmp", std::process::id()));
    std::fs::create_dir(&scratch)
        .map_err(|e| format!("creating snapshot scratch {}: {e}", scratch.display()))?;
    std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("setting snapshot scratch permissions: {e}"))?;
    let scratch = Scratch(scratch);
    let git = Git::default();
    let run = |args: &[&str]| {
        git.run(src, args)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("git {}: {e}", args.join(" ")))
    };
    let head = run(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    hgl_ai_proto::check_head(&head).map_err(|e| e.to_string())?;
    let index = scratch.0.join("index");
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let run_index = |args: &[&str]| {
        git.run_env(src, args, &env)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("git {}: {e}", args.join(" ")))
    };
    run_index(&["read-tree", &head])?;
    run_index(&["add", "-A"])?;
    // Git stores only the gitlink. A different pin may be local to the seat, and
    // even an unchanged pin can hide dirty or untracked files. Check the private
    // index (including newly added gitlinks), overriding any ignore setting.
    let changed_link = |raw: String| {
        raw.lines().any(|line| {
            line.starts_with(":160000 ") || line.split_ascii_whitespace().nth(1) == Some("160000")
        })
    };
    if changed_link(run_index(&[
        "diff-index",
        "--cached",
        "--raw",
        "--no-renames",
        "--ignore-submodules=none",
        &head,
        "--",
    ])?) || changed_link(run_index(&[
        "diff-files",
        "--raw",
        "--ignore-submodules=none",
        "--",
    ])?) {
        return Err("cannot snapshot a changed or dirty submodule; commit and push its pin and clean its checkout first".into());
    }
    let tree = run_index(&["write-tree"])?;
    // The same tree on the same HEAD is the same commit, whoever stages it and when:
    // a builder admits identical snapshots as one build (BUILD-26, hgl-ai#1662).
    let fixed = [
        ("GIT_AUTHOR_NAME", OsStr::new("hgl-ai")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("hgl-ai@example.invalid")),
        ("GIT_AUTHOR_DATE", OsStr::new("2000-01-01T00:00:00Z")),
        ("GIT_COMMITTER_NAME", OsStr::new("hgl-ai")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("hgl-ai@example.invalid")),
        ("GIT_COMMITTER_DATE", OsStr::new("2000-01-01T00:00:00Z")),
    ];
    let snapshot = git
        .run_env(
            src,
            [
                "-c",
                "commit.gpgsign=false",
                "-c",
                "i18n.commitEncoding=UTF-8",
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                "hgl-ai worktree snapshot",
            ],
            &fixed,
        )
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("git commit-tree: {e}"))?;
    hgl_ai_proto::check_head(&snapshot).map_err(|e| e.to_string())?;

    let common = run(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    if common.contains(['\n', '\r']) {
        return Err("the repository's common directory contains a newline".into());
    }
    let objects = Path::new(&common).join("objects");
    let export = scratch.0.join("export.git");
    git.run(&scratch.0, ["init", "--quiet", "--bare", "export.git"])
        .map_err(|e| format!("initializing the snapshot exporter: {e}"))?;
    std::fs::write(
        export.join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )
    .map_err(|e| format!("writing the snapshot exporter's alternates: {e}"))?;
    git.run(&export, ["update-ref", "refs/hgl/snapshot", &snapshot])
        .map_err(|e| format!("naming the snapshot in its temporary exporter: {e}"))?;
    let bundle = scratch.0.join("snapshot.bundle");
    git.run(
        &export,
        [
            OsStr::new("bundle"),
            OsStr::new("create"),
            bundle.as_os_str(),
            OsStr::new("refs/hgl/snapshot"),
        ],
    )
    .map_err(|e| format!("exporting the worktree snapshot: {e}"))?;
    std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o444))
        .map_err(|e| format!("making the worktree snapshot read-only: {e}"))?;
    // Never replace an earlier submission still waiting for this path.
    std::fs::hard_link(&bundle, &source)
        .map_err(|e| format!("publishing worktree snapshot {}: {e}", source.display()))?;
    Ok(Snapshot {
        head: snapshot,
        source_head: head,
        tree,
        source,
    })
}

/// A scan reads only as far as the inbox tail it captured. Let it finish
/// across pulls and maintenance ticks even when that takes many hub reads.
/// Dropping the lane cancels its scan. Only the lane removes files.
#[derive(Default)]
pub(crate) struct Sweep(tokio::task::JoinSet<Vec<Expired>>);

impl Sweep {
    pub fn start(&mut self, scan: impl Future<Output = Vec<Expired>> + Send + 'static) {
        if self.0.is_empty() {
            self.0.spawn(scan);
        }
    }

    pub fn completed(&mut self) -> Option<Vec<Expired>> {
        self.0.try_join_next()?.ok()
    }
}

pub(crate) struct Expired {
    id: String,
    path: PathBuf,
    modified: std::time::SystemTime,
}

impl Expired {
    pub fn remove_unclaimed(self, keep: &std::collections::BTreeSet<String>) {
        if !keep.contains(&self.id)
            && std::fs::symlink_metadata(&self.path)
                .is_ok_and(|m| m.is_file() && m.modified().ok() == Some(self.modified))
        {
            drop(ConsumedSnapshot(Some(self.path)));
        }
    }
}

/// A queued record can outlive its delivery. Protect pending and outstanding
/// deliveries and any run still active on the hub. On uncertainty keep it.
pub(crate) async fn expired(
    bus: std::sync::Arc<hgl_ai_bus::Bus>,
    root: PathBuf,
    inbox: hgl_ai_proto::Seat,
    now: std::time::SystemTime,
) -> Vec<Expired> {
    let mut expired = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return expired;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".bundle")) else {
            continue;
        };
        if check_build_id(id).is_err() || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() < hgl_ai_bus::ENDED_MAX_AGE {
            continue;
        }
        expired.push(Expired {
            id: id.to_owned(),
            path: entry.path(),
            modified,
        });
    }
    if expired.is_empty() {
        return expired;
    }
    let Ok(keep) = bus.builder_snapshot_ids(&inbox).await else {
        return Vec::new();
    };
    let mut unclaimed = Vec::new();
    for bundle in expired {
        if keep.contains(&bundle.id) {
            continue;
        }
        match crate::store::run_get(&bus, &bundle.id).await {
            Ok(Some(s)) if crate::orphan::active(s.status) => continue,
            Err(_) => break,
            _ => unclaimed.push(bundle),
        }
    }
    unclaimed
}

/// A published job removes only the exact bundle this submission path staged for its id.
/// An unpublished retry retains it; arbitrary sources supplied by other callers are never removed.
/// Removal follows publication and is no part of build completion: a result may be read first.
pub struct ConsumedSnapshot(Option<PathBuf>);

impl ConsumedSnapshot {
    pub fn of(root: Option<&Path>, job: &BuildJob) -> Self {
        let Some(root) = root.filter(|_| job.worktree) else {
            return Self(None);
        };
        if check_build_id(&job.id).is_err() {
            return Self(None);
        }
        let Ok(root) = root.canonicalize() else {
            return Self(None);
        };
        let expected = root.join(format!("{}.bundle", job.id));
        Self((job.source.as_deref() == expected.to_str()).then_some(expected))
    }

    pub fn retain(mut self) {
        self.0 = None;
    }
}

impl Drop for ConsumedSnapshot {
    fn drop(&mut self) {
        if let Some(path) = self.0.take()
            && let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                "removing consumed worktree snapshot {}: {e}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_slow_inbox_scan_survives_pulls_and_the_next_sweep_tick() {
        let mut sweep = Sweep::default();
        let (finish, scan) = tokio::sync::oneshot::channel();
        let (done, completed) = tokio::sync::oneshot::channel();
        sweep.start(async move {
            let files = scan.await.unwrap();
            done.send(()).unwrap();
            files
        });
        for _ in 0..3 {
            tokio::time::advance(std::time::Duration::from_secs(5)).await;
            assert!(sweep.completed().is_none());
            sweep.start(std::future::pending());
        }
        assert!(finish.send(Vec::new()).is_ok());
        completed.await.unwrap();
        assert!(sweep.completed().is_some());
        assert!(sweep.0.is_empty());
    }

    #[test]
    fn cleanup_rechecks_local_ownership_and_replacement_after_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bundle");
        std::fs::write(&path, "original").unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        let bundle = || Expired {
            id: "snapshot".into(),
            path: path.clone(),
            modified,
        };
        bundle().remove_unclaimed(&["snapshot".to_string()].into());
        assert!(path.exists());
        std::fs::File::create(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        bundle().remove_unclaimed(&Default::default());
        assert!(path.exists());
    }

    #[test]
    fn terminal_cleanup_removes_only_the_jobs_own_staged_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut job: BuildJob = serde_json::from_value(serde_json::json!({
            "v": 3, "id": "20261207-120000-abcdef", "repo": "demo",
            "head": "a".repeat(40), "issue": 7, "worktree": true,
            "source": staged_path(tmp.path(), "20261207-120000-abcdef")
                .unwrap().display().to_string(),
            "reply_to": "r-20261207-120000-abcdef", "requester": "w1",
        }))
        .unwrap();
        let path = staged_path(tmp.path(), &job.id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"bundle").unwrap();
        drop(ConsumedSnapshot::of(Some(path.parent().unwrap()), &job));
        assert!(!path.exists());

        let real = tmp.path().join("real");
        let real_bundle = real.join("snapshots").join(format!("{}.bundle", job.id));
        std::fs::create_dir_all(real_bundle.parent().unwrap()).unwrap();
        std::fs::write(&real_bundle, b"linked").unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("alias")).unwrap();
        job.source = Some(real_bundle.display().to_string());
        drop(ConsumedSnapshot::of(
            Some(&tmp.path().join("alias/snapshots")),
            &job,
        ));
        assert!(!real_bundle.exists());
        std::fs::write(&real_bundle, b"retry").unwrap();
        ConsumedSnapshot::of(Some(&real.join("snapshots")), &job).retain();
        assert!(
            real_bundle.exists(),
            "an unpublished retry keeps its source"
        );

        let other = tmp.path().join("other.bundle");
        std::fs::write(&other, b"other").unwrap();
        job.source = Some(other.display().to_string());
        drop(ConsumedSnapshot::of(Some(tmp.path()), &job));
        assert!(other.exists());
    }
}
