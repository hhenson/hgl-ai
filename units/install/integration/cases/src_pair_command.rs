/// The launcher as a real shell runs it.
#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::PermissionsExt;

    /// Written by a child, so that no fork of a sibling test holds it open for writing.
    fn place(path: &Path, version: &str) -> Result<()> {
        let text = format!("#!/bin/sh\necho \"{version} $# $2 ${{HGL_AI_ROOT-none}}\"\nexit 7\n");
        let made = Command::new("/bin/sh")
            .args([
                "-ceu",
                "printf %s \"$2\" > \"$1.new\"; chmod 755 \"$1.new\"; mv \"$1.new\" \"$1\"",
                "place",
            ])
            .arg(path)
            .arg(text)
            .status()?;
        ensure!(made.success(), "no program");
        Ok(())
    }

    #[test]
    fn a_launcher_starts_the_program_that_is_in_its_place_at_each_call() -> Result<()> {
        let dir = OwnedDir::new("repo#1 it's a place")?;
        let top = dir.path().canonicalize()?;
        let home = top.join("svc");
        let base = home.join(".local/share/hgl-v3");
        for sub in ["bin", "logins", "bridge", "nats"] {
            fs::create_dir_all(base.join(sub))?;
        }
        for sub in ["", "bin", "logins", "bridge", "nats"] {
            fs::set_permissions(base.join(sub), fs::Permissions::from_mode(0o700))?;
        }
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let host = Host::open_at(home, false)?;
        for name in ["tree", "cli"] {
            let unit = Unit {
                name: name.into(),
                program: top.join(name),
                dir: top.clone(),
                apps: vec![],
                copies: vec![],
                hands_over: false,
                home: host.home.clone(),
            };
            let launcher = top.join(format!("{name}-launcher"));
            fs::write(&launcher, text(&host, &unit)?)?;
            let run = |root: Option<&str>| -> Result<(Option<i32>, String)> {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg(&launcher).args(["one", "two words"]);
                cmd.env_remove("HGL_AI_ROOT");
                if let Some(root) = root {
                    cmd.env("HGL_AI_ROOT", root);
                }
                let out = cmd.output()?;
                Ok((out.status.code(), String::from_utf8(out.stdout)?))
            };
            let own = match name {
                "cli" => host.commands().display().to_string(),
                _ => "none".into(),
            };
            for version in ["first", "second"] {
                place(&unit.program, version)?;
                let said = format!("{version} 2 two words {own}\n");
                assert_eq!(run(None)?, (Some(7), said));
                let said = format!("{version} 2 two words /elsewhere\n");
                assert_eq!(run(Some("/elsewhere"))?, (Some(7), said));
            }
        }
        Ok(())
    }
}
