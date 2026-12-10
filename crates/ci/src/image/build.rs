//! Build and check the selected Podman images on a native Linux runner.

use std::{fs, path::Path};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use sha2::{Digest, Sha256};

use super::{
    Runtime,
    artifacts::{self, Lock, is_hex},
    builder_test, strings, verify,
};

pub(crate) const LOCK: &str = "containers/versions.toml";
const ROLES: [&str; 3] = ["toolchain", "builder", "seats"];

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Target {
    Toolchain,
    Builder,
    Seats,
    All,
    CheckBaseSources,
}

impl Target {
    fn selects(self, role: &str) -> bool {
        match self {
            Self::All => true,
            Self::Toolchain => role == "toolchain",
            Self::Builder => matches!(role, "toolchain" | "builder"),
            Self::Seats => matches!(role, "toolchain" | "seats"),
            Self::CheckBaseSources => false,
        }
    }
}

fn digest(podman: &mut dyn Runtime, role: &str, image: &str) -> Result<String> {
    let digest = podman.output(
        &strings(["image", "inspect", "--format", "{{.Digest}}", image]),
        None,
    )?;
    if !(digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })) {
        bail!("missing manifest digest for {role}");
    }
    Ok(digest)
}

struct Builder<'a> {
    root: &'a Path,
    target: String,
    arch: &'a str,
    prefix: String,
    directory: &'a Path,
}

impl Builder<'_> {
    fn build(
        &self,
        podman: &mut dyn Runtime,
        role: &str,
        arguments: &[(String, String)],
    ) -> Result<String> {
        let tag = format!("{}-{role}:{}", self.prefix, self.arch);
        let iidfile = self.directory.join(role);
        let containers = self.root.join("containers");
        let mut args = strings(["build", "--layers", "--platform", &self.target]);
        args.extend([
            "--iidfile".into(),
            iidfile.to_string_lossy().into_owned(),
            "--tag".into(),
            tag.clone(),
            "--file".into(),
            containers
                .join(format!("Containerfile.{role}"))
                .to_string_lossy()
                .into_owned(),
            "--ignorefile".into(),
            containers
                .join("context.ignore")
                .to_string_lossy()
                .into_owned(),
        ]);
        if role != "toolchain" {
            args.push("--pull=never".into());
        }
        for (name, value) in arguments {
            args.push("--build-arg".into());
            args.push(format!("{name}={value}"));
        }
        args.push(".".into());
        podman
            .stream(&args, self.root)
            .with_context(|| format!("build the {role} image"))?;
        let id = fs::read_to_string(&iidfile).with_context(|| format!("read {role} image id"))?;
        let image = id.trim().trim_start_matches("sha256:").to_owned();
        println!("{tag} {}", digest(podman, role, &image)?);
        Ok(image)
    }
}

fn check_base_sources(
    podman: &mut dyn Runtime,
    root: &Path,
    target: &str,
    base: &str,
    apt_args: &[(String, String)],
) -> Result<()> {
    let mut args = strings([
        "run",
        "--rm",
        "--read-only",
        "--network=none",
        "--platform",
        target,
        "--entrypoint",
        "/bin/sh",
        "-i",
    ]);
    for (name, value) in apt_args {
        if name.ends_with("_ORIGINS") {
            args.push("--env".into());
            args.push(format!("{name}={value}"));
        }
    }
    args.extend(strings([base, "-s", "--", "--classify-sources"]));
    let script = fs::read_to_string(root.join("containers/apt-install.sh"))
        .context("read containers/apt-install.sh")?;
    let family = podman.output(&args, Some(&script))?;
    println!("Ubuntu source family for {base}: {family}");
    Ok(())
}

/// Check the base image's sources, then build, verify and test the selected roles.
pub(crate) fn run(
    podman: &mut dyn Runtime,
    root: &Path,
    selected: Target,
    lock_path: &Path,
    (os, machine): (&str, &str),
) -> Result<()> {
    let (lock, sources) = artifacts::load(lock_path)?;
    if !re!(r"^[^@]+@sha256:[0-9a-f]{64}$").is_match(&lock.base) {
        bail!("base must be pinned by digest");
    }
    let arch = match machine {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let target = format!("{os}/{arch}");
    if !lock.platforms.contains(&target) {
        bail!("unsupported native platform {target}");
    }
    let base = format!("{}:{}", sources.base_repository, lock.base);
    let apt_args = artifacts::ubuntu_args(&sources)?;
    check_base_sources(podman, root, &target, &base, &apt_args)?;
    if selected == Target::CheckBaseSources {
        return Ok(());
    }
    let assets = lock
        .assets
        .get(arch)
        .with_context(|| format!("no assets for {arch}"))?;
    let release = artifacts::nats(&lock, &sources, &format!("linux-{arch}"))?;
    let mut toolchain_args = apt_args;
    for (name, value) in [
        ("BASE", base.clone()),
        ("APT_PACKAGES", artifacts::apt_words(&lock, &lock.apt)),
        (
            "BUILD_PACKAGES",
            artifacts::apt_words(&lock, &lock.build_apt),
        ),
        ("RUST_TOOLCHAINS", lock.rust.join(" ")),
        ("NATS_NAME", release.name.clone()),
        ("NATS_URL", release.url.clone()),
        ("NATS_SHA256", release.sha256.clone()),
    ] {
        toolchain_args.push((name.to_owned(), value));
    }
    println!(
        "base {base}\nNATS {} sha256:{}",
        release.url, release.sha256
    );
    let skill = fs::read(root.join("skill/SKILL.md")).context("read skill/SKILL.md")?;
    let skill = hex::encode(Sha256::digest(skill));
    let tmp = tempfile::tempdir()?;
    let builder = Builder {
        root,
        target,
        arch,
        prefix: sources.local_image_prefix.clone(),
        directory: tmp.path(),
    };
    let toolchain = builder.build(podman, "toolchain", &toolchain_args)?;
    for role in ROLES.into_iter().filter(|role| selected.selects(role)) {
        let image = if role == "toolchain" {
            toolchain.clone()
        } else {
            let mut arguments = vec![("TOOLCHAIN".to_owned(), toolchain.clone())];
            if role == "seats" {
                if !is_hex(&assets.agy_sha512, 128) {
                    bail!("invalid agy SHA-512 for {arch}");
                }
                let agy_url = format!(
                    "{}/{}",
                    sources.agy_base.trim_end_matches('/'),
                    assets.agy_asset
                );
                let agy_url = artifacts::url(&agy_url, &["https"])?.to_owned();
                println!("agy {agy_url} sha512:{}", assets.agy_sha512);
                for (name, value) in [
                    ("CLAUDE", lock.claude.clone()),
                    ("CODEX", lock.codex.clone()),
                    ("AGY_URL", agy_url),
                    ("AGY_SHA512", assets.agy_sha512.clone()),
                ] {
                    arguments.push((name.to_owned(), value));
                }
            }
            builder.build(podman, role, &arguments)?
        };
        verify::verify(podman, &image, role, &lock, &skill)?;
        if role == "builder" {
            let digest = digest(podman, role, &image)?;
            builder_test::run(podman, &image, &digest)?;
        }
        if role == "toolchain" {
            // Exercise the same verifier with a stale lock against this image.
            let stale = Lock {
                nats: "0.0.0".into(),
                ..lock.clone()
            };
            let rejected = verify::verify(podman, &image, role, &stale, &skill)
                .err()
                .is_some_and(|e| {
                    format!("{e:#}").contains(r#"nats-server: expected "nats-server: v0.0.0""#)
                });
            if !rejected {
                bail!("image verification did not reject the NATS version mismatch");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::image::Captured;

    pub(crate) fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    pub(crate) fn real_lock() -> Lock {
        toml::from_str(&fs::read_to_string(repo().join(LOCK)).unwrap()).unwrap()
    }

    /// Records each Podman call and answers it like a passing image.
    struct Recorder {
        calls: Vec<(Vec<String>, Option<String>)>,
        lock: Lock,
        skill: String,
    }

    impl Runtime for Recorder {
        fn stream(&mut self, args: &[String], _cwd: &Path) -> Result<()> {
            let iidfile = &args[args.iter().position(|a| a == "--iidfile").unwrap() + 1];
            fs::write(iidfile, "sha256:image-id").unwrap();
            self.calls.push((args.to_vec(), None));
            Ok(())
        }

        fn capture(&mut self, args: &[String], stdin: Option<&str>) -> Result<Captured> {
            self.calls.push((args.to_vec(), stdin.map(str::to_owned)));
            let stdout = match args[0].as_str() {
                "image" => format!("sha256:{}", "a".repeat(64)),
                "run" if args.iter().any(|a| a == "--classify-sources") => "archive\n".into(),
                "run" => {
                    let role = if args.iter().any(|a| a.contains("'claude' '--version'")) {
                        "seats"
                    } else {
                        "toolchain"
                    };
                    verify::tests::matching(&self.lock, role, &self.skill)
                }
                other => panic!("unexpected podman {other}"),
            };
            Ok(Captured {
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    const SOURCES: &str = r#"
nats_url = "https://releases.example/another-owner/{version}/{asset}"
base_repository = "base.example/project/os"
agy_base = "https://clis.example/vendor"
local_image_prefix = "images.example/staging/role"
[ubuntu]
archive_origins = ["original.example/archive"]
ports_origins = ["original.example/ports"]
archive_mirrors = ["https://apt.example/archive"]
ports_mirrors = ["https://apt.example/ports"]
"#;

    fn mirrored() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("lock.toml");
        let text = fs::read_to_string(repo().join(LOCK)).unwrap();
        fs::write(
            &lock,
            text.replace("../examples/artifact-sources.toml", "sources.toml"),
        )
        .unwrap();
        fs::write(tmp.path().join("sources.toml"), SOURCES).unwrap();
        (tmp, lock)
    }

    #[test]
    fn ci_selects_the_mirrored_release_for_each_platform() {
        let (_tmp, path) = mirrored();
        let (lock, sources) = artifacts::load(&path).unwrap();
        let pins = real_lock();
        for (platform, digest) in &pins.nats_sha256 {
            let name = format!("nats-server-v{}-{platform}", pins.nats);
            assert_eq!(
                artifacts::nats(&lock, &sources, platform).unwrap(),
                artifacts::Release {
                    url: format!(
                        "https://releases.example/another-owner/{}/{name}.tar.gz",
                        pins.nats
                    ),
                    name,
                    sha256: digest.clone(),
                }
            );
        }
    }

    #[test]
    fn the_image_build_selects_the_same_mirrored_release() {
        let (_tmp, path) = mirrored();
        let pins = real_lock();
        let skill = hex::encode(Sha256::digest(
            fs::read(repo().join("skill/SKILL.md")).unwrap(),
        ));
        let mut podman = Recorder {
            calls: Vec::new(),
            lock: pins.clone(),
            skill,
        };
        run(
            &mut podman,
            &repo(),
            Target::Seats,
            &path,
            ("linux", "x86_64"),
        )
        .unwrap();
        let calls = podman.calls;
        let builds: Vec<_> = calls.iter().filter(|(a, _)| a[0] == "build").collect();
        let [(tools, _), (seats, _)] = builds[..] else {
            panic!("expected two builds: {calls:?}");
        };
        let (check, input) = &calls[0];
        let base = format!("base.example/project/os:{}", pins.base);
        assert_eq!(
            check[check.len() - 4..],
            [base.as_str(), "-s", "--", "--classify-sources"]
        );
        assert_eq!(
            input.as_deref(),
            Some(
                fs::read_to_string(repo().join("containers/apt-install.sh"))
                    .unwrap()
                    .as_str()
            )
        );
        let has = |args: &[String], value: &str| args.iter().any(|a| a == value);
        assert!(has(check, "--network=none"));
        assert!(has(check, "APT_ARCHIVE_ORIGINS=original.example/archive"));
        assert!(has(check, "APT_PORTS_ORIGINS=original.example/ports"));
        assert!(!check.iter().any(|a| a.contains("MIRRORS")));
        assert!(has(tools, &format!("BASE={base}")));
        assert!(has(tools, "images.example/staging/role-toolchain:amd64"));
        assert!(has(
            tools,
            "APT_ARCHIVE_MIRRORS=https://apt.example/archive"
        ));
        // hgl-ai#1554: package names, a floor where the lock sets one, no snapshot.
        let packages = tools
            .iter()
            .find_map(|a| a.strip_prefix("APT_PACKAGES="))
            .unwrap();
        assert!(packages.split(' ').any(|w| w == "git"), "{packages}");
        assert!(packages.split(' ').any(|w| w == "nodejs>=18"), "{packages}");
        assert!(!packages.replace(">=", "").contains('='), "{packages}");
        assert!(has(tools, "BUILD_PACKAGES=file musl-tools"));
        assert!(
            !tools
                .iter()
                .any(|a| a.contains("SNAPSHOT") || a.contains("APT_PLAN"))
        );
        assert!(has(
            tools,
            &format!("NATS_SHA256={}", pins.nats_sha256["linux-amd64"])
        ));
        assert!(has(
            tools,
            &format!(
                "NATS_URL=https://releases.example/another-owner/{0}/nats-server-v{0}-linux-amd64.tar.gz",
                pins.nats
            )
        ));
        assert!(has(
            tools,
            &format!("RUST_TOOLCHAINS={}", pins.rust.join(" "))
        ));
        assert!(!has(tools, "--pull=never") && has(seats, "--pull=never"));
        assert!(has(seats, "TOOLCHAIN=image-id"));
        assert!(has(
            seats,
            &format!(
                "AGY_URL=https://clis.example/vendor/{}",
                pins.assets["amd64"].agy_asset
            )
        ));
        assert!(has(
            seats,
            &format!("AGY_SHA512={}", pins.assets["amd64"].agy_sha512)
        ));
        // The toolchain is verified, then checked against a stale lock, then seats.
        let verified: Vec<_> = calls
            .iter()
            .filter(|(a, _)| a[0] == "run" && a.iter().any(|x| x == "sh"))
            .map(|(a, _)| a[a.len() - 1].contains("'claude' '--version'"))
            .collect();
        assert_eq!(verified, [false, false, true]);
        assert!(calls.iter().all(|(a, _)| a[0] != "exec"));
    }

    #[test]
    fn the_lock_must_pin_the_base_and_name_the_native_platform() {
        let (tmp, path) = mirrored();
        let text = fs::read_to_string(&path).unwrap();
        let mut podman = Recorder {
            calls: Vec::new(),
            lock: real_lock(),
            skill: String::new(),
        };
        let error = run(
            &mut podman,
            &repo(),
            Target::All,
            &path,
            ("linux", "riscv64"),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(error, "unsupported native platform linux/riscv64");
        let unpinned = tmp.path().join("unpinned.toml");
        fs::write(
            &unpinned,
            re!(r#"(?m)^base = .*$"#)
                .replace(&text, r#"base = "26.04""#)
                .as_ref(),
        )
        .unwrap();
        let error = run(
            &mut podman,
            &repo(),
            Target::All,
            &unpinned,
            ("linux", "x86_64"),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(error, "base must be pinned by digest");
        assert!(podman.calls.is_empty());
        run(
            &mut podman,
            &repo(),
            Target::CheckBaseSources,
            &path,
            ("linux", "x86_64"),
        )
        .unwrap();
        assert_eq!(podman.calls.len(), 1);
    }
}
