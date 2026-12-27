#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    #[test]
    fn selected_binding_matches_cap_grant_and_cleans_up_both_sessions() -> Result<()> {
        let tmp = OwnedDir::new("binding")?;
        let home = tmp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for name in ["bin", "queue-bridge", "logins", "logins/selected"] {
            files::directory(&home.join(name), true)?;
        }
        let host = Host::open_at(home.clone(), true)?;
        let login = home.join("logins/selected");
        let credential = login.join(".credentials.json");
        host.managed.write(&credential, "fixture", None)?;
        let sessions = login.join("sessions");
        for profile in ["implementor", "reviewer"] {
            let mut scratch = Scratch::default();
            let (binding, sibling) = bindings(&host, &home, Some("selected"), &mut scratch)?;
            assert_eq!(binding.parent(), Some(sessions.as_path()));
            assert_eq!(sibling.parent().unwrap().parent(), Some(sessions.as_path()));
            assert!(!sibling.starts_with(&binding));
            assert_eq!(binding.join(".credentials.json").read_link()?, credential);
            let cmd = capped(
                &Cmd::new("cap"),
                &Limits::default(),
                profile,
                &home,
                &binding,
            );
            let grants = cmd
                .args
                .windows(2)
                .filter(|a| a[0] == "--writable")
                .map(|a| Path::new(&a[1]))
                .collect::<Vec<_>>();
            assert_eq!(
                grants,
                if profile == "implementor" {
                    vec![home.as_path(), binding.as_path()]
                } else {
                    vec![binding.as_path()]
                }
            );
            host.managed.write(&sibling, "other", None)?;
            drop(scratch);
            assert_eq!(fs::read_dir(&sessions)?.count(), 0);
            assert_eq!(fs::read_to_string(&credential)?, "fixture");
        }
        fs::set_permissions(&credential, fs::Permissions::from_mode(0o644))?;
        assert!(bindings(&host, &home, Some("selected"), &mut Scratch::default()).is_err());
        Ok(())
    }

    #[test]
    fn cap_gets_sessions_and_steps_while_usage_gets_the_login() -> Result<()> {
        use hgl_ai_kit::hub::cred::Credential;
        let tmp = OwnedDir::new("profile")?;
        let home = tmp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for name in [
            "bin",
            "work",
            "build",
            "test",
            "queue-bridge",
            "logins",
            "logins/selected",
            "credentials",
            "services",
            ".local",
            ".local/bin",
            ".cargo",
            ".cargo/bin",
        ] {
            files::directory(&home.join(name), true)?;
        }
        let host = Host::open_at(home.clone(), true)?;
        let mut s = Settings::bootstrap("one", "worker", "nats://127.0.0.1:0");
        s.logins.insert(
            "selected".into(),
            crate::client::Login {
                runtime: "claude".into(),
                user: s.user.clone(),
                login_dir: true,
            },
        );
        let write = |name: &str, text: &str| host.managed.write(&home.join(name), text, None);
        write("logins/selected/.credentials.json", "fixture")?;
        let layout = crate::hub::contracts()?;
        let own = |name: &str| match layout.units.iter().any(|u| u.unit == name && u.per_host) {
            true => format!("{name}.one"),
            false => name.to_owned(),
        };
        for name in ["bridge.one".into(), own("builder"), own("tester")] {
            write(
                &format!("credentials/{name}.cred"),
                &Credential::generate(&name)?.render(),
            )?;
        }
        for name in ["builder", "tester"] {
            write(&format!("services/{name}.toml"), "fixture")?;
        }
        // A child writes each program. This process never holds one open for
        // writing, so no sibling test's fork can inherit the descriptor and
        // make the exec fail with ETXTBSY (hgl-ai#3306).
        let exe = |name: &str, text: &str| -> Result<()> {
            let path = home.join(name);
            let script = r#"umask 077; cat > "$1"; chmod 700 "$1""#;
            let cmd = Cmd::new("/bin/sh").args(["-ceu", script, "write"]);
            let out = RealSystem.run(&cmd.arg(path.to_str().context("path")?).secret(text))?;
            ensure!(out.ok(), "cannot write {name}");
            Ok(())
        };
        exe(".local/bin/claude", "#!/bin/sh\nexec quota-fixture\n")?;
        exe(
            ".cargo/bin/quota-fixture",
            r#"#!/bin/sh
set -eu
[ ! -e "$HOME/usage" ]
echo checked > "$HOME/usage"
now=$(date -u +%Y%m%dT%H%M%SZ)
printf '{"runtime":"claude","host":"one","login":"selected","account":"7a3c9e1b2d44","observed_at":"%s","collected_at":"%s","source_age_s":0,"buckets":[{"scope":"all","window":"5h","used_pct":20}]}\n' "$now" "$now"
"#,
        )?;
        let seat = r#"#!/bin/sh
set -eu
exec 2>"$HOME/usage.err"
[ "$*" = "usage --account selected --json" ]
cd "$HOME/logins/selected"
exec claude
"#;
        let cap = r#"#!/bin/sh
set -eu
[ "$1" = cap ] && [ "$5" = --profile ] || exit 1
profile=$6
shift 6
[ "$1" = --writable ]
case "$profile" in
build|test)
    [ "$3" = -- ] && [ "$4" = /bin/sh ] && [ "$5" = -ceu ] || exit 1
    [ -f "$8" ] && [ -f "$9" ] || exit 1
    ;;
implementor|reviewer)
    if [ "$profile" = implementor ]; then touch "$2/write"; shift 2; fi
    [ "$3" = -- ] && [ "$5" = --cwd ] && [ "$7" = "$2" ] || exit 1
    [ -f "$8" ] && [ -f "$9" ] || exit 1
    if [ -L "$2/.credentials.json" ]; then
        [ "$(readlink "$2/.credentials.json")" = "$HOME/logins/selected/.credentials.json" ]
        [ "$(dirname "$2")" = "$HOME/logins/selected/sessions" ]
        [ "$(dirname "$(dirname "$8")")" = "$(dirname "$2")" ]
    fi
    umask 077
    touch "$2/ok"
    echo '{"groups":[{"group":"cap","unit":"cap"}]}' > "$2/groups"
    ;;
*) exit 1 ;;
esac
echo confined
"#;
        for (unit, body) in [("cap", cap), ("seat-claude", seat)] {
            exe(&format!("bin/{unit}"), body)?;
            s.program
                .insert(unit.into(), crate::client::digest(body.as_bytes()));
        }
        let report = checks(&host, &s);
        // The check drops the adaptor's stderr; only fixture text can be in it.
        let ran = home.join("usage").exists();
        let stderr = fs::read_to_string(home.join("usage.err"));
        assert!(
            !hgl_ai_kit::way::any_fail(&report),
            "{report:?}; usage ran: {ran}, stderr: {stderr:?}"
        );
        assert!(ran);
        for worker in crate::requests::WORKERS {
            worker_check(&host, &s, worker)?;
        }
        fs::remove_file(home.join(format!("credentials/{}.cred", own("builder"))))?;
        assert!(worker_check(&host, &s, "builder").is_err());
        fs::remove_file(home.join("credentials/bridge.one.cred"))?;
        assert!(role_check(&host, &s, "reviewer", Some("selected")).is_err());
        // The report names why a usage check failed.
        s.program
            .insert("seat-claude".into(), crate::client::digest(b"other"));
        assert_eq!(checks(&host, &s)[0].detail, "program digest mismatch");
        Ok(())
    }
}
