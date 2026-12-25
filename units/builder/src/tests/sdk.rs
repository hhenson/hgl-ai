//! Repositories that a missing hgraph SDK is installed from, played by small scripts.
use super::git;
use std::{collections::BTreeMap, fs, path::Path, process::Command};

pub const TAG: &str = "1.2.3";

/// The parts of the compiler's `provision-hgraph-sdk.sh` that the builder relies on: it
/// makes the dependencies only where their prefix is absent, and writes the stamp last.
const INSTALLER: &str = r#"#!/bin/bash
set -euo pipefail
deps=$HGL_HGRAPH_DEPS
if [[ ! -d $deps ]]; then
  mkdir -p -- "$(dirname -- "$deps")"
  "${MAMBA_EXE:-micromamba}" create --yes --prefix "$deps" ninja=1
fi
[[ $("$deps/bin/cmake") == played ]]
[[ -f $HGL_HGRAPH_SOURCE/CMakeLists.txt && -f $HGL_HGRAPH_DATE_SOURCE/date.h ]]
mkdir "$2"
echo INSTALLER > "$2/installer"
if (: > "$deps/more") 2>/dev/null; then echo yes; else echo no; fi > "$2/wrote-deps"
printf 'tag=%s\ncommit=%s\narrow=off\ndependencies=%s\n' "$1" "$HGL_HGRAPH_COMMIT" "$deps" > "$2/hgl-sdk.txt"
"#;

pub struct Upstream {
    pub urls: BTreeMap<String, String>,
    sha256: String,
}

impl Upstream {
    /// `place` gets the repositories. The builder at `root` has the `date` archive already.
    pub fn new(place: &Path, root: &Path) -> Self {
        use sha2::Digest as _;
        let urls = ["hgraph", "hgl-compiler"].map(|repo| {
            let dir = place.join(repo);
            fs::create_dir_all(dir.join("scripts")).unwrap();
            git(&dir, &["init", "-q", "-b", "main"]);
            (repo.to_owned(), dir.display().to_string())
        });
        let date = place.join("archive/date-3");
        fs::create_dir_all(&date).unwrap();
        fs::write(date.join("date.h"), "").unwrap();
        let archives = root.join("sources/archives");
        fs::create_dir_all(&archives).unwrap();
        let file = place.join("date.tar");
        let tar = Command::new("tar")
            .arg("-cf")
            .arg(&file)
            .arg("-C")
            .arg(place.join("archive"))
            .arg("date-3")
            .status();
        assert!(tar.unwrap().success());
        let sha256 = hex::encode(sha2::Sha256::digest(fs::read(&file).unwrap()));
        fs::copy(file, archives.join(&sha256)).unwrap();
        Self {
            urls: urls.into(),
            sha256,
        }
    }

    /// Release `tag` of hgraph, and a compiler on main that names it and whose installer
    /// signs with `installer`. Returns what a recipe says to pin that compiler.
    pub fn release(&self, tag: &str, installer: &str) -> String {
        let commit = |repo: &str, files: &[(&str, &str)]| {
            let dir = Path::new(&self.urls[repo]);
            for (path, text) in files {
                fs::write(dir.join(path), text).unwrap();
            }
            git(dir, &["add", "."]);
            git(dir, &["commit", "-q", "-m", tag]);
            git(dir, &["rev-parse", "HEAD"])
        };
        commit("hgraph", &[("CMakeLists.txt", tag)]);
        git(Path::new(&self.urls["hgraph"]), &["tag", tag]);
        let script = INSTALLER.replace("INSTALLER", installer);
        let files = [
            ("HGRAPH_TAG", tag),
            ("scripts/provision-hgraph-sdk.sh", &script),
            ("scripts/hgraph-dependencies.sh", ""),
            ("scripts/gather-dsyms.sh", ""),
            ("scripts/keep-lto-objects.sh", ""),
        ];
        let pin = commit("hgl-compiler", &files);
        let compiler = Path::new(&self.urls["hgl-compiler"]);
        let tree = git(compiler, &["rev-parse", "HEAD:scripts"]);
        format!(
            "env={{HGL_HGRAPH_REPO='hgraph',HGL_HGRAPH_TAG_FILE='compiler:HGRAPH_TAG',\
             HGL_HGRAPH_SCRIPTS_TREE='{tree}'}}\n\
             [[source]]\nname='date'\nurl='https://archive.example/date.tar'\nsha256='{}'\n\
             [[git]]\nname='compiler'\nrepo='hgl-compiler'\nrev='{pin}'\n",
            self.sha256
        )
    }
}

/// `[builder.sdk]` for the folder `sdk`, where nothing need be installed.
pub fn keys(sdk: &Path) -> BTreeMap<String, String> {
    [
        ("hgraph-sdks", sdk.into()),
        ("hgraph-deps", sdk.join("deps")),
    ]
    .map(|(key, path): (_, std::path::PathBuf)| (key.into(), path.display().to_string()))
    .into()
}

/// A checkout in `root`, and the options of its build.
#[cfg(target_os = "linux")]
fn job(
    root: &Path,
    upstream: &Upstream,
    admission: Option<crate::driver::BuildAdmission>,
) -> (crate::exec::Workspace, crate::driver::Options) {
    let dir = |name: &str| {
        let dir = root.join("job").join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    let ws = crate::exec::Workspace {
        src: dir("src").display().to_string(),
        build: dir("build").display().to_string(),
        tmp: dir("tmp").display().to_string(),
        job: None,
        clone: None,
        base_sha: None,
        slot: false,
    };
    let opts = crate::driver::Options {
        admission,
        sdk_authority: crate::driver::SdkAuthority::Current,
        git_urls: upstream.urls.clone(),
        log_dir: dir("logs"),
        ..Default::default()
    };
    (ws, opts)
}

/// hgl-ai#3146: the installer reserves 32 GiB, and holds 4 of them here.
#[cfg(target_os = "linux")]
#[test]
fn the_pool_charges_a_running_sdk_installer_what_it_holds_until_it_ends() {
    use crate::{
        cap::Method,
        driver::admission::Host,
        exec::{Executor, local::Local},
    };
    use std::io::Write as _;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let service = root.join("service");
    let upstream = Upstream::new(&root.join("upstream"), &service);
    let sdk = root.join("sdk");
    // A recorded lane has its archives by generation, and this is its first.
    fs::rename(service.join("sources"), service.join("sources.1")).unwrap();
    let local = Local::new(service, keys(&sdk), Default::default());
    let local = local.recorded_with(Method::Rlimit).unwrap();
    let pool = Host::reading(64 << 30, 4 << 30);
    let (ws, opts) = job(&root, &upstream, Some(pool.build()));
    let (started, release) = (root.join("started"), root.join("release"));
    super::mkfifo(&release);
    // Open to the end, so that the installer finds the line when it comes to read it.
    let both = fs::File::options().read(true).write(true).open(&release);
    let mut both = both.unwrap();
    let installer = format!(
        "$(echo \"$HGL_AI_RECORD\" > {}; read -r name < {}; echo \"$name\")",
        started.display(),
        release.display()
    );
    let recipe = format!(
        "repo='demo'\n{}[[step]]\nname='sdk'\nrun='true'\n",
        upstream.release(TAG, &installer)
    );
    let recipe = crate::Recipe::parse(&recipe).unwrap();
    let compiler = Some(upstream.urls["hgl-compiler"].as_str());
    let cancel = Default::default();
    let mut charged = None;
    let (line, made) = super::during(
        &started,
        || local.provision_hgraph_sdk(&ws, &recipe, &opts, compiler, &cancel, &mut |_| ()),
        |nonce| {
            // Of this launch: the one that made the dependencies has the same permit.
            if crate::container::valid_nonce(nonce) {
                charged = pool.charged(Some(nonce));
            }
            both.write_all(b"first\n").unwrap();
        },
    );
    assert!(crate::container::valid_nonce(&line), "{line} {made:?}");
    assert_eq!(made.unwrap().unwrap().0, TAG);
    assert_eq!((charged, pool.charged(None)), (Some(4 << 30), Some(0)));
    let name = fs::read_to_string(sdk.join(format!("hgraph-sdk-{TAG}/installer")));
    assert_eq!(name.unwrap(), "first\n");
}

/// hgl-ai#5015: an installation holds its memory in the pool, so cap must not ask its own
/// ledger for it again. Without a pool, cap asks.
#[cfg(target_os = "linux")]
#[test]
fn both_installer_runs_tell_cap_whether_the_pool_holds_their_memory() {
    use crate::{
        driver::admission::Host,
        exec::{Executor, local::Local},
    };
    for (pool, told) in [
        (Some(Host::new(64 << 30, 8, true)), "1\n1\n"),
        (None, "unset\nunset\n"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        // The cap of tests/support notes here what each installer run tells it.
        fs::write(root.join("pooled"), "").unwrap();
        let service = root.join("service");
        let upstream = Upstream::new(&root.join("upstream"), &service);
        let sdk = root.join("sdk");
        fs::create_dir(&sdk).unwrap();
        let local = Local::new(service, keys(&sdk), Default::default());
        let (ws, opts) = job(&root, &upstream, pool.map(|host| host.build()));
        let recipe = format!(
            "repo='demo'\n{}[[step]]\nname='sdk'\nrun='true'\n",
            upstream.release(TAG, "first")
        );
        let recipe = crate::Recipe::parse(&recipe).unwrap();
        let compiler = Some(upstream.urls["hgl-compiler"].as_str());
        let cancel = Default::default();
        let made = local.provision_hgraph_sdk(&ws, &recipe, &opts, compiler, &cancel, &mut |_| ());
        assert_eq!(made.unwrap().unwrap().0, TAG);
        assert_eq!(fs::read_to_string(root.join("pooled")).unwrap(), told);
    }
}

/// hgl-ai#3810: cap grants no directory that is absent, and gives a fetch no program of
/// the account's home.
#[cfg(target_os = "linux")]
#[test]
fn real_cap_lets_the_first_sdk_of_an_empty_folder_make_its_dependencies() {
    use crate::exec::{Executor, local::Local};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let service = root.join("service");
    let upstream = Upstream::new(&root.join("upstream"), &service);
    // The installer starts two levels below this directory (tests/support/cap).
    fs::write(root.join("real-cap"), super::real_cap()).unwrap();
    let sdk = root.join("sdk");
    fs::create_dir(&sdk).unwrap();
    let local = Local::new(service, keys(&sdk), Default::default());
    let (ws, opts) = job(&root, &upstream, None);
    // The second release finds the dependencies of the first, whose own run came before.
    for (tag, installer) in [(TAG, "first"), ("2.3.4", "second")] {
        let recipe = format!(
            "repo='demo'\n{}[[step]]\nname='sdk'\nrun='true'\n",
            upstream.release(tag, installer)
        );
        let recipe = crate::Recipe::parse(&recipe).unwrap();
        let compiler = Some(upstream.urls["hgl-compiler"].as_str());
        let cancel = Default::default();
        let made = local.provision_hgraph_sdk(&ws, &recipe, &opts, compiler, &cancel, &mut |_| ());
        let logs = ["deps", "sdk"].map(|log| {
            let log = opts.log_dir.join(format!("provision-hgraph-{log}.log"));
            fs::read_to_string(log).unwrap_or_default()
        });
        let (found, commit) = made.unwrap_or_else(|e| panic!("{e}: {logs:?}")).unwrap();
        assert_eq!(found, tag);
        assert_eq!(local.hgraph_inventory().unwrap()[tag], commit);
        let read = |path: String| fs::read_to_string(sdk.join(path)).unwrap();
        assert_eq!(
            read(format!("hgraph-sdk-{tag}/installer")).trim(),
            installer
        );
        // Neither run could write more than it needs.
        assert_eq!(read(format!("hgraph-sdk-{tag}/wrote-deps")), "no\n");
        assert_eq!(read("deps/wrote-beside".into()), "no\n");
    }
    // A release that is not there: the reason has Git's own (hgl-ai#3680).
    let recipe = format!(
        "repo='demo'\n{}[[step]]\nname='sdk'\nrun='true'\n",
        upstream.release("3.4.5", "third")
    );
    let recipe = crate::Recipe::parse(&recipe).unwrap();
    git(Path::new(&upstream.urls["hgraph"]), &["tag", "-d", "3.4.5"]);
    let compiler = Some(upstream.urls["hgl-compiler"].as_str());
    let cancel = Default::default();
    let made = local.provision_hgraph_sdk(&ws, &recipe, &opts, compiler, &cancel, &mut |_| ());
    let why = made.unwrap_err();
    let how = "git fetch of the SDK inputs from hgraph refs/tags/3.4.5 failed with exit 128: ";
    assert!(
        why.starts_with(how) && why[how.len()..].contains("3.4.5"),
        "{why}"
    );
}
