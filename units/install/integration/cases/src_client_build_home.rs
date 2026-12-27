#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::mac::home::*;
    use super::*;
    use crate::sys::RealSystem;
    use hgl_ai_kit::Level;

    /// A forge that answers `ls-remote` for this header alone.
    fn forge(login: String) -> Result<String> {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let site = format!("http://{}", listener.local_addr()?);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let head: Vec<_> = lines
                    .map_while(|line| line.ok().filter(|line| !line.is_empty()))
                    .collect();
                let there = head
                    .first()
                    .is_some_and(|l| l.starts_with("GET /demo.git/"));
                let body = if there && head.contains(&login) {
                    let one = format!("{} HEAD\0agent=x\n", "1".repeat(40));
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: \
                         application/x-git-upload-pack-advertisement\r\nConnection: close\r\n\r\n\
                         001e# service=git-upload-pack\n0000{:04x}{one}0000",
                        one.len() + 4
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                        .into()
                };
                // Git may have gone already.
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Ok(site)
    }

    /// hgl-ai#4586: the builder's Git has an empty home, so only the configuration counts.
    #[test]
    fn only_a_login_that_the_builders_git_has_reads_the_forge() -> Result<()> {
        use base64::Engine;
        let home = Home::new(BUILD_DIRS)?;
        let mut host = home.open()?;
        let login = base64::engine::general_purpose::STANDARD.encode("me:secret");
        let login = format!("Authorization: Basic {login}");
        let site = forge(login.clone())?;
        let url = format!("{site}/{{repo}}.git");
        let tree = toml::Table::from_iter([("clone_url".to_owned(), url.into())]);
        host.tables.insert("tree".into(), tree.into());
        let level = |repository: &str| {
            let given = BuildHome {
                repository: Some(repository.into()),
                ..BuildHome::default()
            };
            let row = reads(&RealSystem, &host, &given);
            assert!(!home.path.join("cache/.forge-read").exists());
            assert!(!row.line().contains("secret"), "{row:?}");
            row.level
        };
        assert_eq!(level("demo"), Level::Fail);

        let netrc = "machine 127.0.0.1 login me password secret\n";
        put(&home.path.join(".netrc"), netrc, 0o600)?;
        // Git with the real home takes it, the builder's does not.
        let url = format!("{site}/demo.git");
        let own = launched(&host, "git", &host.home)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["ls-remote", &url, "HEAD"]);
        assert!(RealSystem.run(&own)?.ok());
        assert_eq!(level("demo"), Level::Fail);
        fs::remove_file(home.path.join(".netrc"))?;

        // The login of an included file counts, also by a path from the home.
        let config = "[include]\n\tpath = ~/login.git\n";
        put(&home.path.join(".gitconfig"), config, 0o600)?;
        let header = format!("[http \"{site}/\"]\n\textraHeader = \"{login}\"\n");
        put(&home.path.join("login.git"), &header, 0o600)?;
        assert_eq!(level("demo"), Level::Ok);
        assert_eq!(level("other"), Level::Fail);
        Ok(())
    }
}
