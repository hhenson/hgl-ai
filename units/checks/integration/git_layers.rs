//! The `layers` command in git fixtures (integration tier): runs the compiled program on
//! real checkouts with and without `--root`.

#[path = "../tests/support/mod.rs"]
mod support;

use support::{Fixture, assert_output};

const COMMAND: &str = "layers";

const EXAMPLE: &str = "\
<!-- hgl-ai:layer core; cap 6000; keeper architect -->
# Core

- Search the earlier rulings before you ask the owner. [WRK-1]
- A unit test uses virtual time and starts no process. [WRK-12, hgl-ai#305]
- How a batch is landed by hand. [docs/roles.md]

## Glossary

- Ready: the author's statement that a head passes its checks.
";

#[test]
fn passes_the_example_and_prints_each_layer_with_tokens_and_cap() {
    let repo = Fixture::new();
    repo.init();
    repo.write("context/core.md", EXAMPLE);
    repo.write("docs/roles.md", "# Roles\n");
    let tokens = (EXAMPLE.len() as u64).div_ceil(4);
    let summary = format!("context/core.md: core {tokens}/6000 tokens");
    repo.assert_both_forms(
        COMMAND,
        &["context/core.md"],
        0,
        &[&summary, "layers: pass"],
    );

    for args in [&["context/core.md"][..], &["context/core.md", "--json"]] {
        let single = repo.assert_both_forms(COMMAND, args, 0, &[]);
        let repeated: Vec<_> = args.iter().copied().chain(["context/core.md"]).collect();
        assert_eq!(repo.assert_both_forms(COMMAND, &repeated, 0, &[]), single);
    }
    let (stdout, _) = repo.assert_both_forms(COMMAND, &["context/core.md", "--json"], 0, &[]);
    let result: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["checked"], 1);
    assert_eq!(result["rules"], serde_json::json!([]));
    assert_eq!(result["layers"].as_array().unwrap().len(), 1);
    assert_eq!(result["layers"][0]["file"], "context/core.md");
    assert_eq!(result["layers"][0]["layer"], "core");
    assert_eq!(result["layers"][0]["tokens"], tokens);
    assert_eq!(result["layers"][0]["cap"], 6000);
}

#[test]
fn discovers_repository_root_from_git_when_root_is_omitted() {
    let repo = Fixture::new();
    repo.init();
    repo.write("context/core.md", EXAMPLE);
    repo.write("docs/roles.md", "# Roles\n");
    let out = repo
        .command()
        .args([COMMAND, "context/core.md"])
        .output()
        .unwrap();
    assert_output(out, 0, &["context/core.md: core", "layers: pass"]);
}

#[test]
fn refuses_windows_line_ends_and_names_the_cause() {
    let repo = Fixture::new();
    repo.init();
    repo.write("context/core.md", &EXAMPLE.replace('\n', "\r\n"));
    repo.write("docs/roles.md", "# Roles\n");
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        3,
        &["layer-form", "Windows line ends"],
    );
}

#[test]
fn cap_near_cap_and_over_cap_exits() {
    let repo = Fixture::new();
    repo.init();
    let make = |cap: u64, bytes: usize| {
        let prefix = format!("<!-- hgl-ai:layer core; cap {cap}; keeper architect -->\n- ");
        let suffix = " [WRK-1]\n";
        let fill = bytes - prefix.len() - suffix.len();
        format!("{prefix}{}{suffix}", "a".repeat(fill))
    };

    repo.write("context/core.md", &make(100, 400));
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        0,
        &[
            "context/core.md: core 100/100 tokens",
            "layer-near-cap (advisory)",
        ],
    );

    repo.write("context/core.md", &make(100, 401));
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        3,
        &["context/core.md: core 101/100 tokens", "layer-cap"],
    );
}

#[test]
fn refuses_missing_files_bad_options_and_missing_root() {
    let repo = Fixture::new();
    repo.init();
    assert_output(
        repo.check(COMMAND, &[]),
        1,
        &["layers needs at least one file"],
    );
    assert_output(
        repo.check(COMMAND, &["--base", "main", "context/core.md"]),
        1,
        &["unknown option --base"],
    );
    let missing_root = repo.root().join("no-such-dir");
    let out = repo
        .command()
        .args([COMMAND, "--root"])
        .arg(&missing_root)
        .arg("context/core.md")
        .output()
        .unwrap();
    assert_output(out, 1, &["not a directory"]);
}

#[cfg(unix)]
#[test]
fn symlinks_to_host_files_are_never_followed() {
    let repo = Fixture::new();
    repo.init();
    let outside = Fixture::new();
    let secret = outside.write(
        "secret.md",
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n# Secret\n",
    );
    std::fs::create_dir_all(repo.root().join("context")).unwrap();
    std::fs::create_dir_all(repo.root().join("docs")).unwrap();
    std::os::unix::fs::symlink(&secret, repo.root().join("context/core.md")).unwrap();
    std::os::unix::fs::symlink(&secret, repo.root().join("docs/linked.md")).unwrap();

    // Symlinked layer file is read as its link target text, not the target's contents.
    let (stdout, stderr) = assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        3,
        &["layer-head"],
    );
    assert!(
        !stdout.contains("# Secret") && !stderr.contains("# Secret"),
        "{stdout}{stderr}"
    );

    // Symlinked path cited as a record does not count as an existing repository path.
    repo.write(
        "context/real.md",
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n- Link. [docs/linked.md]\n",
    );
    assert_output(
        repo.check(COMMAND, &["context/real.md"]),
        3,
        &["layer-record"],
    );
}

#[test]
fn git_metadata_is_not_a_repository_record() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "context/core.md",
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n- Meta. [.git/HEAD]\n",
    );
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        3,
        &["layer-record"],
    );
}

#[cfg(windows)]
#[test]
fn a_windows_checkout_only_reads_plain_git_paths() {
    use hgl_ai_checks::source::{Checkout, Source};

    let repo = Fixture::new();
    repo.init();
    repo.write("docs/item.md", "record");
    // A junction needs no permission to create symbolic links.
    let junction = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J", "alias", "docs"])
        .current_dir(repo.root())
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    let tree = Checkout(repo.root().to_owned());
    assert_eq!(
        tree.read("docs/item.md").unwrap().as_deref(),
        Some("record")
    );
    assert!(tree.exists("docs/item.md").unwrap());
    for path in [
        "alias/item.md",
        r"docs\item.md",
        r".git\HEAD",
        ".git./HEAD",
        "docs/item.md::$DATA",
    ] {
        assert_eq!(tree.read_bytes(path).unwrap(), None, "{path}");
        assert!(!tree.exists(path).unwrap(), "{path}");
    }
}

#[test]
fn invalid_utf8_layer_file_is_refused_without_inflating_tokens() {
    let repo = Fixture::new();
    repo.init();
    let prefix = b"<!-- hgl-ai:layer core; cap 100; keeper architect -->\n- ";
    let suffix = b" [WRK-1]\n";
    let mut bytes = Vec::with_capacity(400);
    bytes.extend_from_slice(prefix);
    bytes.push(0xff);
    bytes.resize(400 - suffix.len(), b'a');
    bytes.extend_from_slice(suffix);
    assert_eq!(bytes.len(), 400);
    let path = repo.root().join("context/core.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        1,
        &["not valid UTF-8"],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_symlink_target_preserves_raw_bytes_and_is_refused() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repo = Fixture::new();
    repo.init();
    std::fs::create_dir_all(repo.root().join("context")).unwrap();
    let target = OsStr::from_bytes(b"bad-\xff-target");
    std::os::unix::fs::symlink(target, repo.root().join("context/core.md")).unwrap();
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        1,
        &["not valid UTF-8"],
    );
}

#[test]
fn rev_exists_checks_committed_files_and_dirs_without_git_metadata() {
    use hgl_ai_checks::source::{Rev, Source};

    let repo = Fixture::new();
    repo.init();
    repo.write("docs/roles.md", "# Roles\n");
    // A literal pathspec on every filesystem. NTFS reserves the colon.
    repo.write("[ab]", "literal\n");
    repo.write("a", "other\n");
    #[cfg(unix)]
    repo.write(":name", "colon\n");
    repo.commit();
    let rev = Rev {
        root: repo.root().to_path_buf(),
        commit: repo.rev("HEAD"),
    };
    assert!(rev.exists("docs/roles.md").unwrap());
    assert!(rev.exists("docs").unwrap());
    assert!(rev.exists("docs/").unwrap());
    assert!(rev.exists("[ab]").unwrap());
    assert_eq!(
        rev.read_bytes("[ab]").unwrap().as_deref(),
        Some(&b"literal\n"[..])
    );
    #[cfg(unix)]
    {
        assert!(rev.exists(":name").unwrap());
        assert_eq!(
            rev.read_bytes(":name").unwrap().as_deref(),
            Some(&b"colon\n"[..])
        );
    }
    assert!(!rev.exists("docs/roles.md/").unwrap());
    assert!(!rev.exists("docs/missing.md").unwrap());
    assert!(!rev.exists(".git/HEAD").unwrap());
}

#[test]
fn overlong_bracketed_component_is_treated_as_absent_path() {
    let repo = Fixture::new();
    repo.init();
    let long = "a".repeat(256);

    // In a glossary definition, an overlong bracketed literal is absent, not an I/O error.
    let glossary = format!(
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n\
         # Core\n\n\
         ## Glossary\n\n\
         - Term: literal [{long}]\n"
    );
    repo.write("context/core.md", &glossary);
    assert_output(
        repo.check(COMMAND, &["context/core.md"]),
        0,
        &["layers: pass"],
    );

    // In an ordinary item, an overlong nonexistent path fails layer-record (exit 3), not exit 1.
    let item = format!(
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n\
         - Rule. [{long}]\n"
    );
    repo.write("context/item.md", &item);
    assert_output(
        repo.check(COMMAND, &["context/item.md"]),
        3,
        &["layer-record"],
    );
}

#[test]
fn rule_reports_and_counts_only_the_named_rules() {
    let repo = Fixture::new();
    repo.init();
    repo.write(
        "context/core.md",
        "<!-- hgl-ai:layer core; cap 6000; keeper architect -->\n# Core\n\n- An item without a record.\n",
    );
    repo.assert_both_forms(
        COMMAND,
        &["--rule", "layer-record", "context/core.md"],
        3,
        &["layer-record: ", "layers (only layer-record): 1 finding(s)"],
    );
    let (stdout, _) = repo.assert_both_forms(
        COMMAND,
        &["context/core.md", "--rule=layer-cap", "--rule=layer-line"],
        0,
        &["layers (only layer-cap, layer-line): pass"],
    );
    assert!(!stdout.contains("layer-record"), "{stdout}");
    repo.assert_both_forms(
        COMMAND,
        &["context/core.md", "--rule="],
        2,
        &["--rule needs"],
    );
    repo.assert_both_forms(
        COMMAND,
        &["context/core.md", "--rule=layer-caps"],
        2,
        &["layers has no rule \"layer-caps\"; its rules are layer-head, "],
    );
    let (stdout, _) = repo.assert_both_forms(
        COMMAND,
        &["context/core.md", "--rule", "--rule=layer-record", "--json"],
        2,
        &["--rule needs"],
    );
    assert!(stdout.is_empty());
}
