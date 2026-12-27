//! A local source whose current tip fails. Fetching the older commit must
//! run its own two steps and publish that commit's output.
use std::{fs, path::Path, process::Command};

pub const ABSENT: &str = "ffffffffffffffffffffffffffffffffffffffff";

pub(crate) fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=.git/no-hooks",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub fn commit(root: &Path, recipe: &str) -> String {
    hgl_ai_builder::Recipe::parse(recipe).unwrap();
    fs::write(root.join("recipe.toml"), recipe).unwrap();
    git(root, &["add", "recipe.toml"]);
    git(root, &["commit", "-qm", "recipe"]);
    git(root, &["rev-parse", "HEAD"])
}

pub fn revisions(root: &Path) -> (String, String) {
    fs::create_dir(root).unwrap();
    git(root, &["init", "--quiet", "--template="]);
    let good = commit(
        root,
        r#"
repo = "tiny"
[[step]]
name = "prepare"
run.windows = '''
$head = git rev-parse HEAD
[IO.File]::WriteAllText("$env:HGL_AI_BUILD_DIR\commit.txt", $head)
Write-Output 'prepared requested revision'
'''
[[step]]
name = "collect"
needs = ["step:prepare"]
run.windows = '''
if (-not (Test-Path "$env:HGL_AI_BUILD_DIR\commit.txt")) { exit 42 }
Write-Output 'collected'
'''
artifacts = ["$HGL_AI_BUILD_DIR/*.txt"]
"#,
    );
    let bad = commit(
        root,
        r#"
repo = "tiny"
[[step]]
name = "broken"
run.windows = '''
[Console]::Error.WriteLine('failed at the new tip')
exit 37
'''
"#,
    );
    (good, bad)
}

#[test]
fn requested_commit_is_detached_and_an_unavailable_commit_never_checks_out_tip() {
    use hgl_ai_builder::revision::{check_head, checkout};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("git source");
    let (wanted, tip) = revisions(&source);
    for bad in ["HEAD", "--help", &wanted[..12], &"A".repeat(40)] {
        assert!(check_head(bad).is_err());
    }
    let tree = dir.path().join("working tree");
    fs::create_dir(&tree).unwrap();
    checkout(&tree, source.as_os_str(), wanted.as_ref()).unwrap();
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), wanted);
    assert_eq!(git(&tree, &["branch", "--show-current"]), "");
    assert_eq!(git(&source, &["rev-parse", "HEAD"]), tip);
    assert!(checkout(&tree, source.as_os_str(), tip.as_ref()).is_err());

    let unavailable = dir.path().join("unavailable");
    fs::create_dir(&unavailable).unwrap();
    assert!(checkout(&unavailable, source.as_os_str(), ABSENT.as_ref()).is_err());
    assert!(!unavailable.join("recipe.toml").exists());
}

#[test]
fn unit_history_ignores_a_later_unrelated_commit_and_a_kit_lock_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    revisions(&source);
    let unit = source.join("units/sample");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("source"), "one").unwrap();
    git(&source, &["add", "units"]);
    git(&source, &["commit", "-qm", "unit"]);
    let version = git(&source, &["rev-parse", "HEAD"]);
    fs::write(unit.join("Cargo.lock"), "two").unwrap();
    fs::create_dir(source.join("kit")).unwrap();
    fs::write(source.join("kit/file"), "three").unwrap();
    git(&source, &["add", "units", "kit"]);
    git(&source, &["commit", "-qm", "kit"]);
    let head = commit(
        &source,
        "repo='demo'\nunit='sample'\n[[step]]\nname='ok'\nrun='exit 0'\n",
    );
    let tree = dir.path().join("out");
    fs::create_dir(&tree).unwrap();
    let got =
        hgl_ai_builder::revision::checkout_unit(&tree, source.as_os_str(), head.as_ref(), "sample")
            .unwrap();
    assert_eq!(got, version);
}
