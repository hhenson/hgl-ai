//! Commits and pushes against a local bare "remote" (no network). Pushes are counted by a
//! `git` wrapper that logs each `push` it runs, and fails pushes while `<root>/push-off`
//! exists and `ls-remote` while `<root>/remote-off` does. `<root>/on-diff`, when present,
//! runs once at the step's `diff --cached --quiet`: another process acting mid-step.
//! `<root>/ancestry-off` fails the next `merge-base` once.
//! `<root>/at-<arg>` runs once before the step's next git with that argument.

#[cfg(feature = "integration")]
use std::path::{Path, PathBuf};
#[cfg(feature = "integration")]
use std::sync::{Arc, Barrier};

/// hgl-ai#907: the private index a step stages into keeps the index's timestamp. Git
/// content-checks entries written in the same tick as the index; a copy stamped "now"
/// drops every entry from that check, and a change that leaves the size unchanged (made
/// within the timestamp's granularity) is then missed by `git add`.
#[test]
fn a_staged_copy_keeps_the_index_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index");
    std::fs::write(&index, b"DIRC stub").unwrap();
    let to = dir.path().join("staged");
    staging_copy(dir.path(), &to).unwrap();
    let stamp = std::fs::metadata(&index).unwrap().modified().unwrap();
    assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), stamp);
}

use super::*;
#[cfg(feature = "integration")]
use crate::Trees;
#[cfg(feature = "integration")]
use crate::testing::{commit, git, remote};

/// Run an async step to its end from a plain test thread.
#[cfg(feature = "integration")]
trait Now: Future + Sized {
    fn now(self) -> Self::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(self)
    }
}
#[cfg(feature = "integration")]
impl<F: Future> Now for F {}

#[cfg(feature = "integration")]
struct Env {
    _dir: tempfile::TempDir,
    git: crate::Git,
    seed: PathBuf,
    pushes: PathBuf,
    root: PathBuf,
    trees: Trees,
    dir: PathBuf,
    file: TaskFile,
}

#[cfg(feature = "integration")]
fn rules() -> Rules {
    let mut r = Rules::new().unwrap();
    r.max_file_bytes = 64;
    r
}

#[cfg(feature = "integration")]
fn stamp() -> Stamp {
    Stamp {
        seat: "w1".into(),
        family: "claude".into(),
        model: "claude-opus-5-5".into(),
    }
}

/// Each rule by its name, and the advice breaks none of them.
#[test]
fn every_hygiene_rule_has_a_name_and_the_advice_breaks_none() {
    let rules = Rules::new().unwrap();
    let name = |all: &[Rule], text: &str| {
        let rule = all.iter().find(|r| r.finds.is_match(text));
        rule.map(|r| r.name)
    };
    // Built at run time so this source holds no local path.
    for (path, rule) in [
        (["/", "home/someone"].concat(), "home-path"),
        (["/", "Users/someone"].concat(), "home-path"),
        (["/", "tmp/claude-1"].concat(), "session-path"),
    ] {
        assert_eq!(
            name(&rules.lines, &format!("let p = \"{path}\";")),
            Some(rule)
        );
    }
    for (file, rule) in [
        ("a/__pycache__/b", "cache-file"),
        ("a.pyc", "cache-file"),
        ("target/debug/a", "build-output"),
        ("a.keep/b", "leftover-file"),
        ("a.orig", "leftover-file"),
        ("a.rej", "leftover-file"),
        (".venv/bin/a", "virtual-env"),
        ("a.log", "log-file"),
    ] {
        assert_eq!(name(&rules.files, file), Some(rule), "{file}");
    }
    assert_eq!(name(&rules.lines, HYGIENE), None);
    assert!(!HYGIENE.contains('\n'));
}

#[test]
fn a_refused_commit_is_told_by_rule_file_and_line() {
    let rules = Rules::new().unwrap();
    let mut hits = Hits::default();
    hits.push(&rules.lines[0], "src/report.rs", Some(84));
    hits.push(&rules.files[4], "a.orig", None);
    let event = hits.event("turn-1");
    assert_eq!(event["kind"], "evt.roles.blocked");
    assert_eq!(
        event["body"]["commit_refused"],
        json!({"turn":"turn-1","at":[
            {"rule":"home-path","path":"src/report.rs","line":84},
            {"rule":"leftover-file","path":"a.orig"}]})
    );
    let text = event["body"]["text"].as_str().unwrap();
    assert!(
        text.contains("home-path at src/report.rs:84, leftover-file at a.orig."),
        "{text}"
    );
    assert!(text.contains(HYGIENE), "{text}");
    for _ in 0..MAX_NAMED {
        hits.push(&rules.files[4], "b.orig", None);
    }
    let refused = &hits.event("turn-1")["body"]["commit_refused"];
    assert_eq!(refused["at"].as_array().unwrap().len(), MAX_NAMED);
    assert_eq!(refused["omitted"], 2);
}

/// hgl-ai#4242: `[roles]` with this text, for a step that another git keeps waiting.
fn busy_stop(dir: &std::path::Path, set: &str) -> Stop {
    let file = dir.join("host.toml");
    std::fs::write(&file, format!("[roles]\n{set}\n")).unwrap();
    Stop::new(
        &[
            ("HGL_AI_HOST_FILE".into(), file.into()),
            ("XDG_STATE_HOME".into(), dir.into()),
        ]
        .into(),
    )
}

#[tokio::test(start_paused = true)]
async fn a_busy_step_is_tried_again_until_the_other_git_ends() {
    let dir = tempfile::tempdir().unwrap();
    let stop = busy_stop(dir.path(), "checkout_git_retry = \"7s\"");
    let start = tokio::time::Instant::now();
    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        match tries {
            1 => Ok(Err(Refused::Busy("a git is running".into()))),
            2 => Err(TreeError::Busy("the journal is kept".into())),
            _ => Ok(Ok(tries)),
        }
    });
    assert_eq!(out.await.unwrap(), Ok(3));
    assert_eq!(start.elapsed(), Duration::from_secs(14));
}

#[tokio::test(start_paused = true)]
async fn a_busy_step_ends_with_its_limit_or_with_the_turn_and_no_other_refusal_waits() {
    let dir = tempfile::tempdir().unwrap();
    let stop = busy_stop(
        dir.path(),
        "checkout_git = \"5s\"\ncheckout_git_retry = \"2s\"",
    );
    let busy = || Ok(Err::<(), _>(Refused::Busy("a git is running".into())));
    let start = tokio::time::Instant::now();
    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        busy()
    });
    let why = out.await.unwrap().unwrap_err().to_string();
    assert!(why.contains("[roles] checkout_git is 5s"), "{why}");
    assert_eq!((tries, start.elapsed()), (4, Duration::from_secs(5)));

    // A controller's end does not wait for the limit.
    let out = while_busy(&stop, async || {
        stop.set(true);
        busy()
    });
    let why = out.await.unwrap().unwrap_err().to_string();
    assert_eq!(why, "no commit: a git is running");
    stop.set(false);

    let mut tries = 0;
    let out = while_busy(&stop, async || {
        tries += 1;
        Ok(Err::<(), _>(Refused::Blocked("detached".into())))
    });
    assert_eq!(out.await.unwrap(), Err(Refused::Blocked("detached".into())));
    assert_eq!((tries, start.elapsed()), (1, Duration::from_secs(5)));
}

/// A task tree of `demo#7` on a new branch, its turn stamped.
#[cfg(feature = "integration")]
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut git = git(&root);
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "bot"),
        ("GIT_AUTHOR_EMAIL", "bot@example.invalid"),
        ("GIT_COMMITTER_NAME", "bot"),
        ("GIT_COMMITTER_EMAIL", "bot@example.invalid"),
    ] {
        git.env.push((k.into(), v.into()));
    }
    let (_bare, seed) = remote(&git, &root, "demo");
    let pushes = root.join("pushes.log");
    let wrapper = root.join("git-wrapper");
    // Written under a private name and renamed into place: the published path is never
    // open for writing, so an exec cannot meet it mid-write with ETXTBSY (a flake the
    // build saw on a Linux builder under load, hgl-ai#864).
    let published = root.join("git-wrapper.tmp");
    std::fs::write(
        &published,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  if [ -f "{r}/at-$a" ]; then mv "{r}/at-$a" "{r}/at-$a.run"; sh "{r}/at-$a.run"; break; fi
done
for a in "$@"; do
  case "$a" in
    push) [ -f '{r}/push-off' ] && {{ echo 'fatal: unable to access origin' >&2; exit 128; }}
          echo push >> '{p}'; break;;
    ls-remote) [ -f '{r}/remote-off' ] && {{ echo 'fatal: unable to access origin' >&2; exit 128; }}; break;;
    merge-base) if [ -f '{r}/ancestry-off' ]; then rm '{r}/ancestry-off'; echo 'fatal: bad object' >&2; exit 128; fi; break;;
    --cached) case " $* " in *" --quiet "*) ;; *) break;; esac
      if [ -f '{r}/on-diff' ]; then mv '{r}/on-diff' '{r}/on-diff.run'; sh '{r}/on-diff.run'; fi; break;;
  esac
done
exec git "$@"
"#,
            p = pushes.display(),
            r = root.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&published, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::rename(&published, &wrapper).unwrap();
    let mut counted = git.clone();
    counted.program = wrapper;
    let task = root.join("work/task");
    let src = task.join("src");
    std::fs::create_dir_all(&task).unwrap();
    git.run(&task, ["clone", "--quiet", _bare.to_str().unwrap(), "src"])
        .unwrap();
    git.run(&src, ["checkout", "-qb", "topic"]).unwrap();
    let file = TaskFile {
        repo: "demo".into(),
        issue: 7,
        branch: Some("topic".into()),
        local_branch: None,
        review: false,
        start: git.run(&src, ["rev-parse", "HEAD"]).unwrap().trim().into(),
    };
    let trees = Trees::new(src, counted);
    trees.work_begin(&task, stamp()).unwrap();
    Env {
        _dir: dir,
        git,
        seed,
        pushes,
        root,
        trees,
        dir: task,
        file,
    }
}

#[cfg(feature = "integration")]
impl Env {
    fn src(&self) -> PathBuf {
        self.dir.join("src")
    }
    fn branch(&self) -> &str {
        self.file.branch.as_deref().unwrap()
    }
    fn pushes(&self) -> usize {
        std::fs::read_to_string(&self.pushes)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    fn write(&self, name: &str, text: &str) {
        let p = self.src().join(name);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(p, text).unwrap();
    }
    fn head(&self) -> String {
        self.rev(&self.src(), "HEAD")
    }
    fn rev(&self, at: &Path, rev: &str) -> String {
        self.git.run(at, ["rev-parse", rev]).unwrap().trim().into()
    }
    /// Origin's branch, read from the seed checkout.
    fn origin(&self) -> Option<String> {
        let out = self
            .git
            .run(
                &self.seed,
                [
                    "ls-remote",
                    "origin",
                    &format!("refs/heads/{}", self.branch()),
                ],
            )
            .unwrap();
        out.split_whitespace().next().map(str::to_string)
    }
    fn status(&self) -> String {
        self.git
            .run(&self.src(), ["status", "--porcelain"])
            .unwrap()
    }
    fn turn_end(&self) -> std::result::Result<Done, Refused> {
        self.trees
            .work_turn_end(&self.dir, &self.file, &rules())
            .now()
            .unwrap()
    }
    fn checkpoint(&self, msg: &str) -> std::result::Result<Done, Refused> {
        self.trees
            .work_checkpoint(&self.dir, &self.file, msg, &rules())
            .now()
            .unwrap()
    }
    fn record(&self) -> WorkRecord {
        read_work(&self.dir).unwrap()
    }
}

crate::integration_items!("src_work_tests.rs");

#[test]
fn added_lines_are_numbered_in_the_new_file() {
    // The second header carries the trailing tab git writes after a name with a space;
    // sections, not header names, identify the files.
    let diff = "diff --git a.txt a.txt\n--- a.txt\n+++ a.txt\n@@ -1 +1,2 @@\n-old\n+new\n+++x\n@@ -5,0 +7 @@\n+seven\ndiff --git two words two words\n--- two words\t\n+++ two words\t\n@@ -0,0 +1 @@\n+b1\n";
    let (added, sections) = added_lines(diff);
    assert_eq!(sections, 2);
    let got: Vec<_> = added
        .into_iter()
        .map(|(i, l, t)| format!("{i}:{l}:{t}"))
        .collect();
    assert_eq!(got, ["0:1:new", "0:2:++x", "0:7:seven", "1:1:b1"]);
}

#[cfg(feature = "integration")]
impl Env {
    fn flag(&self, name: &str, on: bool) {
        let p = self.root.join(name);
        if on {
            std::fs::write(p, "").unwrap();
        } else {
            std::fs::remove_file(p).unwrap();
        }
    }
    fn git_dir(&self) -> PathBuf {
        self.trees
            .git
            .checkout_git_dir(&self.src())
            .unwrap()
            .unwrap()
    }
}

/// hgl-ai#4997: the merge's own labels tell its markers, whatever their size.
#[test]
fn the_markers_of_a_merge_are_known_by_their_labels_and_the_sizes_it_used() {
    let (main, base) = ("a1".repeat(20), "b2".repeat(20));
    let short = &base[..7];
    for n in [1, 3, 7, 8, 10] {
        let mut labels = Labels {
            heads: vec![main.clone()],
            bases: vec![base.clone()],
            sizes: Some([n].into()),
        };
        let line = |c: &str, label: &str| format!("{} {label}", c.repeat(n));
        let mark = |c: &str, label: &str| labels.mark(&line(c, label));
        assert!(mark("<", "HEAD") && mark("<", "HEAD:old name") && mark("<", "HEAD\r"));
        assert!(mark(">", &main) && mark(">", &format!("{main}:new")));
        assert!(mark("=", &main) && mark("=", &format!("{main}\r")));
        assert!(!mark("=", "HEAD") && !mark("=", "") && !labels.mark(&"=".repeat(n)));
        assert!(mark("|", short) && mark("|", &format!("{short}:old")));
        assert!(mark("|", "merged common ancestors") && mark("|", "empty tree"));
        assert!(!mark("<", "HEADER") && !mark(">", "HEAD") && !mark(">", &base));
        assert!(!mark("|", "cell") && !mark("|", &main[..7]) && !mark("|", ""));
        assert!(!labels.mark("") && !labels.mark("HEAD") && !labels.mark("<<<HEAD"));
        // Text of another size is a quote, or a shell's redirection.
        assert!(!labels.mark(&format!("{} {main}", ">".repeat(n + 1))));
        assert!(!labels.mark(&format!("{} HEAD", "<".repeat(n + 1))));
        // Where the sizes are not known, the label tells.
        labels.sizes = None;
        assert!(labels.mark(&line("<", "HEAD")));
        labels.sizes = Some(Default::default());
        assert!(
            !labels.mark(&line("<", "HEAD")),
            "a merge without a conflict"
        );
    }
}

/// hgl-ai#4997: a merged file can be more than the memory holds, and a marker of any length.
#[test]
fn the_sizes_of_a_merge_are_those_of_its_whole_conflicts() {
    use std::collections::BTreeSet;
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let sizes = |text: &[u8]| labels.written(text).unwrap();
    let open = |n: usize| format!("{} HEAD", "<".repeat(n));
    let end = |n: usize| format!("{} {main}", ">".repeat(n));
    for n in [1, 7, 4096, 10_000] {
        // A quote of the merged commit closes nothing, and the last line needs no end.
        let quoted = format!("> {main}\n{}\r\nx\n{}", open(n), end(n));
        assert_eq!(sizes(quoted.as_bytes()), BTreeSet::from([n]));
    }
    let path = "name ".repeat(1000);
    let two = [
        open(7),
        end(7),
        format!("{}:{path}", open(8)),
        format!("{}:{path}", end(8)),
    ];
    assert_eq!(sizes(two.join("\n").as_bytes()), BTreeSet::from([7, 8]));
    for none in [
        String::new(),
        format!("{}\n{}\n", open(7), end(8)),
        format!("{}\nx{}\n", open(7), end(7)),
        format!("{}\n>x{}\n", open(7), end(7)),
        format!("{}\n>>>>>>> side\n", open(7)),
        format!("{}\n>>>>>>>{main}\n", open(7)),
    ] {
        assert!(sizes(none.as_bytes()).is_empty(), "{none}");
    }
}

/// hgl-ai#5056: which `===` line is Git's, where a side's text has one of the same length.
#[test]
fn the_separator_of_a_conflict_is_labeled_and_a_side_s_own_line_is_not() {
    let (main, base) = ("a1".repeat(20), "b2".repeat(20));
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![base.clone()],
        sizes: None,
    };
    let conflict = |n: usize, [ours, common, theirs]: [&str; 3], separator: &str| {
        let line = |c: &str| c.repeat(n);
        format!(
            "{} HEAD\n{ours}{} {}\n{common}{separator}\n{theirs}{} {main}\n",
            line("<"),
            line("|"),
            &base[..7],
            line(">"),
        )
    };
    let title = |t: &str| format!("{t}\n=======\n");
    let (ours, old, new) = (title("Ours"), title("Old"), title("New"));
    let quote = format!("<<<<<<< HEAD\n{new}");
    let (ours, old, new, quote) = (&ours[..], &old[..], &new[..], &quote[..]);
    let many: String = (0..100).map(|n| title(&format!("Title {n}"))).collect();
    let many = &many[..];
    for (n, sides) in [
        (7, ["o\n", "b\n", "t\n"]),
        (1, ["o\n", "b\n", "t\n"]),
        (4096, ["o\n", "b\n", "t\n"]),
        (7, [ours, "", ""]),
        (7, [ours, old, "t\n"]),
        (7, [ours, "b\n", new]),
        (7, [ours, old, new]),
        (7, ["o\n", "", new]),
        (7, ["o\n", "b\n", quote]),
        (7, ["o\n", "b\n", many]),
    ] {
        let bare = "=".repeat(n);
        let label = format!("{bare} {main}");
        let around = |separator: &str| {
            let conflict = conflict(n, sides, separator);
            format!("Top\n{bare}\n{conflict}End\n{bare}\n{conflict}")
        };
        let known = Some((sides[1].as_bytes(), sides[2].as_bytes()));
        let labeled = |text: &str| {
            let out = labels.separated(text.as_bytes(), &[n].into(), &main, known);
            out.map(|text| String::from_utf8(text).unwrap())
        };
        assert_eq!(labeled(&around(&bare)), Some(around(&label)), "{sides:?}");
        let crlf = |text: String| text.replace('\n', "\r\n");
        assert_eq!(labeled(&crlf(around(&bare))), Some(crlf(around(&label))));
        assert_eq!(labeled(&title("Top")), None);
    }

    // Where the sides are not known or do not tell, no line that can be Git's is left out.
    let text = conflict(7, ["o\n", old, new], "=======");
    for unknown in [None, Some((&b"x\n"[..], &b"y\n"[..]))] {
        let out = labels.separated(text.as_bytes(), &[7].into(), &main, unknown);
        let out = String::from_utf8(out.unwrap()).unwrap();
        assert_eq!(out.matches(&format!("======= {main}\n")).count(), 3);
    }
}

/// hgl-ai#5056: repeated lines are not compared again from each place where they begin. In
/// pairs, this would be 10 billion lines.
#[test]
fn the_separator_is_found_in_a_long_text_of_one_line() {
    let same = |n: usize| vec![&b"x"[..]; n];
    let separator = &b"======="[..];
    let mut part = same(100_000);
    part.extend([&b"Title"[..], separator]);
    let mut theirs = same(200_000);
    theirs.extend(&part);
    let mut common = same(200_000);
    common.push(b"base");
    let mut lines = vec![&b"base"[..], separator];
    lines.extend(&part);
    assert_eq!(separators_of(&lines, 7, Some(&(common, theirs))), [1]);

    let text =
        |t: &'static str| -> Vec<&'static [u8]> { t.split(' ').map(str::as_bytes).collect() };
    for (part, of, wanted) in [
        ("a b", "a a b", 2),
        ("a a b", "a a a b", 3),
        ("a b a b c", "a b a b a b c", 5),
        ("a b c", "b c a b", 2),
        ("a b", "b c", 0),
    ] {
        assert_eq!(
            longest_start(&text(part), &text(of)),
            wanted,
            "{part}: {of}"
        );
    }
    assert_eq!(
        (longest_start(&[], &same(1)), longest_start(&same(1), &[])),
        (0, 0)
    );
}

/// hgl-ai#5056: a quoted marker names no path outside a conflict, and none that no command
/// can take.
#[test]
fn the_paths_of_the_sides_are_those_that_a_conflict_names() {
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let paths = |text: &str| {
        let (common, theirs) = labels.paths(text.as_bytes(), &[7].into());
        let text = |p: &[u8]| String::from_utf8(p.to_vec()).unwrap();
        (
            common.into_iter().map(text).collect::<Vec<_>>(),
            theirs.map(text),
        )
    };
    let base = "||||||| empty tree";
    let conflict = |common: &str, theirs: &str| {
        format!("<<<<<<< HEAD:o\n{base}{common}\n=======\n>>>>>>> {main}{theirs}\n")
    };
    let quoted = format!("{base}:../quote\n>>>>>>> {main}:quote\n");
    let real = conflict(":b: c", ":t");
    let wanted = (vec!["b: c".to_string()], Some("t".to_string()));
    assert_eq!(paths(&format!("{quoted}{real}{quoted}")), wanted);
    for none in [
        "".to_string(),
        ":a\0b".into(),
        format!(":{}", "x".repeat(4097)),
    ] {
        assert_eq!(paths(&conflict(&none, &none)), (vec![], None));
    }
}

/// hgl-ai#5056: a conflict in the merged text of another one, each with its own size.
#[test]
fn a_conflict_in_another_one_leaves_no_separator_without_a_label() {
    let main = "a1".repeat(20);
    let labels = Labels {
        heads: vec![main.clone()],
        bases: vec![],
        sizes: None,
    };
    let conflict = |n: usize, ours: &str, label: &str| {
        let line = |c: &str| c.repeat(n);
        format!(
            "{} HEAD\n{ours}{} empty tree\n{}{label}\nt\n{} {main}\n",
            line("<"),
            line("|"),
            line("="),
            line(">"),
        )
    };
    let both = |label: &str| conflict(7, &conflict(8, "o\n", label), label);
    let out = labels.separated(both("").as_bytes(), &[7, 8].into(), &main, None);
    let out = String::from_utf8(out.unwrap()).unwrap();
    assert_eq!(out, both(&format!(" {main}")));
}

#[test]
fn a_file_that_git_cannot_read_is_an_error_and_not_an_empty_one() {
    let f = crate::scripted::fixture();
    let read = || {
        let blob = args(&["cat-file", "blob", "x"]);
        f.trees.git.read(&f.dir.join("src"), &blob, |text| {
            let mut all = String::new();
            text.read_to_string(&mut all).map(|_| all)
        })
    };
    f.script.expect(&[("cat-file blob x", 0, "text")]);
    assert_eq!(read().unwrap(), "text");
    f.script.expect(&[("cat-file blob x", 128, "")]);
    let why = read().unwrap_err();
    assert!(
        matches!(
            why,
            TreeError::Git {
                code: Some(128),
                ..
            }
        ),
        "{why}"
    );
    f.script.done();
}

#[cfg(feature = "integration")]
impl Env {
    /// A step stopped at `until`, as a bridge killed there would be.
    ///
    /// The step stops only while committing a change, so the caller must leave one it
    /// cannot miss: a change of the same size as the index's entry for the path, made
    /// in the entry's timestamp tick, matches the entry's stat and `git add` skips it
    /// without a content check (the racy-clean window, hgl-ai#864; the staging copy's
    /// preserved timestamp keeps the check in force, hgl-ai#907). The step then finishes
    /// instead of stopping, as `a_merge_cannot_start_while_a_recovery_holds_the_index` did
    /// on a Linux builder. Write a different-size change.
    fn stopped_at(&self, until: Until) {
        assert!(
            self.trees
                .work_step(&self.dir, &self.file, None, &rules(), until)
                .now()
                .is_err()
        );
    }
    /// Run `script` once at the next step's `diff --cached --quiet`.
    fn on_diff(&self, script: &str) {
        std::fs::write(self.root.join("on-diff"), script).unwrap();
    }
    /// A shell line that moves the tree's branch to `to`, as another process would.
    fn move_branch(&self, to: &str) -> String {
        format!(
            "env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{}' update-ref refs/heads/{} {to}\n",
            self.src().display(),
            self.file.local().unwrap()
        )
    }
}

#[cfg(feature = "integration")]
impl Env {
    fn owed_ref(&self) -> Option<String> {
        let r = format!("{OWED_REF}/{}", self.file.local().unwrap());
        self.git
            .output(&self.src(), ["rev-parse", "--verify", "--quiet", &r])
            .unwrap()
            .ok
            .then(|| self.rev(&self.src(), &r))
    }
}

#[cfg(feature = "integration")]
impl Env {
    /// Run `script` once before the step's next git with `arg`.
    fn at(&self, arg: &str, script: &str) {
        std::fs::write(self.root.join(format!("at-{arg}")), script).unwrap();
    }
    /// A shell line running git in the checkout as a user would.
    fn user_git(&self, cmd: &str) -> String {
        format!(
            "env -u GIT_INDEX_FILE -u GIT_DIR -u GIT_WORK_TREE git -C '{}' -c user.name=u -c user.email=u@example.invalid {cmd}\n",
            self.src().display()
        )
    }
    fn branch_tip(&self) -> String {
        self.rev(
            &self.src(),
            &format!("refs/heads/{}", self.file.local().unwrap()),
        )
    }
}

#[cfg(feature = "integration")]
impl Env {
    /// A script that runs `cmd` as a user would and records its exit code in `<name>` and
    /// its stderr in `<name>.err`; and the check that it failed on one of git's locks.
    fn tried(&self, cmd: &str, name: &str) -> String {
        let out = self.root.join(name);
        format!(
            "{} 2>'{}.err'; echo $? > '{}'\n",
            self.user_git(cmd).trim_end(),
            out.display(),
            out.display()
        )
    }
    fn failed_on_a_lock(&self, name: &str) {
        let out = self.root.join(name);
        let code = std::fs::read_to_string(&out).unwrap();
        let err = std::fs::read_to_string(out.with_extension("err")).unwrap_or_default();
        assert_ne!(code.trim(), "0", "{name} ran: {err}");
        assert!(
            err.contains(".lock': File exists"),
            "{name} failed otherwise: {err}"
        );
    }
}

#[cfg(feature = "integration")]
impl Env {
    /// The task branch's ref lock in the clone, as a git holding it would leave it.
    fn branch_ref_lock(&self) -> PathBuf {
        let p = self
            .root
            .join("work/task/src/.git/refs/heads")
            .join(format!("{}.lock", self.file.local().unwrap()));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        p
    }
}

/// A git process running in the checkout until [`Writer::finish`]: a checkout or abort
/// paused past its index write, as a still-active writer.
#[cfg(feature = "integration")]
struct Writer(std::process::Child);

#[cfg(feature = "integration")]
impl Writer {
    fn start(e: &Env) -> Writer {
        Writer(
            std::process::Command::new("git")
                .current_dir(e.src())
                .args(["cat-file", "--batch"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn finish(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

#[cfg(feature = "integration")]
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// hgl-ai#4572: Git would remove these, with what they hold, to write the file.
#[test]
fn a_file_is_not_put_back_over_what_else_stands_there() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path();
    std::fs::create_dir_all(src.join("a/dir")).unwrap();
    std::fs::write(src.join("a/file"), "x").unwrap();
    std::os::unix::fs::symlink("a", src.join("link")).unwrap();
    for (file, way) in [
        ("a/file", None),
        ("a/new", None),
        ("no/such/file", None),
        ("link", None),
        ("a", Some("a")),
        ("a/dir", Some("a/dir")),
        ("a/file/b/c", Some("a/file")),
        ("link/file", Some("link")),
    ] {
        assert_eq!(
            obstacle(src, Path::new(file)).unwrap().as_deref(),
            way,
            "{file}"
        );
    }
}

#[cfg(feature = "integration")]
impl Env {
    /// The branch and main with a submodule at `dep`, checked out at the first of two commits.
    fn with_dep(&self) -> (String, String) {
        let dep = self.src().join("dep");
        std::fs::create_dir(&dep).unwrap();
        self.git
            .run(&dep, ["init", "--quiet", "-b", "main"])
            .unwrap();
        let old = commit(&self.git, &dep, "s.txt", "1\n", "s1");
        let new = commit(&self.git, &dep, "s.txt", "2\n", "s2");
        self.git
            .run(&dep, ["checkout", "--quiet", "--detach", &old])
            .unwrap();
        self.turn_end().unwrap();
        for args in [
            ["fetch", "--quiet", "origin", self.branch()],
            ["merge", "--quiet", "--ff-only", "FETCH_HEAD"],
        ] {
            self.git.run(&self.seed, args).unwrap();
        }
        (old, new)
    }
    /// Commit what the seed's index has, or its last commit, as origin's main.
    fn land(&self, staged: &[&str]) -> String {
        if !staged.is_empty() {
            self.git.run(&self.seed, staged).unwrap();
            self.git
                .run(&self.seed, ["commit", "--quiet", "-m", "main moved"])
                .unwrap();
        }
        self.git
            .run(&self.seed, ["push", "--quiet", "origin", "main"])
            .unwrap();
        let base = self.rev(&self.seed, "HEAD");
        self.trees.on_main(&base).now().unwrap();
        base
    }
    /// Main's merge as a model was shown it.
    fn shown(&self, base: &str) {
        let merged = self
            .trees
            .merge_main(&self.dir, base, MergeFor::SentBack)
            .unwrap();
        assert_eq!(merged, Merged::Yes);
        let mut rec = self.record();
        rec.merging.as_mut().unwrap().shown = true;
        write_work(&self.dir, &rec).unwrap();
    }
    fn ready(&self) -> std::result::Result<(), String> {
        let head = self.head();
        self.trees.check_ready(&self.dir, &self.file, &head).now()
    }
}
