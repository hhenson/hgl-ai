//! `hgl-ai config check FILE`: parse one configuration file with this binary's
//! schema and report what a deploy of this binary would refuse (hgl-ai#942).
//! `hgl-ai-deploy` runs it from the staged binary against every configuration
//! on the host before installing anything, so the configuration edit and the
//! binary swap never have to land at the same moment by hand.

use super::{Ctx, EXIT_FAIL, EXIT_OK};
use hgl_ai_proto::capacity;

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
    /// Warn about missing review routes and open-PR limits that differ from the coordinator's fresh snapshot.
    /// Only validation errors affect the exit status.
    Check {
        /// The configuration file to check.
        file: std::path::PathBuf,
        /// Compare caps offline against this coordinator configuration instead.
        #[arg(long)]
        coordinator: Option<std::path::PathBuf>,
        /// Check this account before installing a controller or host-restart credential.
        #[arg(long)]
        credential_role: Option<hgl_ai_bus::privilege::Privilege>,
        /// Seat binding of the proposed controller credential. Omit for the operator.
        #[arg(long, requires = "credential_role")]
        seat: Option<hgl_ai_proto::Seat>,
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
        Cmd::Check {
            file,
            coordinator,
            credential_role,
            seat,
        } => {
            let coordinator = coordinator
                .as_deref()
                .map(hgl_ai_config::Config::load)
                .transpose()?;
            let Some(cfg) = check(ctx, &file, credential_role.map(|r| (r, seat)))? else {
                return Ok(EXIT_FAIL);
            };
            if cfg.github.implementor_pool.free_when != hgl_ai_config::FreeWhen::Closed {
                eprintln!(
                    "WARN [github.implementor_pool] early release ignored under ROLE-26. Use free_when = \"closed\"."
                );
            }
            if cfg.fleet.prefer.iter().any(|p| {
                p.outside_cap
                    || p.note
                        .as_deref()
                        .is_some_and(|n| n.trim().eq_ignore_ascii_case("outside the cap"))
            }) {
                eprintln!("WARN [[fleet.prefer]] outside-cap exemptions ignored under ROLE-26.");
            }
            for repo in hgl_ai_config::fleet::missing_review_routes(&cfg) {
                eprintln!(
                    "WARN [github.review_pools.{repo}] no review pool or named hand route. Configure reviewer seats or manual = true."
                );
            }
            if credential_role.is_some() {
                return Ok(EXIT_OK);
            }
            check_caps(ctx, &cfg, coordinator.as_ref()).await;
            Ok(EXIT_OK)
        }
    }
}

async fn check_caps(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    coordinator: Option<&hgl_ai_config::Config>,
) {
    let warn = |repo: &str, cap| {
        if let Some(why) = capacity::cap_mismatch(repo, cfg.fleet.open_prs.get(repo).copied(), cap)
        {
            eprintln!("WARN [fleet.open_prs] {why}");
        }
    };
    if let Some(other) = coordinator {
        let repos: std::collections::BTreeSet<_> = cfg
            .fleet
            .open_prs
            .keys()
            .chain(other.fleet.open_prs.keys())
            .collect();
        for repo in repos {
            warn(repo, other.fleet.open_prs.get(repo).copied());
            if other.fleet.open_prs.contains_key(repo) && !other.github.repos.contains(repo) {
                eprintln!("WARN [fleet.open_prs] {repo} is missing from coordinator github.repos");
            }
        }
        return;
    }

    // A staged file must never choose where the active credentials are sent.
    // Deploy checks can run offline, before a hub or its first round exists.
    if (!cfg.fleet.open_prs.is_empty() || !cfg.github.repos.is_empty())
        && let Ok(active) = ctx.load_config()
        && active.hub.url == cfg.hub.url
        && let Ok(bus) = hgl_ai_bus::Bus::connect(&active).await
        && let Ok(Some(entry)) = bus.state_get(capacity::KEY).await
        && let Some(snapshot) =
            capacity::Snapshot::read(&entry.value, chrono::Utc::now().timestamp())
    {
        for repo in cfg.fleet.open_prs.keys() {
            if !snapshot.repos.contains_key(repo) {
                eprintln!("WARN [fleet.open_prs] {}", capacity::missing_row(repo));
            }
        }
        for (repo, row) in snapshot.repos {
            if cfg.fleet.open_prs.contains_key(&repo) || cfg.github.repos.contains(&repo) {
                warn(&repo, row.cap);
            }
        }
    }
}

fn check(
    ctx: &Ctx,
    file: &std::path::Path,
    credential_role: Option<(hgl_ai_bus::privilege::Privilege, Option<hgl_ai_proto::Seat>)>,
) -> anyhow::Result<Option<hgl_ai_config::Config>> {
    let mut problems: Vec<String> = Vec::new();
    let config = hgl_ai_config::Config::load(file);
    match &config {
        Ok(cfg) => {
            if let Some((role, seat)) = credential_role
                && let Err(e) = hgl_ai_bus::privilege::check_proposed(cfg, role, seat.as_ref())
            {
                problems.push(e.to_string());
            }
            for m in cfg.missing_deployment_values() {
                problems.push(format!("missing {}: {}; fix: {}", m.name, m.detail, m.fix));
            }
            problems.extend(snapshot_reach(cfg));
            // A seat bound to a login nobody signed in fails every turn (hgl-ai#2433).
            problems.extend(
                hgl_ai_config::login::used(cfg)
                    .into_iter()
                    .filter_map(|name| hgl_ai_usage::auth::login_refusal(cfg, name)),
            );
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
    Ok(config.ok().filter(|_| problems.is_empty()))
}

/// hgl-ai#1926: `[builder] worktree = true` with a separate builder user needs that user
/// to reach the snapshot directory; a seat home it cannot search refuses the configuration.
fn snapshot_reach(cfg: &hgl_ai_config::Config) -> Option<String> {
    let user = cfg
        .builder
        .user
        .as_deref()
        .filter(|_| cfg.builder.worktree)?;
    let fix = "fix: set [builder] snapshot_dir in the seat and builder configurations to a \
               directory outside the seat home that the builder user can search and write";
    let dir = match cfg.snapshot_dir() {
        Ok(dir) => dir,
        Err(e) => return Some(format!("builder snapshot dir: {e}")),
    };
    let id = |arg: &str| {
        std::process::Command::new("id")
            .args([arg, user])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let uid = id("-u").and_then(|o| o.trim().parse().ok());
    let gids = id("-G").map(|o| {
        o.split_whitespace()
            .filter_map(|g| g.parse().ok())
            .collect()
    });
    let (Some(uid), Some(gids)) = (uid, gids) else {
        return Some(format!(
            "builder snapshot dir: cannot resolve builder user {user} to check it reaches {}; {fix}",
            dir.display()
        ));
    };
    let who = hgl_ai_config::builder::Account { uid, gids };
    hgl_ai_config::builder::snapshot_dir_unreachable(&dir, &who, hgl_ai_config::builder::Entry::of)
        .map(|why| format!("builder snapshot dir: builder {user}: {why}; {fix}"))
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
        assert!(check(&ctx, &path, None).unwrap().is_some());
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
            assert!(check(&ctx, &path, None).unwrap().is_none(), "{key}");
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
        assert!(check(&ctx, &valid, None).unwrap().is_some());

        for bad in ["complexity:huge", "risk:low-risk", "complexity:any"] {
            let path = dir.path().join(format!("{}.toml", bad.replace(':', "_")));
            std::fs::write(
                &path,
                format!("{base}\n[forge.labels.\"{bad}\"]\ncolor = \"#c2e0c6\"\n"),
            )
            .unwrap();
            assert!(
                check(&ctx, &path, None).unwrap().is_none(),
                "expected `config check` to reject {bad:?}"
            );
        }
    }
}
