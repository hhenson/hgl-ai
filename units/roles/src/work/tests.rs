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

const W: &str = "20261219T100000Z-host-a-impl-demo-12-1-1";
const OTHER: &str = "20261219T090000Z-host-a-impl-demo-12-1-0";
const E: &str = "evt-first";

fn owed(writer: Option<&str>) -> Owed {
    let mut v = json!({"turn":E});
    if let Some(writer) = writer {
        v["writer"] = json!(writer);
    }
    serde_json::from_value(v).unwrap()
}
fn by(writer: &str, start: &str) -> Option<(String, String)> {
    Some((writer.into(), start.into()))
}
fn paid_for(end: &str, writer: &str) -> Option<Checkpoint> {
    Some(Checkpoint {
        end: end.into(),
        writer: writer.into(),
        start: "s".into(),
        committed: "c".into(),
    })
}

/// hgl-ai#2976: the bridge's word stands where the journal lost its writer, or has only the
/// end's id from an earlier program.
#[test]
fn the_named_writer_owes_the_round_end_and_the_ends_id_never_does() {
    let (named, older) = (owed(Some(W)), owed(None));
    let rec = WorkRecord::default;
    let cases = [
        // The journal, its writer without the bridge's word, and the start.
        (rec(), E, "tree"),
        (
            WorkRecord {
                pushed: Some("p".into()),
                ..rec()
            },
            E,
            "p",
        ),
        (
            WorkRecord {
                active: by(W, "s"),
                ..rec()
            },
            W,
            "s",
        ),
        (
            WorkRecord {
                active: by(E, "s"),
                ..rec()
            },
            E,
            "s",
        ),
        (
            WorkRecord {
                wrote: by(W, "s"),
                ..rec()
            },
            W,
            "s",
        ),
        (
            WorkRecord {
                wrote: by(E, "s"),
                ..rec()
            },
            E,
            "s",
        ),
        (
            WorkRecord {
                checkpoint: paid_for(E, W),
                ..rec()
            },
            W,
            "s",
        ),
        (
            WorkRecord {
                checkpoint: paid_for(E, E),
                ..rec()
            },
            E,
            "s",
        ),
        (
            WorkRecord {
                checkpoint: paid_for("evt-0", OTHER),
                ..rec()
            },
            E,
            "tree",
        ),
    ];
    for (rec, alone, start) in cases {
        let got = rec.debtor(&older, "tree").unwrap();
        assert_eq!(got, by(alone, start).unwrap(), "{rec:?}");
        assert_eq!(is_writer(&got.0, &older), alone == W, "{rec:?}");
        let got = rec.debtor(&named, "tree").unwrap();
        assert_eq!(got, by(W, start).unwrap(), "{rec:?}");
        assert!(is_writer(&got.0, &named));
    }
    // What was paid last can be of a turn before: it is no conflict, and its start is not W's.
    let before = WorkRecord {
        wrote: by(OTHER, "old"),
        pushed: Some("p".into()),
        ..rec()
    };
    assert_eq!(before.debtor(&named, "tree"), Ok(by(W, "p").unwrap()));
    // An end can have an id with the form of a turn's.
    let end = Owed {
        turn: OTHER.into(),
        ..owed(None)
    };
    assert!(!is_writer(OTHER, &end) && is_writer(W, &end));
}

#[test]
fn two_writers_for_one_round_end_are_a_conflict() {
    let rec = WorkRecord::default;
    for rec in [
        WorkRecord {
            active: by(OTHER, "s"),
            ..rec()
        },
        WorkRecord {
            checkpoint: paid_for(E, OTHER),
            ..rec()
        },
        WorkRecord {
            checkpoint: paid_for(E, OTHER),
            active: by(W, "s"),
            ..rec()
        },
    ] {
        let why = rec.debtor(&owed(Some(W)), "tree").unwrap_err();
        assert!(why.contains(W) && why.contains(OTHER), "{why}");
        // The word of an older bridge names nobody to differ from.
        assert!(rec.debtor(&owed(None), "tree").is_ok());
    }
}

#[test]
fn an_unanswered_writer_is_the_one_that_the_bridge_names_or_nobody() {
    let stamp = |model: &str| Stamp {
        seat: "impl-demo#12".into(),
        family: "claude".into(),
        model: model.into(),
    };
    let left = |checkpoint| WorkRecord {
        successor: Some(Successor {
            turn: W.into(),
            start: "n".into(),
            stamp: stamp("new"),
        }),
        active: by(OTHER, "s"),
        stamp: Some(stamp("old")),
        checkpoint,
        ..WorkRecord::default()
    };
    for (checkpoint, owed, kept) in [
        (paid_for("evt-0", OTHER), Some(owed(Some(W))), true),
        (paid_for("evt-0", OTHER), Some(owed(None)), true),
        (paid_for(E, OTHER), Some(owed(Some(OTHER))), false),
        (paid_for(E, OTHER), Some(owed(None)), false),
        // By its end alone the debt would be the successor's.
        (None, Some(owed(Some(OTHER))), false),
        (None, None, false),
    ] {
        let mut rec = left(checkpoint);
        rec.settle_successor(owed.as_ref());
        assert_eq!(rec.successor, None);
        let (writer, model) = if kept {
            (by(W, "n"), "new")
        } else {
            (by(OTHER, "s"), "old")
        };
        assert_eq!((&rec.active, &rec.stamp), (&writer, &Some(stamp(model))));
    }

    // The debt keeps its first writer and stamp, and an end's id gives way.
    let debtor = by(W, "s").unwrap();
    for (active, after) in [(None, W), (by(E, "s"), W), (by(OTHER, "s"), OTHER)] {
        let mut rec = WorkRecord {
            active,
            stamp: Some(stamp("old")),
            ..WorkRecord::default()
        };
        rec.recover(&owed(Some(W)), &debtor, stamp("new"));
        assert_eq!(rec.active, by(after, "s"));
        assert_eq!(rec.stamp, Some(stamp("old")));
    }
}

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

#[test]
fn an_oversized_work_record_reports_its_size_and_limit() {
    let dir = tempfile::tempdir().unwrap();
    let empty = serde_json::to_vec(&json!({"held": ""})).unwrap();
    for size in [(1 << 20) + 1, 1_405_761] {
        let record = json!({"held": "x".repeat(size - empty.len())});
        let bytes = serde_json::to_vec(&record).unwrap();
        assert_eq!(bytes.len(), size);
        std::fs::write(dir.path().join(WORK_FILE), bytes).unwrap();
        let why = read_work(dir.path()).unwrap_err().to_string();
        assert!(
            why.contains(&format!("file has {size} bytes, over 1048576")),
            "{why}"
        );
        assert!(!why.contains("EOF while parsing"), "{why}");
    }
}

#[test]
fn a_finished_merge_forgets_its_archive_entry_without_losing_late_writes() {
    use std::io::{Seek as _, Write as _};

    let dir = tempfile::tempdir().unwrap();
    let archive_dir = dir.path().join(aside::ARCHIVES);
    std::fs::create_dir(&archive_dir).unwrap();
    let name = format!("orig.{}", aside::name_of(b"both.txt"));
    let archive = archive_dir.join(&name);
    std::fs::write(&archive, b"original\n").unwrap();
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&archive)
        .unwrap();
    let mut reader = std::fs::File::open(&archive).unwrap();
    let stat = rustix::fs::fstat(&reader).unwrap();
    let print = aside::stream_print_reader(&mut reader, stat.st_mode).unwrap();
    let mut rec = WorkRecord {
        archived: BTreeMap::from([(
            name,
            Archived {
                path: path_key(b"both.txt"),
                print,
            },
        )]),
        ..WorkRecord::default()
    };

    cleanup_archived(dir.path(), &mut rec).unwrap();
    assert!(rec.archived.is_empty());
    assert!(archive.is_file());
    writer.set_len(0).unwrap();
    writer.seek(std::io::SeekFrom::Start(0)).unwrap();
    writer.write_all(b"late edit\n").unwrap();
    writer.flush().unwrap();
    assert_eq!(std::fs::read(&archive).unwrap(), b"late edit\n");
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

/// hgl-ai#2992: a forge that takes the connection and never answers. The whole group's end
/// is `a_push_that_is_ended_takes_its_whole_group_with_it`'s, in the integration tier.
#[tokio::test(start_paused = true)]
async fn a_push_with_no_answer_ends_at_its_limit_and_stays_owed() {
    let f = crate::scripted::fixture();
    let head = "b".repeat(40);
    let rec = WorkRecord {
        branch: Some("topic".into()),
        ..Default::default()
    };
    write_work(&f.dir, &rec).unwrap();
    let push = format!("push --porcelain --no-verify origin {head}:refs/heads/topic");
    let before_push = [
        ("rev-parse --verify HEAD", 0, head.as_str()),
        ("symbolic-ref --quiet HEAD", 0, "refs/heads/topic"),
        ("ls-remote origin refs/heads/topic", 0, ""),
    ];

    f.script.expect(&before_push);
    f.script.expect_silence(&push);
    let start = tokio::time::Instant::now();
    let out = f.trees.push_checkpoint(&f.dir, &f.file, &head).await;
    let why = out.unwrap_err().to_string();
    assert!(
        why.contains("push")
            && why.ends_with("no answer within 600s: [roles] forge_answer is 600s"),
        "{why}"
    );
    assert_eq!(start.elapsed(), Duration::from_secs(600));
    f.script.done();
    let rec = read_work(&f.dir).unwrap();
    assert_eq!((rec.pending, rec.pushed), (Some(head.clone()), None));

    // One push more, and nothing is owed.
    f.script.expect(&before_push);
    f.script.expect(&[
        (&push, 0, ""),
        ("update-ref -d refs/hgl-ai/owed/topic", 0, ""),
        ("status --porcelain=v1", 0, ""),
    ]);
    let out = f.trees.push_checkpoint(&f.dir, &f.file, &head).await;
    assert_eq!(out.unwrap(), Ok(true));
    f.script.done();
    let rec = read_work(&f.dir).unwrap();
    assert_eq!((rec.pending, rec.pushed), (None, Some(head)));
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

fn run_with_swap_hook<T>(hook: impl FnMut(SwapPoint<'_>) + 'static, run: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            ON_SWAP.with(|h| *h.borrow_mut() = None);
        }
    }
    ON_SWAP.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let _clear = Clear;
    run()
}

fn prepare_stage(git_dir: &std::path::Path, files: &[(&str, &[u8], &[u8])]) -> LabelStage {
    let stage = LabelStage::new(git_dir).unwrap();
    for (rel, expected, labeled) in files {
        let exp = stage.expected.join(rel);
        let lab = stage.labeled.join(rel);
        if let Some(p) = exp.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        if let Some(p) = lab.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&exp, expected).unwrap();
        std::fs::write(&lab, labeled).unwrap();
    }
    stage
}

fn swap(
    src: &std::path::Path,
    dir: &std::path::Path,
    rec: &mut WorkRecord,
    stage: &LabelStage,
    paths: &[&[u8]],
) -> Result<Labeled> {
    replace_labeled_files(src, dir, rec, stage, paths)
}

fn merging_record() -> WorkRecord {
    WorkRecord {
        merging: Some(Merging {
            base: "a1".repeat(20),
            tree: None,
            shown: false,
            accepted: false,
            undoing: false,
            restoring: None,
            head: None,
            labeled: None,
            dirty: BTreeSet::new(),
            ignored: vec![],
            sizes: None,
        }),
        ..Default::default()
    }
}

/// hgl-ai#5681: untouched regular files (including nested, executable, and many files) are
/// replaced, while modified bytes, mode changes, deletions, non-regular or symlinked paths
/// are preserved and marked dirty.
#[test]
fn replace_labeled_files_replaces_untouched_and_preserves_changes() {
    use std::os::unix::fs::PermissionsExt;

    // Happy path: regular file + nested executable file.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(src.join("dir")).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), b"orig\n").unwrap();
        std::fs::write(src.join("dir/run.sh"), b"orig-sh\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("both.txt", b"orig\n", b"labeled\n"),
                ("dir/run.sh", b"orig-sh\n", b"labeled-sh\n"),
            ],
        );
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("dir/run.sh"), exec.clone()).unwrap();
        let exp_sh = stage.expected.join("dir/run.sh");
        std::fs::set_permissions(exp_sh, exec.clone()).unwrap();
        let lab_sh = stage.labeled.join("dir/run.sh");
        std::fs::set_permissions(lab_sh, exec).unwrap();
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice(), b"dir/run.sh".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Done);
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), b"labeled\n");
        let got = std::fs::read(src.join("dir/run.sh")).unwrap();
        assert_eq!(got, b"labeled-sh\n");
        let mode = std::fs::metadata(src.join("dir/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(rec.merging.as_ref().unwrap().restoring.is_none());
        assert!(rec.merging.as_ref().unwrap().dirty.is_empty());
        cleanup_archived(dir.path(), &mut rec).unwrap();
        assert!(!dir.path().join(aside::HELD).exists());
    }

    // Executable mode change (`chmod +x` on a 100644 file) is detected and preserved.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), b"orig\n").unwrap();
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("both.txt"), exec).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        let mode = std::fs::metadata(src.join("both.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), b"orig\n");
        let dirty = &rec.merging.as_ref().unwrap().dirty;
        assert!(dirty.contains(&path_key(b"both.txt")));
    }

    // Same-length and different-length concurrent edits are preserved.
    for edited in [&b"mine\n"[..], &b"longer edit\n"[..]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("both.txt"), edited).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert_eq!(std::fs::read(src.join("both.txt")).unwrap(), edited);
        let dirty = &rec.merging.as_ref().unwrap().dirty;
        assert!(dirty.contains(&path_key(b"both.txt")));
    }

    // Deleted file is not recreated.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert!(!src.join("both.txt").exists());
    }

    // Symlink in place of file is never followed or overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        let outside = dir.path().join("outside.txt");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(&outside, b"orig\n").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("both.txt")).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert!(
            src.join("both.txt")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"orig\n");
    }

    // Directory in place of file is preserved with its contents.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(src.join("both.txt")).unwrap();
        std::fs::write(src.join("both.txt/note"), b"keep\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("both.txt".into()));
        assert_eq!(std::fs::read(src.join("both.txt/note")).unwrap(), b"keep\n");
    }

    // Symlink ancestor pointing outside checkout is rejected.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("both.txt"), b"orig\n").unwrap();
        std::os::unix::fs::symlink(&outside_dir, src.join("sub")).unwrap();
        let stage = prepare_stage(&git_dir, &[("sub/both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"sub/both.txt".as_slice()];
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Changed("sub/both.txt".into()));
        assert_eq!(
            std::fs::read(outside_dir.join("both.txt")).unwrap(),
            b"orig\n"
        );
    }

    // Symlink checkout root is rejected without touching the target.
    {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let git_dir = dir.path().join("git");
        let link = dir.path().join("src");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(real.join("both.txt"), b"orig\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let stage = prepare_stage(&git_dir, &[("both.txt", b"orig\n", b"labeled\n")]);
        let mut rec = merging_record();
        let paths = [b"both.txt".as_slice()];
        assert!(swap(&link, dir.path(), &mut rec, &stage, &paths).is_err());
        assert_eq!(std::fs::read(real.join("both.txt")).unwrap(), b"orig\n");
    }

    // Bounded descriptors and streaming comparison: 600 conflicts succeed in one pass.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let stage = LabelStage::new(&git_dir).unwrap();
        let names: Vec<String> = (0..600).map(|i| format!("f{i}.txt")).collect();
        for name in &names {
            std::fs::write(src.join(name), b"orig\n").unwrap();
            std::fs::write(stage.expected.join(name), b"orig\n").unwrap();
            std::fs::write(stage.labeled.join(name), b"lab\n").unwrap();
        }
        let paths: Vec<&[u8]> = names.iter().map(|n| n.as_bytes()).collect();
        let mut rec = merging_record();
        let res = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap();
        assert_eq!(res, Labeled::Done);
        assert_eq!(std::fs::read(src.join("f0.txt")).unwrap(), b"lab\n");
        assert_eq!(std::fs::read(src.join("f599.txt")).unwrap(), b"lab\n");
    }
}

/// hgl-ai#5681: mid-swap races never overwrite placed edits, never delete unrestored moves
/// or open-fd edits, recover across crashes via `Aside`, and reject moved parent directories.
#[test]
fn replace_labeled_files_preserves_mid_swap_races_and_recovers() {
    use std::io::{Seek as _, Write as _};

    // 1. In-place edit to already-placed `a.txt` + fresh `b.txt` at BeforePlace(b.txt):
    // neither `a.txt` nor `b.txt` is overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let a_path = src.join("a.txt");
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforePlace(b"b.txt") {
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&a_path)
                        .unwrap();
                    f.write_all(b"edited-a\n").unwrap();
                    std::fs::write(&b_path, b"created-b\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap(),
        );
        assert_eq!(res, Labeled::Changed("b.txt".into()));
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), b"edited-a\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"created-b\n");
        assert!(rec.merging.as_ref().unwrap().restoring.is_none());
    }

    // 2. Directory with note moved aside + recreated `b.txt` blocks restore: directory and
    // note are kept durably in `<dir>/undo` and reported instead of deleted.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforeMove(b"b.txt") {
                    std::fs::remove_file(&b_path).unwrap();
                    std::fs::create_dir(&b_path).unwrap();
                    std::fs::write(b_path.join("note"), b"keep\n").unwrap();
                } else if pt == SwapPoint::AfterMove(b"b.txt") {
                    std::fs::write(&b_path, b"recreated\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"b.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"recreated\n");
        assert_eq!(std::fs::read(held.join("note")).unwrap(), b"keep\n");
        assert!(rec.merging.as_ref().unwrap().restoring.is_some());
    }

    // 3. Open-fd edit to `a.txt` right after placing `a.txt`: caught immediately before
    // moving on to `b.txt`, kept durably in `<dir>/undo`, and neither `a.txt` nor `b.txt`
    // is overwritten.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::AfterPlace(b"a.txt") {
                    open_a.set_len(0).unwrap();
                    open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
                    open_a.write_all(b"open-fd-a\n").unwrap();
                    open_a.flush().unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(&held).unwrap(), b"open-fd-a\n");
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), b"lab-a\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 4. Open-fd edit + fresh file at BeforePlace(b.txt): both copies survive.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_b = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("b.txt"))
            .unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let err = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforePlace(b"b.txt") {
                    open_b.set_len(0).unwrap();
                    open_b.seek(std::io::SeekFrom::Start(0)).unwrap();
                    open_b.write_all(b"open-fd-b\n").unwrap();
                    open_b.flush().unwrap();
                    std::fs::write(&b_path, b"fresh-b\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err(),
        );
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"b.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        assert_eq!(std::fs::read(&held).unwrap(), b"open-fd-b\n");
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"fresh-b\n");
    }

    // 5. Crash between move-aside and place: `clear_private_indexes` does not delete
    // `<dir>/undo`, and `Aside::give_back` recovers the moved edit from `work.json`.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("b.txt", b"orig-b\n", b"lab-b\n")]);
        let stage_dir = stage.root.clone();
        std::mem::forget(stage);
        let b_path = src.join("b.txt");
        let mut rec = merging_record();
        let paths = [b"b.txt".as_slice()];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_swap_hook(
                move |pt| {
                    if pt == SwapPoint::BeforeMove(b"b.txt") {
                        std::fs::write(&b_path, b"edited-crash\n").unwrap();
                    } else if pt == SwapPoint::AfterMove(b"b.txt") {
                        panic!("simulated stop after move-aside");
                    }
                },
                || {
                    let tmp_stage = LabelStage {
                        expected: stage_dir.join("expected"),
                        labeled: stage_dir.join("labeled"),
                        root: stage_dir.clone(),
                    };
                    let _ = swap(&src, dir.path(), &mut rec, &tmp_stage, &paths);
                    std::mem::forget(tmp_stage);
                },
            );
        }));
        clear_private_indexes(&git_dir);
        assert!(!stage_dir.exists());
        let saved = read_work(dir.path()).unwrap();
        let restoring = saved.merging.unwrap().restoring;
        assert!(restoring.is_some());
        let aside = Aside::new(&src, dir.path(), restoring).unwrap();
        let touched = BTreeSet::from([b"b.txt".to_vec()]);
        let mut mismatched = BTreeSet::new();
        aside.give_back(&touched, &mut mismatched).unwrap();
        assert_eq!(mismatched, touched);
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"edited-crash\n");
    }

    // 5b. Multi-chunk conflict with an open writer still holding the original descriptor:
    // on Linux `F_SETLEASE(F_RDLCK)` refuses to unlink the moved inode while any writer
    // remains open, so writes to chunk 1 even after `swap` still land on `<dir>/undo/<name>`.
    #[cfg(target_os = "linux")]
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let big_orig = vec![b'a'; 24 * 1024];
        let big_lab = vec![b'l'; 24 * 1024];
        std::fs::write(src.join("a.txt"), &big_orig).unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", &big_orig, &big_lab),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let err = swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap_err();
        drop(stage);
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let msg = err.to_string();
        let want = held.display().to_string();
        assert!(msg.contains(&want), "{msg}");
        open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
        open_a.write_all(b"chunk1-edit\n").unwrap();
        open_a.flush().unwrap();
        drop(open_a);
        let saved = std::fs::read(&held).unwrap();
        assert!(saved.starts_with(b"chunk1-edit\n"));
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), big_lab);
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 5e. Non-lease fallback archives into `<dir>/tmp/orig.<name>*` tracked in
    // `WorkRecord.archived` and detects post-swap writes during `cleanup_archived`.
    #[cfg(target_os = "linux")]
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        let mut open_a = std::fs::OpenOptions::new()
            .write(true)
            .open(src.join("a.txt"))
            .unwrap();
        let stage = prepare_stage(&git_dir, &[("a.txt", b"orig-a\n", b"lab-a\n")]);
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice()];
        let res = aside::run_without_lease(|| swap(&src, dir.path(), &mut rec, &stage, &paths));
        assert_eq!(res.unwrap(), Labeled::Done);
        let archived = &rec.archived;
        assert_eq!(archived.len(), 1);
        let (arch_name, _) = archived.iter().next().unwrap();
        let arch_path = dir.path().join(aside::ARCHIVES).join(arch_name);
        assert!(arch_path.exists());
        // Write through the original fd AFTER `swap` returned `Done`.
        open_a.set_len(0).unwrap();
        open_a.seek(std::io::SeekFrom::Start(0)).unwrap();
        open_a.write_all(b"after-swap-fallback\n").unwrap();
        open_a.flush().unwrap();
        drop(open_a);
        let err = check_archived(dir.path(), &rec).unwrap_err().to_string();
        assert!(err.contains(&arch_path.display().to_string()), "{err}");
        let err = cleanup_archived(dir.path(), &mut rec)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&arch_path.display().to_string()), "{err}");
        assert_eq!(std::fs::read(&arch_path).unwrap(), b"after-swap-fallback\n");
    }

    // 5f. Malformed archive names in `work.json` are rejected without touching outside the archive directory.
    {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("outside-sentinel");
        std::fs::write(&sentinel, b"precious\n").unwrap();
        std::fs::create_dir_all(dir.path().join(aside::HELD)).unwrap();
        let mut rec = merging_record();
        rec.archived.insert(
            "../outside-sentinel".into(),
            Archived {
                path: "both.txt".into(),
                print: "file deadbeef".into(),
            },
        );
        assert!(check_archived(dir.path(), &rec).is_err());
        assert!(cleanup_archived(dir.path(), &mut rec).is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"precious\n");
        assert!(rec.archived.contains_key("../outside-sentinel"));
    }

    // 5c. Exact executable mask (0755 -> 0744) preserved across crash + slot collision.
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("run.sh"), b"orig-sh\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("run.sh", b"orig-sh\n", b"lab-sh\n")]);
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(src.join("run.sh"), exec.clone()).unwrap();
        let exp_sh = stage.expected.join("run.sh");
        std::fs::set_permissions(exp_sh, exec.clone()).unwrap();
        let lab_sh = stage.labeled.join("run.sh");
        std::fs::set_permissions(lab_sh, exec).unwrap();
        let stage_dir = stage.root.clone();
        std::mem::forget(stage);
        let run_path = src.join("run.sh");
        let mut rec = merging_record();
        let paths = [b"run.sh".as_slice()];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_with_swap_hook(
                move |pt| {
                    if pt == SwapPoint::BeforeMove(b"run.sh") {
                        let p = std::fs::Permissions::from_mode(0o744);
                        std::fs::set_permissions(&run_path, p).unwrap();
                    } else if pt == SwapPoint::AfterMove(b"run.sh") {
                        std::fs::write(&run_path, b"fresh\n").unwrap();
                        panic!("simulated stop after move-aside");
                    }
                },
                || {
                    let tmp_stage = LabelStage {
                        expected: stage_dir.join("expected"),
                        labeled: stage_dir.join("labeled"),
                        root: stage_dir.clone(),
                    };
                    let _ = swap(&src, dir.path(), &mut rec, &tmp_stage, &paths);
                    std::mem::forget(tmp_stage);
                },
            );
        }));
        clear_private_indexes(&git_dir);
        let saved = read_work(dir.path()).unwrap();
        let restoring = saved.merging.unwrap().restoring;
        let aside = Aside::new(&src, dir.path(), restoring).unwrap();
        let touched = BTreeSet::from([b"run.sh".to_vec()]);
        let err = aside
            .give_back(&touched, &mut BTreeSet::new())
            .unwrap_err()
            .to_string();
        let held = dir.path().join(aside::HELD).join(aside::name_of(b"run.sh"));
        let want = held.display().to_string();
        assert!(err.contains(&want), "{err}");
        let mode = std::fs::metadata(&held).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o100);
        assert_eq!(std::fs::read(src.join("run.sh")).unwrap(), b"fresh\n");
    }

    // 5d. Inode-bound removal refuses to unlink a fresh regular file renamed over `held_a`
    // at `BeforeUnlink`, and `unlinkat` errors propagate while retaining `Merging.restoring`.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("a.txt"), b"orig-a\n").unwrap();
        std::fs::write(src.join("b.txt"), b"orig-b\n").unwrap();
        let stage = prepare_stage(
            &git_dir,
            &[
                ("a.txt", b"orig-a\n", b"lab-a\n"),
                ("b.txt", b"orig-b\n", b"lab-b\n"),
            ],
        );
        let held_a = dir.path().join(aside::HELD).join(aside::name_of(b"a.txt"));
        let fresh = dir.path().join("fresh-replacement");
        let held_hook = held_a.clone();
        let mut rec = merging_record();
        let paths = [b"a.txt".as_slice(), b"b.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == SwapPoint::BeforeUnlink(b"a.txt") {
                    std::fs::write(&fresh, b"replacement-edit\n").unwrap();
                    std::fs::rename(&fresh, &held_hook).unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths),
        );
        assert!(res.is_err());
        assert_eq!(std::fs::read(&held_a).unwrap(), b"replacement-edit\n");
        let restoring = rec.merging.as_ref().unwrap().restoring.as_ref().unwrap();
        assert!(restoring.contains_key(&path_key(b"a.txt")));
        assert_eq!(std::fs::read(src.join("b.txt")).unwrap(), b"orig-b\n");
    }

    // 6. Parent directory renamed to `saved` and replaced with a new `sub`: detected at
    // both `BeforeMove` and `BeforePlace`, preserving `saved/both.txt` and `sub/both.txt`.
    for at in [
        SwapPoint::BeforeMove(b"sub/both.txt"),
        SwapPoint::BeforePlace(b"sub/both.txt"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let git_dir = src.join(".git");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(src.join("sub/both.txt"), b"orig\n").unwrap();
        let stage = prepare_stage(&git_dir, &[("sub/both.txt", b"orig\n", b"labeled\n")]);
        let src_move = src.clone();
        let mut rec = merging_record();
        let paths = [b"sub/both.txt".as_slice()];
        let res = run_with_swap_hook(
            move |pt| {
                if pt == at {
                    let from = src_move.join("sub");
                    let to = src_move.join("saved");
                    std::fs::rename(&from, &to).unwrap();
                    std::fs::create_dir(&from).unwrap();
                    std::fs::write(from.join("both.txt"), b"edited-new\n").unwrap();
                }
            },
            || swap(&src, dir.path(), &mut rec, &stage, &paths).unwrap(),
        );
        assert_eq!(res, Labeled::Changed("sub/both.txt".into()));
        let saved = std::fs::read(src.join("saved/both.txt")).unwrap();
        assert_eq!(saved, b"orig\n");
        let current = std::fs::read(src.join("sub/both.txt")).unwrap();
        assert_eq!(current, b"edited-new\n");
    }
}
