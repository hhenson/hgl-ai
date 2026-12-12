//! `hgl-ai config check FILE`: parse one configuration file with this binary's
//! schema and report what a deploy of this binary would refuse (hgl-ai#942).
//! `hgl-ai-deploy` runs it from the staged binary against every configuration
//! on the host before installing anything, so the configuration edit and the
//! binary swap never have to land at the same moment by hand.

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Print an account-local path from the active configuration.
    Path { key: PathKey },
    /// Check one configuration file: parse and validate it with this binary's
    /// schema, and report the deployment values its checks need but it lacks.
    /// Exits non-zero on any problem.
    Check {
        /// The configuration file to check.
        file: std::path::PathBuf,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PathKey {
    DataDir,
    /// Seat credential stored by the installer, independent of a process role override.
    ClientToken,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Path { key } => {
            let cfg = ctx.load_config()?;
            let path = match key {
                PathKey::DataDir => cfg.data_dir()?,
                PathKey::ClientToken => hgl_ai_config::expand(&cfg.hub.token_file)?,
            };
            println!("{}", path.display());
            Ok(EXIT_OK)
        }
        Cmd::Check { file } => check(ctx, &file),
    }
}

fn check(ctx: &Ctx, file: &std::path::Path) -> anyhow::Result<i32> {
    let mut problems: Vec<String> = Vec::new();
    match hgl_ai_config::Config::load(file) {
        Ok(cfg) => {
            for m in cfg.missing_deployment_values() {
                problems.push(format!("missing {}: {}; fix: {}", m.name, m.detail, m.fix));
            }
        }
        Err(e) => problems.push(e.to_string()),
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&problems)?);
    } else if problems.is_empty() {
        println!("ok: {}", file.display());
    } else {
        for p in &problems {
            println!("FAIL {p}");
        }
    }
    Ok(if problems.is_empty() {
        EXIT_OK
    } else {
        EXIT_FAIL
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_is_only_a_publication_target_at_load_and_config_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let ctx = Ctx {
            config_path: None,
            json: false,
        };
        let base = r#"
host = "test"
[github]
repos = ["app"]
branch_prefix = "work/"
wrapper = "app"
[github.tap]
repo = "packages"
formula = "tool"
bottle_tag = "arm64"
anchor = "here"
"#;
        std::fs::write(&path, base).unwrap();
        assert_eq!(check(&ctx, &path).unwrap(), EXIT_OK);
        for (key, text) in [
            (
                "github.repos",
                base.replace("[\"app\"]", "[\"app\", \"packages\"]"),
            ),
            (
                "github.gate.packages",
                format!("{base}[github.gate.packages]"),
            ),
            (
                "forge.repos.packages",
                format!("{base}[forge.repos.packages]"),
            ),
            (
                "forge.repositories.packages",
                format!("{base}[forge.repositories.packages]\nadopt = true"),
            ),
            (
                "release.repos.packages",
                format!("{base}[release.repos.packages]"),
            ),
            (
                "forge_install.repos",
                format!(
                    "{base}[forge_install]\nproduct='forgejo'\nlts_line='15'\nversion='15.0.1'\nurl='https://forge.example.test'\nbinary='/bin/forgejo'\nrepos=['packages']"
                ),
            ),
            (
                "release.repos.app.pins.lib",
                format!("{base}[release.repos.app.pins]\nlib='packages'"),
            ),
            ("source_repo", format!("{base}source_repo = 'app'")),
            (
                "bottle_workflow",
                format!("{base}bottle_workflow = 'bottle.yml'"),
            ),
        ] {
            std::fs::write(&path, text).unwrap();
            let error = hgl_ai_config::Config::load(&path).unwrap_err().to_string();
            assert!(error.contains(key), "expected {key} in {error}");
            assert_eq!(check(&ctx, &path).unwrap(), EXIT_FAIL, "{key}");
        }
    }

    #[test]
    fn config_check_rejects_unknown_complexity_or_risk_label_and_accepts_known_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            config_path: None,
            json: false,
        };

        let base = r##"
host = "test"
[forge]
default_profile = "local"
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "http://127.0.0.1:3000"
api_base = "http://127.0.0.1:3000/api/v1"
clone_url = "http://127.0.0.1:3000/{owner}/{repo}.git"
"##;

        let valid = dir.path().join("valid.toml");
        std::fs::write(
            &valid,
            format!(
                "{base}\n[forge.labels.\"complexity:simple\"]\ncolor = \"#c2e0c6\"\n[forge.labels.\"risk:ordinary\"]\ncolor = \"#eb6420\"\n"
            ),
        )
        .unwrap();
        assert_eq!(check(&ctx, &valid).unwrap(), EXIT_OK);

        for bad in ["complexity:huge", "risk:low-risk", "complexity:any"] {
            let path = dir.path().join(format!("{}.toml", bad.replace(':', "_")));
            std::fs::write(
                &path,
                format!("{base}\n[forge.labels.\"{bad}\"]\ncolor = \"#c2e0c6\"\n"),
            )
            .unwrap();
            assert_eq!(
                check(&ctx, &path).unwrap(),
                EXIT_FAIL,
                "expected `config check` to reject {bad:?}"
            );
        }
    }
}
