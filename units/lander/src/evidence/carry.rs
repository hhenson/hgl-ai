//! Same head, newer main. Port of gate/policy/neon.rs main_carries.
//! Read complete ranges locally so no API comparison can be truncated.
use crate::{
    git::{GitWorkspace, MOST_LIST, full_head},
    redact::single_line,
    review_facts::MainFact,
    standing::Unmet,
};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

pub(crate) async fn files(
    ws: &GitWorkspace,
    base: &str,
    to: &str,
    removed: bool,
) -> Result<BTreeSet<String>> {
    ensure!(
        full_head(base) && full_head(to),
        "invalid Git comparison endpoints"
    );
    // A rename contributes both names, even when only the old path is sensitive.
    let mut args = vec![
        "diff",
        "-z",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "--no-ext-diff",
    ];
    if removed {
        args.push("--diff-filter=D")
    }
    args.extend([base, to, "--"]);
    let paths = ws
        .run_checked_limited(&args, "the change's path list", MOST_LIST)
        .await?;
    ensure!(
        paths.is_empty() || paths.ends_with('\0'),
        "incomplete Git paths"
    );
    paths
        .split_terminator('\0')
        .map(|path| {
            ensure!(!path.is_empty(), "empty Git path");
            Ok(path.to_owned())
        })
        .collect()
}

pub(crate) async fn comparison(
    ws: &GitWorkspace,
    main: &str,
    head: &str,
) -> Result<(String, BTreeSet<String>)> {
    ensure!(full_head(main) && full_head(head), "not a full commit");
    ensure!(
        ws.run_checked(&["rev-parse", "--is-shallow-repository"], None, None)
            .await?
            .trim()
            == "false",
        "incomplete Git history"
    );
    let bases = ws
        .run_checked_limited(
            &["merge-base", "--all", main, head],
            "the change's commit list",
            MOST_LIST,
        )
        .await?;
    let mut bases = bases.lines();
    let Some(base) = bases.next().filter(|s| full_head(s)) else {
        anyhow::bail!("no merge base")
    };
    ensure!(bases.next().is_none(), "ambiguous merge base");
    Ok((base.into(), files(ws, base, head, false).await?))
}

pub async fn main_carries(
    ws: &GitWorkspace,
    head: &str,
    reviewed: &str,
    main: &str,
    global: &[String],
) -> Result<MainFact> {
    ensure!(
        [head, reviewed, main].into_iter().all(full_head),
        "not a full commit"
    );
    if reviewed == main {
        return Ok(MainFact::Current);
    }
    if !ws.is_ancestor(reviewed, main).await? {
        return Ok(MainFact::NotCarried("reviewed base is not on main".into()));
    }
    // Endpoint diffs miss a head commit main took and then reverted.
    let mut ranges = Vec::new();
    for base in [reviewed, main] {
        let commits = match ws
            .run_checked_limited(
                &["rev-list", "--topo-order", &format!("{base}..{head}")],
                "the change's commit list",
                MOST_LIST,
            )
            .await
        {
            Ok(commits) => commits,
            Err(e) if base == reviewed && e.is::<Unmet>() => {
                return Ok(MainFact::NotCarried(
                    "too many commits between the review and the head".into(),
                ));
            }
            Err(e) => return Err(e),
        };
        ranges.push(commits.lines().map(String::from).collect::<BTreeSet<_>>());
    }
    if ranges[0] != ranges[1] {
        return Ok(MainFact::NotCarried(
            "the head holds commits main took since the review".into(),
        ));
    }
    let (base, mine) = comparison(ws, main, head).await?;
    if mine.is_empty() {
        return Ok(MainFact::NotCarried(
            "the head changes no file against main".into(),
        ));
    }
    let theirs = match files(ws, reviewed, main, false).await {
        Ok(theirs) => theirs,
        Err(e) if e.is::<Unmet>() => {
            return Ok(MainFact::NotCarried(
                "main changed too many paths since the review".into(),
            ));
        }
        Err(e) => return Err(e),
    };
    let moved: Vec<_> = theirs
        .iter()
        .filter(|t| mine.contains(*t) || global.iter().any(|g| t.starts_with(g)))
        .take(3)
        .cloned()
        .collect();
    if !moved.is_empty() {
        return Ok(MainFact::NotCarried(single_line(
            &format!("main changed {}", moved.join(" ")),
            256,
        )));
    }
    let gone_paths = match files(ws, &base, main, true).await {
        Ok(paths) => paths,
        Err(e) if e.is::<Unmet>() => {
            return Ok(MainFact::NotCarried(
                "main removed too many paths since the review".into(),
            ));
        }
        Err(e) => return Err(e),
    };
    let renamed: Vec<_> = gone_paths
        .into_iter()
        .filter(|gone| mine.iter().any(|path| moves_with(path, gone)))
        .take(3)
        .collect();
    if renamed.is_empty() {
        Ok(MainFact::Disjoint)
    } else {
        Ok(MainFact::NotCarried(single_line(
            &format!("main moved or removed {}", renamed.join(" ")),
            256,
        )))
    }
}
/// Whether a merge can move `path` when main removes `gone`: the same path,
/// or a path in `path`'s directory, which Git's directory rename detection
/// follows. A file at the top level moves only with itself.
fn moves_with(path: &str, gone: &str) -> bool {
    path == gone
        || path
            .rsplit_once('/')
            .is_some_and(|(dir, _)| gone.strip_prefix(dir).is_some_and(|r| r.starts_with('/')))
}
#[test]
fn a_removal_moves_the_same_path_and_its_directory_only() {
    assert!(moves_with("big.txt", "big.txt"));
    assert!(moves_with("src/a.rs", "src/b.rs"));
    assert!(moves_with("src/a.rs", "src/sub/b.rs"));
    assert!(!moves_with("big.txt", "other.txt"));
    assert!(!moves_with("src/a.rs", "srcx/b.rs"));
    assert!(!moves_with("src/a.rs", "lib/a.rs"));
}
