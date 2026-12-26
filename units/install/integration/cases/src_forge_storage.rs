#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use std::{fs, io::ErrorKind, process::Command};

    fn forgejo(work: &Path, args: &[&str]) -> std::io::Result<(bool, String)> {
        let out = Command::new("forgejo")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", work)
            .current_dir(work)
            .args(args)
            .output()?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }

    #[test]
    fn storage_and_secret_files_match_the_installed_forgejo() -> anyhow::Result<()> {
        let temp = hgl_ai_kit::testing::hub_process::OwnedDir::new("forge-storage")?;
        let work = temp.path().canonicalize()?;
        match forgejo(&work, &["--version"]) {
            Ok((true, version)) if version.contains("forgejo version 15.") => {}
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {
                eprintln!("Forgejo 15 unavailable, native comparison skipped");
                return Ok(());
            }
        }
        let user = Command::new("id").arg("-un").output()?;
        let file = work.join("app.ini");
        let base = format!(
            "RUN_USER = {}\nWORK_PATH = {}\n[server]\nLFS_START_SERVER = true\nLFS_JWT_SECRET = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n[database]\nDB_TYPE = sqlite3\n[security]\nINSTALL_LOCK = true\nINTERNAL_TOKEN = b\n[oauth2]\nENABLED = false\n",
            String::from_utf8(user.stdout)?.trim(),
            work.display()
        );
        let run = |settings: &str| -> anyhow::Result<(bool, String)> {
            fs::write(&file, format!("{base}{settings}\n"))?;
            let config = file.to_str().unwrap();
            Ok(forgejo(
                &work,
                &[
                    "--config",
                    config,
                    "doctor",
                    "check",
                    "--run",
                    "storages",
                    "--log-file",
                    "-",
                ],
            )?)
        };
        for (text, _) in tests::CASES {
            let text = text.replace("WORK", work.to_str().unwrap());
            let (ok, log) = run(&format!("[security]\nSECRET_KEY = a\n{text}"))?;
            let whole = fs::read_to_string(&file)?;
            let found = directories(&Ini::parse(&whole)?, work.to_str().unwrap());
            let Some(mut paths) = found
                .into_iter()
                .map(|d| d.path)
                .collect::<Option<Vec<_>>>()
            else {
                assert!(!ok || log.contains("[E]"), "{text}\n{log}");
                continue;
            };
            let mut native: Vec<_> = log
                .lines()
                .filter_map(|l| {
                    Some(PathBuf::from(
                        l.split_once("Creating new Local Storage at ")?.1,
                    ))
                })
                .collect();
            paths.sort();
            native.sort();
            assert_eq!(paths, native, "{text}\n{log}");
        }
        for (text, refused) in tests::OFF {
            let (ok, log) = run(&format!("[security]\nSECRET_KEY = a\n{text}"))?;
            let failed = !ok || log.contains("[E]");
            assert_eq!(failed, refused.is_some(), "{text}\n{log}");
        }
        // The escape is part of the file name.
        fs::write(work.join("one two"), "secret")?;
        let uri = format!("file:{}/one%20two", work.display());
        let settings = format!("[security]\nSECRET_KEY_URI = {uri}");
        assert!(!run(&settings)?.0);
        let whole = fs::read_to_string(&file)?;
        let ini = Ini::parse(&whole)?;
        fs::write(
            ini.secret_file("security", "SECRET_KEY").unwrap()?,
            "secret",
        )?;
        let (ok, log) = run(&settings)?;
        assert!(ok, "{log}");
        Ok(())
    }
}
