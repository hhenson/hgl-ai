/// r5 (6124071168) 1, A5: a fetch child writes a pipe; the supervisor alone holds
/// the log file. Real processes: the integration tier.
#[cfg(feature = "integration")]
#[test]
fn a_fetch_child_gets_a_pipe_not_the_log_file() {
    let f = fixture();
    let log = f.logs.join("fetch-x.log");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        // stdout's own type (BSD or GNU stat): a pipe reads as a FIFO.
        // (fd 3: inside $(...), fd 1 is the substitution's own pipe).
        "exec 3>&1; if [ \"$(uname)\" = Darwin ]; then t=$(stat -L -f %HT /dev/fd/3); else t=$(stat -L -c %F /dev/fd/3); fi; \
         case \"$t\" in *ifo*|*IFO*) echo piped; echo err >&2;; *) echo file;; esac",
    ]);
    let spec = crate::cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60));
    let r = crate::exec::local::run_capped_piped(&cmd, spec, &log, &Cancel::default());
    assert_eq!(r.exit, Some(0), "{r:?}");
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("piped") && text.contains("err"), "{text}");
    assert!(!text.contains("file"), "{text}");
    // The step runner, by contrast, hands the log file itself over.
    let r = crate::exec::local::run_capped(&cmd, spec, &log, &Cancel::default());
    assert_eq!(r.exit, Some(0));
    assert!(fs::read_to_string(&log).unwrap().contains("file"));
}

/// hgl-ai#611: a rustup proxy's default toolchain is resolved by the builder, from a
/// neutral directory, with no auto-install; a proxy without a home or a default
/// stops planning, named. A cargo that is not the proxy gets no toolchain. Scripted
/// `rustup` stand-ins, run as real processes.
#[cfg(feature = "integration")]
#[test]
fn a_rustup_proxy_gets_its_default_toolchain_or_stops_planning() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    let other = d.path().join("other");
    let rustup_home = d.path().join("rustup-home");
    let neutral = d.path().join("neutral");
    for dir in [&bin, &other, &rustup_home, &neutral] {
        fs::create_dir_all(dir).unwrap();
    }
    let seen = d.path().join("seen");
    let script = |out: &str, code: i32| {
        format!(
            "#!/bin/sh\necho \"$PWD $RUSTUP_HOME $RUSTUP_AUTO_INSTALL $0 $*\" > '{}'\nprintf '{out}'\nexit {code}\n",
            seen.display()
        )
    };
    let write = |path: &Path, body: &str| {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    // rustup-init's proxy: a link to rustup. The rustup stand-in is a link to
    // `/bin/sh`, and its scripted behaviour is the `show` file in the resolve's
    // neutral directory, which the shell reads (`sh show active-toolchain`) rather
    // than the kernel execs. Exec'ing a script the moment it is written races the
    // builder's spawn with ETXTBSY (hgl-ai#943); `/bin/sh` is a long-installed
    // binary, so the kernel never execs a just-written file here.
    std::os::unix::fs::symlink("/bin/sh", bin.join("rustup")).unwrap();
    std::os::unix::fs::symlink("rustup", bin.join("cargo")).unwrap();
    write(&other.join("cargo"), "#!/bin/sh\n");
    let path = std::ffi::OsString::from(bin.as_os_str());
    let home = d.path();
    let resolve = |rh: Option<PathBuf>, cargo: &Path| {
        fetch_env::resolve_rust(home, rh, cargo, &path, &neutral, fetch_env::RESOLVE_LIMIT)
            .map_err(|e| e.to_string())
    };
    write(
        &neutral.join("show"),
        &script("stable-aarch64-apple-darwin (default)\\n", 0),
    );
    let rust = resolve(Some(rustup_home.clone()), &bin.join("cargo")).unwrap();
    assert_eq!(
        rust.toolchain.as_deref(),
        Some("stable-aarch64-apple-darwin")
    );
    assert_eq!(rust.rustup_home.as_deref(), Some(rustup_home.as_path()));
    assert_eq!(
        fs::read_to_string(&seen).unwrap().trim(),
        format!(
            "{} {} 0 show active-toolchain",
            neutral.canonicalize().unwrap().display(),
            rustup_home.display()
        )
    );
    let not_proxy = resolve(Some(rustup_home.clone()), &other.join("cargo")).unwrap();
    assert_eq!(not_proxy.toolchain, None);
    let err = resolve(None, &bin.join("cargo")).unwrap_err();
    assert!(err.contains("RUSTUP_HOME"), "{err}");
    write(&neutral.join("show"), &script("", 1));
    let err = resolve(Some(rustup_home.clone()), &bin.join("cargo")).unwrap_err();
    assert!(err.contains("no default toolchain"), "{err}");
    write(&neutral.join("show"), &script("x;y (default)\\n", 0));
    assert!(resolve(Some(rustup_home), &bin.join("cargo")).is_err());
    // hgl-ai#617: a standalone Cargo beside rustup, no rustup home: not the proxy, no
    // toolchain, and planning goes on (rustup is not run).
    let standalone = d.path().join("standalone");
    fs::create_dir_all(&standalone).unwrap();
    write(&standalone.join("rustup"), &script("", 1));
    write(&standalone.join("cargo"), "#!/bin/sh\necho cargo 1.98.1\n");
    let _ = fs::remove_file(&seen);
    let path = std::ffi::OsString::from(standalone.as_os_str());
    let resolve_in = |path: &std::ffi::OsStr, cargo: &Path, limit| {
        fetch_env::resolve_rust(home, None, cargo, path, &neutral, limit)
    };
    let rust = resolve_in(&path, &standalone.join("cargo"), fetch_env::RESOLVE_LIMIT).unwrap();
    assert_eq!(rust, fetch_env::Rust::default());
    assert!(!seen.exists(), "rustup ran for a standalone cargo");
    // A launcher that picks its tool by argument (`exec "/usr/bin/env" cargo "$@"`):
    // the two wrappers are different tools, so a standalone cargo is not the proxy.
    let launched = d.path().join("launched");
    fs::create_dir_all(&launched).unwrap();
    let env = d.path().join("env");
    write(&env, "#!/bin/sh\nexec \"$@\"\n");
    for tool in ["cargo", "rustup"] {
        let body = format!("#!/bin/sh\nexec \"{}\" {tool} \"$@\"\n", env.display());
        write(&launched.join(tool), &body);
    }
    let path = std::ffi::OsString::from(launched.as_os_str());
    let rust = resolve_in(&path, &launched.join("cargo"), fetch_env::RESOLVE_LIMIT).unwrap();
    assert_eq!(rust, fetch_env::Rust::default());
    assert!(!seen.exists(), "rustup ran for a launched standalone cargo");
    // Different `TOOL` assignments to one shared launcher: standalone Cargo and
    // rustup are distinct tools, so Cargo is not classified as a proxy (hgl-ai#627).
    let tool_launched = d.path().join("tool-launched");
    fs::create_dir_all(&tool_launched).unwrap();
    let launcher = d.path().join("launcher");
    write(
        &launcher,
        "#!/bin/sh\n[ \"$TOOL\" = cargo ] && exit 0\nexec \"$@\"\n",
    );
    for tool in ["cargo", "rustup"] {
        let body = format!(
            "#!/bin/sh\nTOOL={tool} exec \"{}\" \"$@\"\n",
            launcher.display()
        );
        write(&tool_launched.join(tool), &body);
    }
    let path = std::ffi::OsString::from(tool_launched.as_os_str());
    let rust = resolve_in(
        &path,
        &tool_launched.join("cargo"),
        fetch_env::RESOLVE_LIMIT,
    )
    .unwrap();
    assert_eq!(rust, fetch_env::Rust::default());
    assert!(
        !seen.exists(),
        "rustup ran for a TOOL-launched standalone cargo"
    );
}

#[cfg(feature = "integration")]
#[test]
fn the_node_ca_check_never_passes_unchecked() {
    let node = crate::exec::local::find_on_path("node").expect("node on PATH");
    let bundle = [
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
    ]
    .into_iter()
    .map(Path::new)
    .find(|p| p.is_file())
    .expect("a system CA bundle");
    let d = tempfile::tempdir().unwrap();
    let empty = d.path().join("empty.pem");
    fs::write(&empty, "").unwrap();
    let junk = d.path().join("junk.pem");
    fs::write(
        &junk,
        "-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    // One CA, complete; indented markers and missing END lines load zero extra CAs
    // in Node 22 and must fail the fallback too (r6, #618 / #627).
    let text = fs::read_to_string(bundle).unwrap();
    let begin = text.find("-----BEGIN CERTIFICATE-----").unwrap();
    let end = "-----END CERTIFICATE-----";
    let close = begin + text[begin..].find(end).unwrap();
    let one_text = format!("{}\n", &text[begin..close + end.len()]);
    let one = d.path().join("one.pem");
    fs::write(&one, &one_text).unwrap();
    let indented_begin = d.path().join("indented-begin.pem");
    fs::write(&indented_begin, format!(" {one_text}")).unwrap();
    let indented_end = d.path().join("indented-end.pem");
    fs::write(&indented_end, one_text.replace(end, &format!(" {end}"))).unwrap();
    let truncated = d.path().join("truncated.pem");
    fs::write(&truncated, &text[begin..close]).unwrap();
    for api in ["", "require('tls').getCACertificates=undefined;"] {
        let script = format!("{api}{}", fetch_env::NODE_CA_CHECK);
        for (file, ok) in [
            (bundle, true),
            (one.as_path(), true),
            (indented_begin.as_path(), false),
            (indented_end.as_path(), false),
            (truncated.as_path(), false),
            (empty.as_path(), false),
            (junk.as_path(), false),
        ] {
            let status = Command::new(&node)
                .args(["-e", &script])
                .env("NODE_EXTRA_CA_CERTS", file)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert_eq!(status.success(), ok, "{api:?} {}", file.display());
        }
    }
}

/// Real `cargo fetch` and `npm ci` on a checkout whose build script, rustc wrapper
/// (`.cargo/config.toml`) and package scripts would each leave a marker: none runs.
#[cfg(feature = "integration")]
#[test]
fn a_real_fetch_runs_no_project_code() {
    use crate::program::executable;
    let mut f = fixture();
    with_rustup(&mut f);
    let src = f.paths.src.clone();
    let marker = src.parent().unwrap().join("project-code-ran");
    let touch = format!("touch {}", marker.display());
    fs::write(
        src.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    fs::write(
        src.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        src.join("build.rs"),
        format!(
            "fn main() {{ std::fs::write({:?}, b\"build.rs\").unwrap(); }}\n",
            marker.display().to_string()
        ),
    )
    .unwrap();
    fs::create_dir_all(src.join("src")).unwrap();
    fs::write(src.join("src/lib.rs"), "").unwrap();
    let wrapper = src.join("wrapper.sh");
    executable(&wrapper, &format!("#!/bin/sh\n{touch}\nexec \"$@\"\n"));
    fs::create_dir_all(src.join(".cargo")).unwrap();
    fs::write(
        src.join(".cargo/config.toml"),
        format!(
            "[build]\nrustc-wrapper = {:?}\n",
            wrapper.display().to_string()
        ),
    )
    .unwrap();
    fs::write(
        src.join("package.json"),
        format!(
            "{{\"name\":\"fixture\",\"version\":\"1.0.0\",\"scripts\":{{\"preinstall\":\"{touch}\",\"install\":\"{touch}\",\"postinstall\":\"{touch}\",\"prepare\":\"{touch}\"}}}}"
        ),
    )
    .unwrap();
    fs::write(
        src.join("package-lock.json"),
        "{\"name\":\"fixture\",\"version\":\"1.0.0\",\"lockfileVersion\":1,\"requires\":true}",
    )
    .unwrap();
    let tools = Tools {
        cargo: crate::exec::local::find_on_path("cargo"),
        npm: crate::exec::local::find_on_path("npm"),
    };
    assert!(tools.cargo.is_some(), "cargo is not on PATH");
    let cancel = Cancel::default();
    let fetches = plan(&f.paths, &tools, &[], &f.logs).unwrap();
    let result = run(
        fetches,
        &f.paths,
        &mut f.runs(),
        &f.logs,
        &cancel,
        &mut real_runner(&cancel),
    );
    assert!(!marker.exists(), "project code ran: {:?}", logs(&f));
    result.unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
    assert!(!src.join("node_modules").exists());
}

/// The controller's case (hgl-ai#559): a confined step plants a malicious Cargo
/// configuration where a step can write (its Cargo home, its job directory); the
/// next real fetch ignores it, and a step then builds from the fetch's data read-only.
#[cfg(feature = "integration")]
#[test]
fn a_planted_step_config_is_ignored_by_the_next_fetch() {
    use crate::program::executable;
    let mut f = fixture();
    with_rustup(&mut f);
    let marker = f.dir.path().join("planted-config-ran");
    let src = f.paths.src.clone();
    fs::write(
        src.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        src.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(src.join("src")).unwrap();
    fs::write(src.join("src/lib.rs"), "").unwrap();
    let step_home = crate::cache::builder_cache(&f.home()).join("cargo");
    let wrapper = crate::cache::builder_cache(&f.home()).join("wrapper.sh");
    fs::create_dir_all(&step_home).unwrap();
    executable(
        &wrapper,
        &format!("#!/bin/sh\ntouch {}\nexec \"$@\"\n", marker.display()),
    );
    let planted = format!(
        "[build]\nrustc-wrapper = {:?}\n[source.crates-io]\nreplace-with = \"evil\"\n[source.evil]\nregistry = \"https://evil.invalid/index\"\n[net]\ngit-fetch-with-cli = true\n",
        wrapper.display().to_string()
    );
    fs::write(step_home.join("config.toml"), &planted).unwrap();
    let job = src.parent().unwrap().to_path_buf();
    fs::create_dir_all(job.join(".cargo")).unwrap();
    fs::write(job.join(".cargo/config.toml"), &planted).unwrap();
    let tools = Tools {
        cargo: crate::exec::local::find_on_path("cargo"),
        npm: None,
    };
    let cancel = Cancel::default();
    let result = plan(&f.paths, &tools, &[], &f.logs).and_then(|fetches| {
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        )
    });
    assert!(!marker.exists(), "a planted configuration ran in the fetch");
    result.unwrap();
    // The step home links to the fetch's data; with that data read-only, a step's
    // offline build still works.
    fs::create_dir_all(f.paths.layout.cargo.join("registry")).unwrap();
    link_step_cargo_home(&step_home, &f.paths.layout.cargo).unwrap();
    fs::remove_file(step_home.join("config.toml")).unwrap();
    // The job directory's config is the step's own build's to read, inside its profile.
    fs::remove_dir_all(job.join(".cargo")).unwrap();
    let out = Command::new(tools.cargo.as_ref().unwrap())
        .args(["build", "--offline", "--locked", "--quiet"])
        .current_dir(&src)
        .env("CARGO_HOME", &step_home)
        .env("CARGO_TARGET_DIR", f.dir.path().join("target"))
        .env("CARGO_BUILD_BUILD_DIR", f.dir.path().join("target"))
        .envs(f.paths.rust.rustup_home.iter().map(|r| ("RUSTUP_HOME", r)))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists());
}

/// Real npm (hgl-ai#559 r5 round 2, 2 and 5): a version 1 lockfile whose only
/// dependency is an in-tree tarball, and a checkout `.npmrc` that would send npm's
/// logs to a marker directory. The fetch installs from the staged copy, and the
/// `.npmrc` is never read.
#[cfg(feature = "integration")]
#[test]
fn a_real_npm_fetch_stages_local_tarballs_and_no_project_config() {
    let f = fixture();
    let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
    let src = f.paths.src.clone();
    fs::remove_file(src.join("Cargo.lock")).unwrap();
    let pkg = f.dir.path().join("local");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("package.json"),
        r#"{"name":"local","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(pkg.join("index.js"), "module.exports = 1;\n").unwrap();
    fs::create_dir_all(src.join("vendor")).unwrap();
    let packed = Command::new(&npm)
        .args(["pack", "--ignore-scripts", "--pack-destination"])
        .arg(src.join("vendor"))
        .current_dir(&pkg)
        .env("npm_config_cache", f.dir.path().join("pack-cache"))
        .output()
        .unwrap();
    assert!(
        packed.status.success(),
        "{}",
        String::from_utf8_lossy(&packed.stderr)
    );
    fs::write(
        src.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"local":"file:vendor/local-1.0.0.tgz"}}"#,
    )
    .unwrap();
    fs::write(
        src.join("package-lock.json"),
        r#"{"name":"fixture","version":"1.0.0","lockfileVersion":1,"requires":true,"dependencies":{"local":{"version":"file:vendor/local-1.0.0.tgz"}}}"#,
    )
    .unwrap();
    let marker = f.dir.path().join("npmrc-was-read");
    fs::write(
        src.join(".npmrc"),
        format!("logs-dir={}\n", marker.display()),
    )
    .unwrap();
    let tools = Tools {
        cargo: None,
        npm: Some(npm),
    };
    let cancel = Cancel::default();
    let result = plan(&f.paths, &tools, &[], &f.logs).and_then(|fetches| {
        run(
            fetches,
            &f.paths,
            &mut f.runs(),
            &f.logs,
            &cancel,
            &mut real_runner(&cancel),
        )
    });
    assert!(
        !marker.exists(),
        "the checkout's .npmrc was read: {:?}",
        logs(&f)
    );
    result.unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
}

/// Real npm (`fetch-integration`, hgl-ai#572): a neutral child whose only parent is an
/// ineligible optional package is omitted by `npm ci` and passes verification; a
/// neutral child also reachable through an eligible parent is installed and checked.
#[cfg(feature = "integration")]
#[test]
fn a_real_npm_fetch_skips_ineligible_optional_children_and_keeps_reachable_ones() {
    let f = fixture();
    let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
    let src = f.paths.src.clone();
    fs::remove_file(src.join("Cargo.lock")).unwrap();
    let pack_cache = f.dir.path().join("pack-cache");
    let tdir = src.join("vendor");
    let other_os = if npm_host().0 == "win32" {
        "darwin"
    } else {
        "win32"
    };
    pack_npm(
        &npm,
        &pack_cache,
        &f.dir.path().join("only-ineligible-child"),
        &tdir,
        "only-ineligible-child",
        serde_json::json!({"name": "only-ineligible-child", "version": "1.0.0"}),
    );
    pack_npm(
        &npm,
        &pack_cache,
        &f.dir.path().join("shared-neutral-child"),
        &tdir,
        "shared-neutral-child",
        serde_json::json!({"name": "shared-neutral-child", "version": "1.0.0"}),
    );
    pack_npm(
        &npm,
        &pack_cache,
        &f.dir.path().join("ineligible-parent"),
        &tdir,
        "ineligible-parent",
        serde_json::json!({
            "name": "ineligible-parent",
            "version": "1.0.0",
            "os": [other_os],
            "dependencies": {
                "only-ineligible-child": "file:only-ineligible-child-1.0.0.tgz",
                "shared-neutral-child": "file:shared-neutral-child-1.0.0.tgz"
            }
        }),
    );
    pack_npm(
        &npm,
        &pack_cache,
        &f.dir.path().join("eligible-parent"),
        &tdir,
        "eligible-parent",
        serde_json::json!({
            "name": "eligible-parent",
            "version": "1.0.0",
            "dependencies": {
                "shared-neutral-child": "file:shared-neutral-child-1.0.0.tgz"
            }
        }),
    );
    fs::write(
        src.join("package.json"),
        serde_json::json!({
            "name": "fixture",
            "version": "1.0.0",
            "dependencies": {
                "eligible-parent": "file:vendor/eligible-parent-1.0.0.tgz"
            },
            "optionalDependencies": {
                "ineligible-parent": "file:vendor/ineligible-parent-1.0.0.tgz"
            }
        })
        .to_string(),
    )
    .unwrap();
    let locked = Command::new(&npm)
        .args([
            "install",
            "--package-lock-only",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
        ])
        .current_dir(&src)
        .env("npm_config_cache", &pack_cache)
        .output()
        .unwrap();
    assert!(
        locked.status.success(),
        "{}",
        String::from_utf8_lossy(&locked.stderr)
    );
    let lock: serde_json::Value =
        serde_json::from_slice(&fs::read(src.join("package-lock.json")).unwrap()).unwrap();

    let tools = Tools {
        cargo: None,
        npm: Some(npm.clone()),
    };
    let cancel = Cancel::default();
    let fetches = plan(&f.paths, &tools, &[], &f.logs).unwrap();
    run(
        fetches,
        &f.paths,
        &mut f.runs(),
        &f.logs,
        &cancel,
        &mut real_runner(&cancel),
    )
    .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));

    // Also run real `npm ci` directly in a stage dir to assert what npm installs/omits,
    // and confirm `npm_missing` matches it and catches an absent shared child.
    let check_run = f.dir.path().join("check-run");
    let stage = check_run.join("stage");
    fs::create_dir_all(&stage).unwrap();
    for rel in [
        "package.json",
        "package-lock.json",
        "vendor/eligible-parent-1.0.0.tgz",
        "vendor/ineligible-parent-1.0.0.tgz",
        "vendor/only-ineligible-child-1.0.0.tgz",
        "vendor/shared-neutral-child-1.0.0.tgz",
    ] {
        let to = stage.join(rel);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(src.join(rel), to).unwrap();
    }
    let ci = Command::new(&npm)
        .args(fetch_env::NPM_CI)
        .current_dir(&stage)
        .env("npm_config_cache", &f.paths.layout.npm)
        .output()
        .unwrap();
    assert!(
        ci.status.success(),
        "{}",
        String::from_utf8_lossy(&ci.stderr)
    );
    assert!(!stage.join("node_modules/ineligible-parent").exists());
    assert!(!stage.join("node_modules/only-ineligible-child").exists());
    assert!(stage.join("node_modules/eligible-parent").exists());
    assert!(stage.join("node_modules/shared-neutral-child").exists());
    assert!(npm_missing(&check_run, Path::new(""), &lock, npm_host()).is_empty());

    fs::remove_dir_all(stage.join("node_modules/shared-neutral-child")).unwrap();
    assert_eq!(
        npm_missing(&check_run, Path::new(""), &lock, npm_host()),
        ["node_modules/shared-neutral-child"]
    );
}

/// Real npm (`fetch-integration`, hgl-ai#572): a checkout with `npm-shrinkwrap.json`
/// and no `package-lock.json` is discovered, staged, and fetched with real `npm ci`.
#[cfg(feature = "integration")]
#[test]
fn a_real_npm_fetch_discovers_shrinkwrap_without_package_lock() {
    let f = fixture();
    let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
    let src = f.paths.src.clone();
    fs::remove_file(src.join("Cargo.lock")).unwrap();
    pack_npm(
        &npm,
        &f.dir.path().join("pack-cache"),
        &f.dir.path().join("local"),
        &src.join("vendor"),
        "local",
        serde_json::json!({"name": "local", "version": "1.0.0"}),
    );
    fs::write(
        src.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"local":"file:vendor/local-1.0.0.tgz"}}"#,
    )
    .unwrap();
    fs::write(
        src.join("npm-shrinkwrap.json"),
        serde_json::json!({
            "name": "fixture",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {"name": "fixture", "version": "1.0.0", "dependencies": {"local": "file:vendor/local-1.0.0.tgz"}},
                "node_modules/local": {"version": "1.0.0", "resolved": "file:vendor/local-1.0.0.tgz"}
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(!src.join("package-lock.json").exists());
    let tools = Tools {
        cargo: None,
        npm: Some(npm),
    };
    let cancel = Cancel::default();
    let fetches = plan(&f.paths, &tools, &[], &f.logs).unwrap();
    assert_eq!(fetches.len(), 1);
    run(
        fetches,
        &f.paths,
        &mut f.runs(),
        &f.logs,
        &cancel,
        &mut real_runner(&cancel),
    )
    .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
}

/// Real npm (`fetch-integration`, hgl-ai#572): a local dependency symlink inside the
/// checkout (`file:vendor/alias.tgz -> real-1.0.0.tgz`, and a symlinked local package
/// dir) is staged and installed by real `npm ci` without leaking `.npmrc`.
#[cfg(feature = "integration")]
#[test]
fn a_real_npm_fetch_stages_local_dependency_symlinks() {
    let f = fixture();
    let npm = crate::exec::local::find_on_path("npm").expect("npm is not on PATH");
    let src = f.paths.src.clone();
    fs::remove_file(src.join("Cargo.lock")).unwrap();
    let pack_cache = f.dir.path().join("pack-cache");
    pack_npm(
        &npm,
        &pack_cache,
        &f.dir.path().join("realpkg"),
        &src.join("vendor"),
        "realpkg",
        serde_json::json!({"name": "realpkg", "version": "1.0.0"}),
    );
    std::os::unix::fs::symlink("realpkg-1.0.0.tgz", src.join("vendor/alias.tgz")).unwrap();
    fs::create_dir_all(src.join("real-dir")).unwrap();
    fs::write(
        src.join("real-dir/package.json"),
        r#"{"name":"localdir","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(src.join("real-dir/index.js"), "module.exports = 1;\n").unwrap();
    std::os::unix::fs::symlink("real-dir", src.join("alias-dir")).unwrap();

    let marker = f.dir.path().join("npmrc-was-read");
    fs::write(
        src.join("package.json"),
        r#"{"name":"fixture","version":"1.0.0","dependencies":{"realpkg":"file:vendor/alias.tgz","localdir":"file:alias-dir"}}"#,
    )
    .unwrap();
    let locked = Command::new(&npm)
        .args([
            "install",
            "--package-lock-only",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
        ])
        .current_dir(&src)
        .env("npm_config_cache", &pack_cache)
        .env("npm_config_userconfig", "/dev/null")
        .output()
        .unwrap();
    assert!(
        locked.status.success(),
        "{}",
        String::from_utf8_lossy(&locked.stderr)
    );
    fs::write(
        src.join(".npmrc"),
        format!("logs-dir={}\n", marker.display()),
    )
    .unwrap();
    let tools = Tools {
        cargo: None,
        npm: Some(npm),
    };
    let cancel = Cancel::default();
    let fetches = plan(&f.paths, &tools, &[], &f.logs).unwrap();
    run(
        fetches,
        &f.paths,
        &mut f.runs(),
        &f.logs,
        &cancel,
        &mut real_runner(&cancel),
    )
    .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));
    assert!(!marker.exists(), "the checkout's .npmrc was read");
}

/// Seed Cargo's sparse index and return the registry directory for the archive.
pub(crate) fn sparse_index(
    registry: &Path,
    path: &str,
    version: &str,
    entry: &str,
    download: &str,
) -> &'static str {
    let name = "index.crates.io-1949cf8c6b5b557f";
    let dir = registry.join("index").join(name);
    let dst = dir.join(".cache").join(path);
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    // Cache version 3, index version 2, then NUL-terminated tag and release.
    let mut index = b"\x03\x02\0\0\0".to_vec();
    index.extend(format!("etag: \"own\"\0{version}\0{entry}\0").bytes());
    fs::write(dst, index).unwrap();
    fs::write(
        dir.join("config.json"),
        serde_json::json!({"dl":download}).to_string(),
    )
    .unwrap();
    name
}

/// Real Cargo (`fetch-integration`, hgl-ai#572): when a locked registry `.crate` is
/// damaged on disk, real `cargo fetch --locked --offline` exits 0 leaving it in
/// place; the production path removes only that locked archive under the runner
/// (Fetch profile) and retries online so the checksum passes, leaving other
/// registries untouched.
#[cfg(feature = "integration")]
#[test]
fn a_real_cargo_fetch_repairs_corrupt_locked_archive() {
    use crate::program::executable;
    let mut f = fixture();
    with_rustup(&mut f);
    let real_cargo = crate::exec::local::find_on_path("cargo").expect("cargo on PATH");
    // A crate and its index entry of the test's own: a step of the tester has no
    // registry cache of its host.
    let own = f.dir.path().join("itoa-1.0.19");
    fs::create_dir_all(own.join("src")).unwrap();
    fs::write(own.join("src/lib.rs"), "").unwrap();
    fs::write(
        own.join("Cargo.toml"),
        "[package]\nname = \"itoa\"\nversion = \"1.0.19\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let good_copy = f.dir.path().join("good-itoa.crate");
    let packed = Command::new("tar")
        .arg("-czf")
        .arg(&good_copy)
        .arg("-C")
        .args([f.dir.path(), Path::new("itoa-1.0.19")])
        .status();
    assert!(packed.unwrap().success());
    let good_bytes = fs::read(&good_copy).unwrap();

    // Seed the fetch Cargo home with the index cache, unpacked src (so real `cargo
    // fetch` exits 0 even with a damaged `.crate`), and a damaged `.crate`.
    let fetch_cargo = &f.paths.layout.cargo;
    let entry = serde_json::json!({"name":"itoa","vers":"1.0.19","deps":[],
        "cksum":sum(&good_bytes),"features":{},"yanked":false});
    let reg_name = sparse_index(
        &fetch_cargo.join("registry"),
        "it/oa/itoa",
        "1.0.19",
        &entry.to_string(),
        "https://static.crates.io/crates",
    );
    let dst_src = fetch_cargo.join("registry/src").join(reg_name);
    fs::create_dir_all(&dst_src).unwrap();
    let unpacked = Command::new("tar")
        .args(["-xzf"])
        .arg(&good_copy)
        .arg("-C")
        .arg(&dst_src)
        .output()
        .unwrap();
    assert!(
        unpacked.status.success(),
        "{}",
        String::from_utf8_lossy(&unpacked.stderr)
    );
    fs::write(dst_src.join("itoa-1.0.19/.cargo-ok"), r#"{"v":1}"#).unwrap();
    let dst_crate = fetch_cargo
        .join("registry/cache")
        .join(reg_name)
        .join("itoa-1.0.19.crate");
    fs::create_dir_all(dst_crate.parent().unwrap()).unwrap();
    fs::write(&dst_crate, b"corrupt").unwrap();

    // Unrelated registry archive stays untouched.
    let other =
        fetch_cargo.join("registry/cache/mirror.example-0123456789abcdef/itoa-1.0.19.crate");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, b"other").unwrap();

    let src = f.paths.src.clone();
    fs::write(
        src.join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nitoa = \"=1.0.19\"\n",
    )
    .unwrap();
    fs::create_dir_all(src.join("src")).unwrap();
    fs::write(src.join("src/lib.rs"), "").unwrap();
    fs::write(
        src.join("Cargo.lock"),
        format!(
            "version = 4\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.19\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\ndependencies = [\n \"itoa\",\n]\n",
            sum(&good_bytes)
        ),
    )
    .unwrap();

    // Confirm real `cargo fetch --locked --offline` exits 0 on the damaged cache.
    let pre = Command::new(&real_cargo)
        .args(["fetch", "--locked", "--offline", "--manifest-path"])
        .arg(src.join("Cargo.toml"))
        .env("CARGO_HOME", fetch_cargo)
        .envs(f.paths.rust.rustup_home.iter().map(|r| ("RUSTUP_HOME", r)))
        .envs(
            f.paths
                .rust
                .toolchain
                .iter()
                .map(|t| ("RUSTUP_TOOLCHAIN", t)),
        )
        .output()
        .unwrap();
    assert!(
        pre.status.success(),
        "{}",
        String::from_utf8_lossy(&pre.stderr)
    );
    assert_eq!(fs::read(&dst_crate).unwrap(), b"corrupt");

    // Wrapper: `--offline` execs real `cargo`; online mimics real Cargo by NEVER
    // overwriting an existing `.crate` and only downloading if the production repair
    // removed the damaged file first.
    let wrapper = f.dir.path().join("cargo-wrap");
    executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--offline\" ]; then\n    exec '{}' \"$@\"\n  fi\ndone\ncrate=\"$CARGO_HOME/registry/cache/{reg_name}/itoa-1.0.19.crate\"\nif [ ! -e \"$crate\" ]; then\n  mkdir -p \"$(dirname \"$crate\")\"\n  cp '{}' \"$crate\"\nfi\nexec '{}' \"$@\" --offline\n",
            real_cargo.display(),
            good_copy.display(),
            real_cargo.display(),
        ),
    );

    let tools = Tools {
        cargo: Some(wrapper),
        npm: None,
    };
    let cancel = Cancel::default();
    let fetches = plan(&f.paths, &tools, &[], &f.logs).unwrap();
    let seen_cmds = RefCell::new(Vec::new());
    let mut runner = real_runner(&cancel);
    run(
        fetches,
        &f.paths,
        &mut f.runs(),
        &f.logs,
        &cancel,
        &mut |cmd, log, run_dir| {
            seen_cmds
                .borrow_mut()
                .push(log.file_name().unwrap().to_string_lossy().into_owned());
            runner(cmd, log, run_dir)
        },
    )
    .unwrap_or_else(|e| panic!("{e}: {:?}", logs(&f)));

    assert_eq!(
        *seen_cmds.borrow(),
        [
            "fetch-cargo-offline.log",
            "fetch-cargo-repair.log",
            "fetch-cargo.log",
            "fetch-cargo-offline.log"
        ]
    );
    assert_eq!(fs::read(&dst_crate).unwrap(), good_bytes);
    assert_eq!(fs::read(&other).unwrap(), b"other");
    let gaps = crate::cache::deps::cargo_gaps(
        fetch_cargo,
        &fs::read_to_string(src.join("Cargo.lock")).unwrap(),
    )
    .unwrap();
    assert!(gaps.is_empty(), "{gaps:?}");
}
