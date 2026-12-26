/// Real processes: the builder's own rustup invocations, with a scripted `rustup` (a
/// stateful stand-in) on the builder's `PATH`.
#[cfg(all(test, feature = "integration"))]
mod live {
    use super::*;
    use crate::program::executable;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const RUSTUP: &str = r#"#!/bin/sh
echo "$PWD|$HOME|$RUSTUP_AUTO_INSTALL|$*" >> "$RUSTUP_HOME/calls"
case "$1 $2" in
"toolchain list") cat "$RUSTUP_HOME/list" 2>/dev/null; exit 0;;
"toolchain install") [ -e "$RUSTUP_HOME/fail" ] && { echo "install refused" >&2; exit 1; }; case "$3" in *-apple-darwin) t=$3;; *) t=$3-aarch64-apple-darwin;; esac; echo "$t" > "$RUSTUP_HOME/list"
  printf 'rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrustfmt-aarch64-apple-darwin\n' > "$RUSTUP_HOME/comps"; exit 0;;
"component list") cat "$RUSTUP_HOME/comps"; exit 0;;
esac
case "$1" in
default) [ -e "$RUSTUP_HOME/lock-seen" ] || ls -a "$RUSTUP_HOME" > "$RUSTUP_HOME/lock-seen"
  echo "default_toolchain = \"$2-aarch64-apple-darwin\"" > "$RUSTUP_HOME/settings.toml"; exit 0;;
esac
exit 1
"#;

    struct Builder {
        dir: tempfile::TempDir,
        path: OsString,
        cargo: PathBuf,
    }

    impl Builder {
        fn new() -> Builder {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            for d in ["bin", "home", "rustup", "root", "logs", "src"] {
                fs::create_dir_all(dir.path().join(d)).unwrap();
            }
            let rustup = bin.join("rustup");
            executable(&rustup, RUSTUP);
            // rustup-init's proxy: a link to rustup.
            std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
            Builder {
                cargo: bin.join("cargo"),
                path: bin.into_os_string(),
                dir,
            }
        }

        fn pin(&self, text: &str) {
            fs::write(self.dir.path().join("src/rust-toolchain.toml"), text).unwrap();
        }

        fn ensure(&self) -> Result<(), String> {
            let d = self.dir.path();
            let e = Ensure {
                src: &d.join("src"),
                cargo: Some(&self.cargo),
                home: &d.join("home"),
                rustup_home: Some(&d.join("rustup")),
                path: &self.path,
                root: &d.join("root"),
                lock: &d.join("root/rustup-toolchain.lock"),
                log_dir: &d.join("logs"),
                launcher: &Launcher::unrecorded(),
            };
            ensure(&e, &Cancel::default())
        }

        fn provision(&self, root: &Path, channel: &str) -> Result<String, String> {
            let d = self.dir.path();
            fs::create_dir_all(root).unwrap();
            let p = Provision {
                rustup: &d.join("bin/rustup"),
                home: &d.join("home"),
                rustup_home: root,
                channel,
                host: None,
                launcher: &Launcher::unrecorded(),
            };
            provision_default(&p, &Cancel::default())
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("rustup/calls"))
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect()
        }
    }

    /// hgl-ai#703: a pin that is not installed is installed by the builder, once; the
    /// next build finds it and runs rustup only to look. Each call runs unconfined from
    /// the cache root, with the builder's home and no auto-install.
    #[test]
    fn a_missing_pin_is_installed_once_and_a_warm_one_is_not() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"1.100.0\"\ncomponents = [\"rustfmt\", \"clippy\"]\n");
        b.ensure().unwrap();
        let calls = b.calls();
        let installs: Vec<_> = calls
            .iter()
            .filter(|c| c.contains("|toolchain install"))
            .collect();
        assert_eq!(installs.len(), 1, "{calls:?}");
        assert!(installs[0].ends_with(
            "toolchain install 1.100.0 --profile minimal --no-self-update -c clippy -c rustfmt"
        ));
        let root = b.dir.path().join("root").canonicalize().unwrap();
        let home = b.dir.path().join("home");
        for c in &calls {
            assert!(
                c.starts_with(&format!("{}|{}|0|", root.display(), home.display())),
                "{c}"
            );
        }
        assert!(b.dir.path().join("logs/rustup-install.log").exists());
        let before = b.calls().len();
        b.ensure().unwrap();
        let after = b.calls();
        assert_eq!(after.len(), before + 2, "{after:?}");
        assert_eq!(
            after
                .iter()
                .filter(|c| c.contains("|toolchain install"))
                .count(),
            1
        );
    }

    /// A refused install stops the build and names the log of that invocation, which
    /// holds rustup's own words and which `build log` reads.
    #[test]
    fn a_refused_install_names_its_own_log() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"1.100.0\"\n");
        fs::write(b.dir.path().join("rustup/fail"), "").unwrap();
        let err = b.ensure().unwrap_err();
        assert!(err.ends_with("(log: rustup-install.log)"), "{err}");
        assert!(is_log("rustup-install.log"));
        let log = fs::read_to_string(b.dir.path().join("logs/rustup-install.log")).unwrap();
        assert!(log.contains("install refused"), "{log}");
    }

    /// A pin the builder will not name to rustup stops the build, named, and rustup is
    /// not run; a checkout with no pin runs nothing.
    #[test]
    fn an_unsupported_pin_stops_and_no_pin_runs_nothing() {
        let b = Builder::new();
        b.pin("[toolchain]\nchannel = \"stable --force\"\n");
        let err = b.ensure().unwrap_err();
        assert!(err.contains("channel is not"), "{err}");
        fs::remove_file(b.dir.path().join("src/rust-toolchain.toml")).unwrap();
        b.ensure().unwrap();
        assert!(b.calls().is_empty(), "{:?}", b.calls());
    }

    /// hgl-ai#4539: without rustup the Rust on `PATH` must be what the checkout names. One
    /// that is not, or does not run, ends the build with both versions and the repair.
    #[test]
    fn without_rustup_the_rustc_on_path_is_what_the_checkout_names() {
        let mut b = Builder::new();
        let d = b.dir.path().to_owned();
        let bin = d.join("home/toolchain/bin");
        fs::create_dir_all(&bin).unwrap();
        let program = |name: &str, text: &str, mode| {
            executable(&bin.join(name), text);
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        // It says where it ran: not in the checkout, whose files are untrusted.
        let rustc = |release: &str| {
            let ran = d.join("ran");
            format!(
                "#!/bin/sh\n[ \"$*\" = -vV ] || exit 9\npwd > '{}'\necho 'release: {release}'\n",
                ran.display()
            )
        };
        program("cargo", "#!/bin/sh\n", 0o755);
        // The rustup of the fixture is on PATH too, and this Cargo is not its proxy.
        b.path = std::env::join_paths([&bin, &d.join("bin")]).unwrap();
        b.cargo = bin.join("cargo");

        b.pin("[toolchain]\nchannel = \"1.100\"\n");
        program("rustc", &rustc("1.100.2"), 0o755);
        b.ensure().unwrap();
        let ran = fs::read_to_string(d.join("ran")).unwrap();
        let root = d.join("root").canonicalize().unwrap();
        assert_eq!(Path::new(ran.trim()).canonicalize().unwrap(), root);

        program("rustc", &rustc("1.99.0"), 0o755);
        let err = b.ensure().unwrap_err();
        for part in ["names Rust 1.100,", "is 1.99.0.", "the operator puts"] {
            assert!(err.contains(part), "{part}: {err}");
        }

        for (text, mode) in [("#!/bin/sh\nexit 1\n", 0o755), (&*rustc("1.100.2"), 0o644)] {
            program("rustc", text, mode);
            let err = b.ensure().unwrap_err();
            for part in [
                "names Rust 1.100,",
                "(log: rustc-version.log)",
                "the operator puts",
            ] {
                assert!(err.contains(part), "{part}: {err}");
            }
        }
        fs::remove_file(bin.join("rustc")).unwrap();
        let err = b.ensure().unwrap_err();
        assert!(err.contains("no rustc on the builder's PATH"), "{err}");

        // A checkout that names none is as before, whatever is on PATH.
        fs::remove_file(d.join("src/rust-toolchain.toml")).unwrap();
        b.ensure().unwrap();
        assert!(b.calls().is_empty(), "{:?}", b.calls());
    }

    /// BUILD-19: a lane's new rustup home gets its default before the lane takes a job:
    /// the channel with the base components, installed and set there, under the root's
    /// own lock. A root that names a default is left alone; a failed install is named.
    #[test]
    fn a_new_toolchain_root_is_provisioned_with_its_default() {
        let b = Builder::new();
        let root = b.dir.path().join("lane/toolchain.3");
        let named = b.provision(&root, "1.92.0").unwrap();
        assert_eq!(named, "1.92.0-aarch64-apple-darwin");
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let calls: Vec<&str> = calls
            .lines()
            .map(|l| l.rsplit('|').next().unwrap())
            .collect();
        assert_eq!(
            calls,
            [
                "toolchain list",
                "toolchain install 1.92.0 --profile minimal --no-self-update -c clippy -c rustfmt",
                "toolchain list",
                "component list --installed --toolchain 1.92.0",
                "default 1.92.0",
            ]
        );
        let seen = fs::read_to_string(root.join("lock-seen")).unwrap();
        assert!(
            seen.lines().any(|l| l == INSTALL_LOCK),
            "the lock is inside the root: {seen}"
        );
        // Provisioned: its components are looked at, nothing is installed again.
        assert_eq!(b.provision(&root, "1.92.0").unwrap(), named);
        let installs = || {
            fs::read_to_string(root.join("calls"))
                .unwrap()
                .lines()
                .filter(|l| l.contains("toolchain install"))
                .count()
        };
        assert_eq!(installs(), 1);
        // A named default missing a base component is completed (hgl-ai#778 r3 7180 F3).
        fs::write(
            root.join("comps"),
            "rustc-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\n",
        )
        .unwrap();
        assert_eq!(b.provision(&root, "1.92.0").unwrap(), named);
        assert_eq!(installs(), 2);
        let failing = b.dir.path().join("lane/toolchain.4");
        fs::create_dir_all(&failing).unwrap();
        fs::write(failing.join("fail"), "").unwrap();
        let err = b.provision(&failing, "1.92.0").unwrap_err();
        assert!(
            err.contains("could not provision 1.92.0") && err.contains("rustup-install.log"),
            "{err}"
        );
        assert_eq!(default_toolchain(&failing), None);
    }
}
