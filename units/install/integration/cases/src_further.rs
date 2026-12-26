#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn handover_uses_private_files_and_target_owned_commands() -> Result<()> {
        let temp = OwnedDir::new("further")?;
        let home = temp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for dir in ["bin", "logins"] {
            files::directory(&home.join(dir), true)?;
        }
        let put = |path: &str, body: &str, mode| -> Result<()> {
            fs::write(home.join(path), body)?;
            fs::set_permissions(home.join(path), fs::Permissions::from_mode(mode))?;
            Ok(())
        };
        put("host.toml", "fixture", 0o600)?;
        put("bin/confined-turn", "#!/bin/sh\nexit 0\n", 0o700)?;
        put(
            "bin/seat-claude",
            r#"#!/bin/sh
set -eu
[ "$HOME" = "$PWD" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/host.toml" ]
[ "$2" = --request ] && [ "$4" = --json ] || exit 1
dir=$(dirname "$3")
[ "$(dirname "$dir")" = "$HOME" ]
case "$1" in
    export) grep -Fq "$dir/bundle" "$3"; printf transfer > "$dir/bundle" ;;
    import) grep -Fq "$dir/bundle" "$3"; [ "$(cat "$dir/bundle")" = transfer ] ;;
    login) [ -d logins/selected ] ;;
    where|accepts|forget) grep -Fq selected "$3" ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        )?;
        assert_eq!(
            target(&home, "claude", true)?.get_program(),
            home.join("bin/confined-turn")
        );
        for verb in ["login", "accepts", "export", "import", "where", "forget"] {
            let mut cmd = target(&home, "claude", false)?;
            let mut output = vec![];
            let args = if verb == "login" {
                vec![verb, "selected", "pasted"]
            } else {
                vec![verb, "--request", "-", "--json"]
            };
            let mut input =
                &b"{\"account\":\"selected\",\"in\":\"host.toml\",\"out\":\"host.toml\"}\ntransfer"
                    [..];
            assert_eq!(
                request(&home, &mut cmd, &args, &mut input, &mut output)?,
                ExitCode::SUCCESS
            );
            if verb == "export" {
                assert_eq!(output, b"transfer");
            }
            assert_eq!(fs::read(home.join("host.toml"))?, b"fixture");
            assert!(!fs::read_dir(&home)?.any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".handover-")
            }));
        }
        let mut cmd = target(&home, "claude", false)?;
        assert!(
            request(
                &home,
                &mut cmd,
                &["export", "--request", "host.toml", "--json"],
                &mut io::empty(),
                &mut vec![]
            )
            .is_err()
        );
        assert!(target(&home, "../bin/seat-claude", false).is_err());
        let exe = home.join("bin/seat-claude");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o770))?;
        assert!(target(&home, "claude", false).is_err());
        fs::remove_file(&exe)?;
        symlink(home.join("bin/confined-turn"), &exe)?;
        assert!(target(&home, "claude", false).is_err());
        fs::set_permissions(&home, fs::Permissions::from_mode(0o770))?;
        assert!(target(&home, "claude", true).is_err());
        Ok(())
    }
}
