//! The parts of `install release FILE` that need no root (hgl-ai#4347). The unit release has
//! a login of its own, under which no agent runs, as the console has: there are the key of
//! the GitHub App, the token of its forge user and its key of the hub.
use crate::{
    access, client,
    console::{self, HOST_FILE},
    files,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Check;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, path::PathBuf};

pub const NAME: &str = "release";

/// What the release list asks of the forge.
#[derive(Debug, PartialEq)]
pub struct List {
    /// What a release tag begins with before its version, by released repository.
    pub tags: BTreeMap<String, String>,
    /// The repositories that change on GitHub first: the forge's `main` follows.
    pub mains: Vec<String>,
    /// Those that are only read.
    pub reads: Vec<String>,
}

/// The reviewed release list, by its contract, for the repositories of `owner`.
pub fn list(text: &str, owner: &str) -> Result<List> {
    let value: toml::Table =
        toml::from_str(text).map_err(|e| anyhow::anyhow!("the release list: {}", e.message()))?;
    let value = serde_json::to_value(value)?;
    ensure!(
        crate::reader::accepts("file.release.release.v1", &value),
        "the release list does not hold its contract, file.release.release.v1"
    );
    let rows = |key: &str| value[key].as_array().into_iter().flatten();
    let mut out = List {
        tags: BTreeMap::new(),
        mains: vec![],
        reads: vec![],
    };
    let mut seen = vec![];
    let mut named = |row: &serde_json::Value| -> Result<String> {
        let name = row["repo"].as_str();
        let name = name.context("a release of the list names no repository (repo)")?;
        let repo = format!("{owner}/{name}");
        ensure!(
            crate::receiver::valid_repository(&repo),
            "invalid name {repo:?} in the release list"
        );
        let lower = repo.to_lowercase();
        ensure!(
            !seen.contains(&lower),
            "the release list names {repo} twice"
        );
        seen.push(lower);
        Ok(repo)
    };
    for row in rows("release") {
        let repo = named(row)?;
        let tag = row["version"]["tag"].as_str().unwrap_or_default();
        let prefix = tag.split_once("{version}").map(|(before, _)| before);
        let prefix = prefix.with_context(|| {
            format!("the tag {tag:?} of {repo} in the release list has no {{version}}")
        })?;
        out.tags.insert(repo, prefix.into());
    }
    for row in rows("sync") {
        let repo = named(row)?;
        if row["from"] == "github" {
            out.mains.push(repo);
        } else {
            out.reads.push(repo);
        }
    }
    ensure!(!out.tags.is_empty(), "the release list releases nothing");
    Ok(out)
}

/// For the login of the unit. It holds places alone, and no secret.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    /// The hub.
    pub url: String,
    /// The installed release list.
    pub list: PathBuf,
    pub github: GitHub,
    pub forge: Forge,
    /// The owner's further settings of the unit.
    pub settings: toml::Table,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitHub {
    pub app_id: u64,
    /// The App's private key, which the owner puts there.
    pub key_file: PathBuf,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Forge {
    pub api_base: String,
    pub owner: String,
    pub user: String,
    pub main: String,
    pub token_file: PathBuf,
}

fn settings(home: &Path, given: &Files) -> Result<toml::Table> {
    let mut table = given.settings.clone();
    let mut hub = toml::Table::new();
    hub.insert("url".into(), given.url.clone().into());
    let key = home.join(console::key_file(NAME));
    hub.insert(
        "credential".into(),
        key.to_str().context("a path is not UTF-8")?.into(),
    );
    for (key, value) in [
        ("hub", hub.into()),
        ("list", toml::Value::try_from(&given.list)?),
        ("github", toml::Value::try_from(&given.github)?),
        ("forge", toml::Value::try_from(&given.forge)?),
    ] {
        ensure!(
            table.insert(key.into(), value).is_none(),
            "settings may not name {key}: this command works it out"
        );
    }
    Ok(toml::Table::from_iter([(NAME.to_owned(), table.into())]))
}

/// Whether the login has all that the owner puts there. For the check before any change. No
/// message says what the key file holds.
pub fn check(home: &Path, given: &Files) -> Result<()> {
    settings(home, given)?;
    let path = &given.github.key_file;
    let text = client::secret(home, path).map_err(|e| {
        anyhow::anyhow!(
            "github.key_file {}: {e:#}. It is the private key of the release App, a plain file \
             of this login alone with mode 0600, which the owner puts there",
            path.display()
        )
    })?;
    let text = text.trim();
    let whole = ["RSA PRIVATE KEY", "PRIVATE KEY"].iter().any(|kind| {
        let (head, foot) = (
            format!("-----BEGIN {kind}-----"),
            format!("-----END {kind}-----"),
        );
        text.starts_with(&head) && text.ends_with(&foot) && text.len() > head.len() + foot.len() + 2
    });
    ensure!(
        whole,
        "github.key_file {} holds no private key in the form that GitHub gives (PEM)",
        path.display()
    );
    report!("the key of the App {} is there", given.github.app_id);
    Ok(())
}

/// Write the settings, and reach the hub with the unit's key from its login.
pub async fn files(home: &Path, given: &Files) -> Result<()> {
    let table = settings(home, given)?;
    let token = client::secret(home, &given.forge.token_file)?;
    access::token(&token).map_err(|_| anyhow::anyhow!("the forge's token file holds no token"))?;
    files::directory(home, false)?;
    console::write(home, HOST_FILE, &toml::to_string(&table)?)?;
    console::reaches(home, NAME, &given.url).await
}

/// Whether the command that stage put into the hub's login, `staged`, is the program that the
/// service starts. Another build is no failure: contracts only grow, so an older one still reads.
/// `apart` are this home's services with a login of their own: the host's service can belong to
/// another home, and then says nothing of the command here.
pub fn command(sys: &dyn System, apart: &[&str], staged: &Path) -> Check {
    let name = "release command";
    if !apart.contains(&NAME) {
        return Check::ok(name, "staged, and this home has no release service");
    }
    let service = console::service(NAME);
    let unknown = |why: String| {
        Check::warn(
            name,
            format!("not compared with the program of {service}: {why}"),
            format!("systemctl status {service}"),
        )
    };
    let show = Cmd::new("/usr/bin/systemctl")
        .args(["show", "-p", "ExecStart"])
        .arg(&service)
        .bounded_output(1 << 16);
    let shown = sys.run(&show).ok().filter(|o| o.ok() && !o.stdout_invalid);
    let Some(shown) = shown else {
        return unknown("the host's manager did not answer".into());
    };
    let program = shown.stdout.split_once("path=");
    let Some(program) = program.and_then(|(_, rest)| rest.split(" ;").next()) else {
        return Check::ok(name, format!("staged, and this host has no {service}"));
    };
    let (own, theirs) = match (client::installed_program(staged), std::fs::read(program)) {
        (Ok(own), Ok(theirs)) => (own, theirs),
        (Err(e), _) => return unknown(format!("{}: {e:#}", staged.display())),
        (_, Err(e)) => return unknown(format!("{program}: {e}")),
    };
    if own == theirs {
        return Check::ok(name, format!("the program that {service} starts"));
    }
    Check::warn(
        name,
        format!("another build than {program}, which {service} starts"),
        "install stage again, with [program.release] of the build that install release FILE had \
         and replace = true",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::PermissionsExt;

    const LIST: &str = include_str!(
        "../../../contracts/release/file.release.release.v1.examples/ok/every-repository.json"
    );

    fn text(change: impl Fn(&mut serde_json::Value)) -> String {
        let mut value = serde_json::from_str(LIST).unwrap();
        change(&mut value);
        toml::to_string(&value).unwrap()
    }

    #[test]
    fn the_list_says_which_tags_which_main_and_what_is_only_read() {
        let all = list(&text(|_| ()), "o").unwrap();
        assert!(all.tags.contains_key("o/hgraph") && all.tags.contains_key("o/hgl-compiler"));
        assert!(all.tags.values().all(String::is_empty));
        assert_eq!(all.mains, ["o/homebrew-hgraph"]);
        assert!(all.reads.iter().all(|r| !all.tags.contains_key(r)));
        let tagged = list(
            &text(|v| v["release"][0]["version"]["tag"] = "rel-{version}".into()),
            "o",
        );
        assert!(tagged.unwrap().tags.values().any(|p| p == "rel-"));
    }

    #[test]
    fn a_list_that_leaves_a_right_open_is_refused() {
        for (change, why) in [
            (
                (|v| v["release"][0]["version"]["tag"] = "latest".into())
                    as fn(&mut serde_json::Value),
                "no {version}",
            ),
            (
                |v| {
                    let one = v["release"][0]["repo"].clone();
                    v["sync"][0]["repo"] = one;
                },
                "twice",
            ),
            (
                |v| {
                    v["release"][0].as_object_mut().unwrap().remove("repo");
                },
                "names no repository",
            ),
            (|v| v["release"] = serde_json::json!([]), "releases nothing"),
            (|v| v["sync"][0]["from"] = "gitlab".into(), "its contract"),
        ] {
            let said = list(&text(change), "o").unwrap_err().to_string();
            assert!(said.contains(why), "{why}: {said}");
        }
    }

    pub fn given(home: &Path) -> Files {
        Files {
            url: "nats://192.0.2.1:4222".into(),
            list: "/l/list.toml".into(),
            github: GitHub {
                app_id: 7,
                key_file: home.join("app.pem"),
            },
            forge: Forge {
                api_base: "http://f/api/v1".into(),
                owner: "o".into(),
                user: "v3-release".into(),
                main: "main".into(),
                token_file: home.join("forge.token"),
            },
            settings: toml::from_str("tick = 'github-sync'").unwrap(),
        }
    }

    #[test]
    fn the_places_of_the_keys_are_not_the_owners_to_name_twice() {
        let home = Path::new("/var/lib/r");
        let table = settings(home, &given(home)).unwrap();
        let of = &table["release"];
        assert_eq!(of["tick"].as_str(), Some("github-sync"));
        assert_eq!(
            of["hub"]["credential"].as_str(),
            Some("/var/lib/r/release.cred")
        );
        assert_eq!(of["github"]["app_id"].as_integer(), Some(7));
        assert_eq!(
            of["forge"]["token_file"].as_str(),
            Some("/var/lib/r/forge.token")
        );
        for key in ["hub", "list", "github", "forge"] {
            let mut bad = given(home);
            bad.settings.insert(key.into(), "x".into());
            let said = settings(home, &bad).unwrap_err().to_string();
            assert!(said.contains(key), "{said}");
        }
    }

    #[test]
    fn doctor_compares_the_staged_command_with_the_services_program() {
        use hgl_ai_kit::Level;
        /// What the host's manager says, if it answers.
        struct Manager(Option<String>);
        impl System for Manager {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                assert_eq!(
                    cmd.line(),
                    "/usr/bin/systemctl show -p ExecStart hgl-v3-release.service"
                );
                Ok(match &self.0 {
                    Some(said) => Output::success(said.clone()),
                    None => Output::failure(1, ""),
                })
            }
        }
        let dir = OwnedDir::new("release-command").unwrap();
        let put = |name: &str, text: &str, mode: u32| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let staged = put("staged", "build 1", 0o700);
        let starts = |program: &Path| {
            let program = program.display();
            Some(format!(
                "ExecStart={{ path={program} ; argv[]={program} ; ignore_errors=no ; pid=7 }}\n"
            ))
        };
        let row = |said: Option<String>| command(&Manager(said), &[NAME], &staged);
        // Of a home without a release the host's manager is not asked.
        struct Nobody;
        impl System for Nobody {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                panic!("{}", cmd.line())
            }
        }
        let alone = command(&Nobody, &["console"], &staged);
        assert_eq!(alone.level, Level::Ok);
        assert!(
            alone.detail.contains("this home has no"),
            "{}",
            alone.line()
        );

        let same = row(starts(&put("release-1", "build 1", 0o755)));
        assert_eq!(same.level, Level::Ok, "{}", same.line());
        let other = row(starts(&put("release-2", "build 2", 0o755))).line();
        assert!(other.starts_with("warn release command: "), "{other}");
        assert!(other.contains("release-2"), "{other}");
        assert!(other.contains("install stage again"), "{other}");
        assert!(other.contains("replace = true"), "{other}");
        // No such service: the manager answers with nothing.
        let none = row(Some(String::new()));
        assert_eq!(none.level, Level::Ok, "{}", none.line());
        assert!(none.detail.contains("no hgl-v3-release.service"));
        // What cannot be compared does not pass for the same.
        for said in [None, starts(&dir.path().join("gone"))] {
            let row = row(said);
            assert_eq!(row.level, Level::Warn, "{}", row.line());
            assert!(row.detail.contains("not compared"), "{}", row.line());
        }
    }

    #[test]
    fn the_apps_key_is_a_private_file_and_no_message_shows_it() {
        let dir = OwnedDir::new("app-key").unwrap();
        let home = dir.path();
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let given = given(home);
        let path = &given.github.key_file;
        let refused = |why: &str| {
            let said = check(home, &given).unwrap_err().to_string();
            assert!(said.contains(why) && !said.contains("SECRET"), "{said}");
        };
        refused("the owner puts there");
        let write = |text: &str, mode: u32| {
            std::fs::write(path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // No key: the test says what the form is, not that a key is good.
        let whole = |kind: &str| format!("-----BEGIN {kind}-----\nSECRET\n-----END {kind}-----\n");
        write(&whole("PRIVATE KEY"), 0o640);
        refused("mode 0600");
        for bad in [
            "SECRET",
            "-----BEGIN PRIVATE KEY-----\nSECRET",
            &whole("PUBLIC KEY"),
        ] {
            write(bad, 0o600);
            refused("no private key");
        }
        for kind in ["PRIVATE KEY", "RSA PRIVATE KEY"] {
            write(&whole(kind), 0o600);
            check(home, &given).unwrap();
        }
    }
}
