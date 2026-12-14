//! ROLE-11 trial E. A review-only fallback. No documentation or generated-file
//! resolution is allowed anywhere between the receipt and this head.

use super::{
    BTreeMap, BTreeSet, HistoryRead, Path, Proof, Verdict, changed_paths, output, success,
};
use crate::gate::{VerdictResult, VerdictState};
use crate::train::history::Prediction;
use hgl_ai_proto::build::{VerdictValue, VerdictWord};

#[derive(Debug, Clone)]
pub struct SamePatch {
    pub(crate) head: String,
    pub(crate) main: String,
    pub(crate) ancestors: Vec<String>,
    pub(crate) shared: String,
    pub(crate) tree: String,
}

impl SamePatch {
    pub(crate) fn reviewed(&self) -> &str {
        self.ancestors.last().expect("a proven merge has a parent")
    }

    pub(crate) fn line(&self) -> String {
        format!(
            "receipt carried from {} over shared files {}: same patch (hgl-ai#1794 E)",
            self.reviewed(),
            self.shared
        )
    }

    /// The caller reads one state per required platform under the active recipe.
    /// A reused verdict can name another pair, but must prove the very same tree.
    pub(crate) fn passed(&self, head: &str, main: &str, states: &[VerdictResult]) -> bool {
        self.head == head
            && self.main == main
            && !states.is_empty()
            && states.iter().all(|(_, state)| {
                let VerdictState::Pass(raw) = state else {
                    return false;
                };
                VerdictValue::parse(raw).is_some_and(|v| {
                    v.word == VerdictWord::Pass && v.tree.as_deref() == Some(self.tree.as_str())
                })
            })
    }
}

/// Take eligible receipts in stream order. Only a later independent clean
/// review can clear findings on the same commit.
pub(crate) fn latest_verdicts<'a>(
    ordered: impl IntoIterator<Item = (&'a str, Verdict)>,
) -> BTreeMap<&'a str, Verdict> {
    let mut latest = BTreeMap::new();
    for (head, verdict) in ordered {
        latest.insert(head, verdict);
    }
    latest
}

async fn patch_id(git: &(impl HistoryRead + ?Sized), from: &str, to: &str) -> Proof<String> {
    let diff = output(
        git,
        &[
            "diff",
            "--no-renames",
            "--unified=3",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            "--binary",
            "--ignore-submodules=none",
            from,
            to,
            "--",
        ],
    )
    .await?;
    git.patch_id(&diff).await
}

/// Compare the full change before and after a merge, including a prospective
/// landing on a main newer than the PR's last update.
async fn preserves_patch(
    git: &(impl HistoryRead + ?Sized),
    parent: &str,
    merged: &str,
    tree: &str,
    global: &[String],
    shared: &mut BTreeSet<Vec<u8>>,
) -> Proof<bool> {
    let bases = success(git, &["merge-base", "--all", parent, merged]).await?;
    let [base] = bases.split_whitespace().collect::<Vec<_>>()[..] else {
        return Ok(false);
    };
    let mine = changed_paths(git, base, parent).await?;
    let theirs = changed_paths(git, base, merged).await?;
    if theirs
        .iter()
        .any(|path| global.iter().any(|p| path.starts_with(p.as_bytes())))
    {
        return Ok(false);
    }
    for path in mine.intersection(&theirs) {
        shared.insert(path.clone());
    }
    Ok(patch_id(git, base, parent).await? == patch_id(git, merged, tree).await?)
}

/// Walk only first-parent merges of commits reachable from current main. Stop at
/// the nearest independent review or findings. Check the whole PR diff, including
/// context in files outside the intersection.
pub(crate) async fn same_patch(
    git: &Path,
    head: &str,
    main: &str,
    global: &[String],
    verdicts: &BTreeMap<&str, Verdict>,
) -> Proof<Option<SamePatch>> {
    same_patch_in(git, head, main, global, verdicts).await
}

pub(super) async fn same_patch_in(
    git: &(impl HistoryRead + ?Sized),
    head: &str,
    main: &str,
    global: &[String],
    verdicts: &BTreeMap<&str, Verdict>,
) -> Proof<Option<SamePatch>> {
    for sha in [head, main] {
        hgl_ai_proto::check_head(sha).map_err(|_| "invalid commit ID".to_string())?;
    }
    if verdicts.contains_key(head) || !verdicts.values().any(|v| *v == Verdict::Clean) {
        return Ok(None);
    }
    let mut shared = BTreeSet::new();
    let mut ancestors = Vec::new();
    let mut commit = head.to_owned();
    let mut includes_main = false;
    loop {
        let info = success(
            git,
            &["show", "-s", "--no-notes", "--format=%T %P", &commit, "--"],
        )
        .await?;
        let [tree, parent, merged] = info.split_whitespace().collect::<Vec<_>>()[..] else {
            return Ok(None);
        };
        if merged != main {
            let ancestor = git
                .read(&["merge-base", "--is-ancestor", merged, main], None)
                .await
                .map_err(|e| e.to_string())?;
            if !ancestor.status.success() {
                return Ok(None);
            }
        }
        includes_main |= merged == main;
        if git
            .merge_tree(parent, merged)
            .await
            .map_err(|e| e.to_string())?
            != Prediction::Clean(tree.into())
        {
            return Ok(None);
        }
        if !preserves_patch(git, parent, merged, tree, global, &mut shared).await? {
            return Ok(None);
        }
        ancestors.push(parent.to_owned());
        match verdicts.get(parent) {
            Some(Verdict::Clean) => break,
            Some(Verdict::Findings) => return Ok(None),
            None => commit = parent.to_owned(),
        }
    }
    if shared.is_empty() {
        return Ok(None);
    }
    // Same direction and attribute source as the builder, even if main advanced.
    let Prediction::Clean(tree) = git
        .merge_tree(main, head)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if !includes_main && !preserves_patch(git, head, main, &tree, global, &mut shared).await? {
        return Ok(None);
    }
    let files = shared
        .iter()
        .take(16)
        .map(|p| {
            let Ok(path) = std::str::from_utf8(p) else {
                return "[non-UTF-8 path]".into();
            };
            if crate::precheck::sensitive(path) || crate::precheck::redact(path) != path {
                return "[redacted path]".into();
            }
            path.escape_default().to_string()
        })
        .collect::<Vec<_>>()
        .join(",");
    Ok(Some(SamePatch {
        head: head.to_owned(),
        main: main.to_owned(),
        ancestors,
        shared: hgl_ai_proto::redact::single_line(&files, 256),
        tree,
    }))
}
