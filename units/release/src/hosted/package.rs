//! Build, check and package the units for one target of the release, as `ci/release-package.sh`
//! does. The archive holds each unit whose `unit.toml` names the target's platform, in the layout
//! that the front reads (`units/cli`):
//!
//! ```text
//! bin/hgl-ai                        the front
//! units/<unit>/unit.toml
//! units/<unit>/bin/hgl-ai-<unit>    the unit's program, and any other that it builds
//! contracts/                        the contract tree that the installer stages
//! LICENSE README.md
//! ```

use std::{
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{command::Done, hub::is_head, hub::new_id};
use serde_json::{Value, json};

use super::{Run, files::sum, programs::Cmd};

/// What the front has to list: units that each platform has.
const GROUPS: [&str; 4] = ["checks", "install", "tree", "bridge"];

#[derive(Clone, Copy, PartialEq)]
enum System {
    Linux,
    Macos,
}

struct Target<'a> {
    triple: &'a str,
    system: System,
    /// The processor, as `lipo` names it.
    arch: &'static str,
}

impl<'a> Target<'a> {
    fn of(triple: &'a str) -> Result<Self> {
        let system = match triple {
            _ if triple.contains("-unknown-linux-") => System::Linux,
            _ if triple.ends_with("-apple-darwin") => System::Macos,
            _ => bail!("{triple}: no target for Linux or macOS"),
        };
        let arch = match triple.split('-').next() {
            Some("x86_64") => "x86_64",
            Some("aarch64") => "arm64",
            _ => bail!("{triple}: no platform of that processor"),
        };
        Ok(Self {
            triple,
            system,
            arch,
        })
    }

    fn platform(&self) -> String {
        let system = match self.system {
            System::Linux => "linux",
            System::Macos => "macos",
        };
        format!("{system}-{}", self.arch)
    }
}

/// Where the archive is put together. It goes away with what it holds.
struct Work(PathBuf);

impl Drop for Work {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn platforms(manifest: &Path) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Unit {
        platforms: Vec<String>,
    }
    let unit: Unit = toml::from_str(&fs::read_to_string(manifest)?)?;
    ensure!(!unit.platforms.is_empty(), "it names none");
    Ok(unit.platforms)
}

/// A unit's manifest, also as a link that leads nowhere, which is then an error. `None`: there is
/// none. What cannot be looked at could be a unit, so it is an error too.
fn is_there(manifest: PathBuf) -> io::Result<Option<PathBuf>> {
    use io::ErrorKind::{NotADirectory, NotFound};
    match manifest.symlink_metadata() {
        Ok(_) => Ok(Some(manifest)),
        Err(why) if matches!(why.kind(), NotFound | NotADirectory) => Ok(None),
        Err(why) => Err(why),
    }
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (kind, to) = (entry.file_type()?, to.join(entry.file_name()));
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("a path is no text")
}

/// The programs that Cargo says it built.
fn built(messages: &str) -> Vec<PathBuf> {
    let messages = messages.lines().filter_map(|line| {
        let message: Value = serde_json::from_str(line).ok()?;
        let program = message["executable"].as_str()?;
        (message["reason"] == "compiler-artifact").then(|| program.into())
    });
    messages.collect()
}

impl Run {
    fn program(&self, program: &str, args: &[&str]) -> Result<String> {
        self.programs.run(&Cmd::new(program, args, &self.root))
    }

    /// That a program alone runs on a bare host of the target.
    fn runs_alone(&self, target: &Target<'_>, program: &Path) -> Result<()> {
        let path = text(program)?;
        match target.system {
            System::Linux => {
                let said = self.program("file", &[path])?;
                let is_static = ["statically linked", "static-pie linked"];
                ensure!(
                    is_static.iter().any(|kind| said.contains(kind)),
                    "{path} is not static"
                );
            }
            System::Macos => {
                // An ad hoc signature: macOS on arm64 runs no unsigned code.
                self.program("codesign", &["--force", "--sign", "-", path])?;
                let got = self.program("lipo", &["-archs", path])?;
                let (got, want) = (got.trim(), target.arch);
                ensure!(got == want, "{path} is '{got}', not {want}");
            }
        }
        Ok(())
    }

    /// Build a unit, and put its programs and its `unit.toml` into the tree.
    fn add(&self, unit: &str, target: &Target<'_>, commit: &str, tree: &Path) -> Result<()> {
        let manifest = format!("units/{unit}/Cargo.toml");
        let args = [
            "build",
            "--release",
            "--locked",
            "--bins",
            "--target",
            target.triple,
            "--manifest-path",
            &manifest,
            "--message-format=json-render-diagnostics",
        ];
        // One directory for all units, so that what they share is compiled once.
        let shared = self.root.join("target");
        let shared = self.word("CARGO_TARGET_DIR").or_else(|_| text(&shared))?;
        let cargo = Cmd::new("cargo", &args, &self.root)
            .env("HGL_AI_BUILD_COMMIT", Some(commit))
            .env("CARGO_TARGET_DIR", Some(shared));
        let programs = built(&self.programs.run(&cargo)?);
        let (to, own) = (tree.join("units").join(unit), format!("hgl-ai-{unit}"));
        fs::create_dir_all(to.join("bin"))?;
        fs::copy(
            self.root.join("units").join(unit).join("unit.toml"),
            to.join("unit.toml"),
        )?;
        for program in &programs {
            // A unit's only program is the one that the front runs, whatever Cargo calls it.
            let name = match programs.len() {
                1 => own.as_ref(),
                _ => program.file_name().context("a program has no name")?,
            };
            let to = to.join("bin").join(name);
            // Two units build a program of one name, so each is taken before the next is built.
            fs::copy(program, &to)?;
            let may = to.metadata()?.permissions().mode();
            ensure!(
                may & 0o100 != 0,
                "{} is not executable by its owner",
                to.display()
            );
            self.runs_alone(target, &to)?;
        }
        ensure!(
            to.join("bin").join(&own).is_file(),
            "{unit} builds no {own}"
        );
        Ok(())
    }

    /// The archive as a user gets it: unpacked elsewhere, by the front, with no root named.
    fn is_whole(&self, front: &Path, version: &str, commit: &str) -> Result<()> {
        let front = text(front)?;
        let ask = |args: &[&str]| {
            let cmd = Cmd::new(front, args, &self.root).env("HGL_AI_ROOT", None);
            let said = self.programs.run(&cmd);
            said.with_context(|| format!("the front failed with {}", args.join(" ")))
        };
        let (said, want) = (
            ask(&["--version"])?,
            format!("hgl-ai {version} ({})", &commit[..12]),
        );
        ensure!(
            said.trim_end() == want,
            "the front says it is {}, not {want}",
            said.trim_end()
        );
        let help: Value = serde_json::from_str(&ask(&["help", "--json"])?)
            .context("the front lists no groups")?;
        for group in GROUPS {
            ensure!(names(&help, group), "the front lists no group {group}");
        }
        ask(&["help", "install"]).map(drop)
    }

    pub(super) fn package(&self, triple: &str) -> Result<Done> {
        let target = Target::of(triple)?;
        if triple.ends_with("-unknown-linux-musl") {
            // Without it a build links the C in its tree, as of `ring`, against glibc.
            let name = format!("CC_{}", triple.replace('-', "_"));
            ensure!(
                self.word(&name).is_ok_and(|cc| cc == "musl-gcc"),
                "{triple} needs {name}=musl-gcc"
            );
        }
        let version = self.front_version()?;
        if let Ok(asked) = self.word("VERSION") {
            ensure!(
                asked == version,
                "the checkout is at {version}, not {asked}"
            );
        }
        let files = self.files(&version)?;
        let archive = files.archives.get(triple);
        let archive = archive.with_context(|| format!("{triple} is no target of the list"))?;
        let name = archive.strip_suffix(".tar.gz");
        let name = name.with_context(|| format!("{archive} is no .tar.gz"))?;
        let commit = match self.word("HGL_AI_BUILD_COMMIT") {
            Ok(commit) => commit.to_owned(),
            Err(_) => self.program("git", &["rev-parse", "HEAD"])?.trim().into(),
        };
        ensure!(is_head(&commit), "the commit of the build is no commit");

        let dist = self.root.join(self.word("DIST_DIR").unwrap_or("dist"));
        let work = Work(dist.join(format!("package-{}", new_id())));
        let tree = work.0.join(name);
        fs::create_dir_all(&tree)?;

        let mut units: Vec<_> = fs::read_dir(self.root.join("units"))?
            .filter_map(|entry| {
                let found = entry.map(|entry| entry.path().join("unit.toml"));
                found.and_then(is_there).transpose()
            })
            .collect::<io::Result<_>>()
            .context("the units cannot be read")?;
        units.sort();
        for manifest in units {
            let unit = manifest.parent().and_then(Path::file_name);
            let unit = unit.and_then(|unit| unit.to_str());
            let unit = unit.context("a unit has no name")?;
            let on = platforms(&manifest);
            let on =
                on.with_context(|| format!("cannot read the platforms of units/{unit}/unit.toml"))?;
            if on.contains(&target.platform()) {
                eprintln!("package: {unit}");
                self.add(unit, &target, &commit, &tree)?;
            }
        }
        let cli = tree.join("units/cli/bin");
        ensure!(cli.is_dir(), "units/cli is not for {}", target.platform());
        // The front is no unit that a front starts.
        fs::create_dir(tree.join("bin"))?;
        fs::rename(cli.join("hgl-ai-cli"), tree.join("bin/hgl-ai"))?;
        fs::remove_dir(cli)?;
        copy_tree(&self.root.join("contracts"), &tree.join("contracts"))?;
        for file in ["LICENSE", "README.md"] {
            fs::copy(self.root.join(file), tree.join(file))?;
        }

        let packed = work.0.join(archive);
        // Without the `._*` files in which the tar of macOS keeps a file's attributes.
        let tar = Cmd::new("tar", &["-czf", archive, name], &work.0);
        self.programs.run(&tar.env("COPYFILE_DISABLE", Some("1")))?;
        let line = format!("{}  {archive}\n", sum(&packed)?);
        let unpacked = work.0.join("unpacked");
        fs::create_dir(&unpacked)?;
        let args = ["-xzf", text(&packed)?, "-C", text(&unpacked)?];
        self.program("tar", &args)?;
        self.is_whole(&unpacked.join(name).join("bin/hgl-ai"), &version, &commit)?;

        fs::rename(&packed, dist.join(archive))?;
        fs::write(dist.join(format!("{archive}.sha256")), &line)?;
        Ok(Done::new(json!({ "archive": archive }), line))
    }

    /// The version in the checkout, which the front has, from the file that the list names first.
    fn front_version(&self) -> Result<String> {
        let how = &self.entry()?.how;
        let files = how.files();
        let file = files.first();
        let file = file.context("the release list names no file with the version")?;
        let text = fs::read_to_string(self.root.join(file));
        how.read(
            0,
            &text.with_context(|| format!("the checkout has no {file}"))?,
        )
    }
}

/// Whether one of the texts in `value` is this one.
fn names(value: &Value, text: &str) -> bool {
    match value {
        Value::String(one) => one == text,
        Value::Array(all) => all.iter().any(|one| names(one, text)),
        Value::Object(all) => all.values().any(|one| names(one, text)),
        _ => false,
    }
}
