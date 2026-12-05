//! `hgl-ai doctor`: check configuration, hub, agent CLIs, skills, services and disk.

use std::future::Future;
use std::pin::Pin;

use hgl_ai_config::Config;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::forge::{self, Forge};
use hgl_ai_install::{BusHub, doctor};

use super::server::real_system;
use super::{Ctx, EXIT_FAIL, EXIT_OK};

pub async fn run(ctx: &Ctx, podman: bool) -> anyhow::Result<i32> {
    let sys = real_system(ctx)?;
    let checks = if podman {
        doctor::podman_checks(&sys)
    } else {
        doctor::run_with(&sys, &BusHub, Some(&PortFiles)).await
    };
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
    } else {
        for c in &checks {
            println!("{}", c.line());
        }
    }
    Ok(if doctor::any_fail(&checks) {
        EXIT_FAIL
    } else {
        EXIT_OK
    })
}

/// Recipe sources read through the forge port (#839): each repository on the forge its
/// `[forge]` profile resolves to, with the credentials the coordinator reads it with.
struct PortFiles;

impl doctor::ForgeFiles for PortFiles {
    fn main_file<'a>(
        &'a self,
        cfg: &'a Config,
        repo: &'a str,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, String>> + Send + 'a>> {
        Box::pin(async move {
            let settings = hgl_ai_gh::Settings::from_config(cfg)
                .map_err(|_| "invalid forge settings".to_string())?;
            let gh = super::gh::configured_gh(cfg, GhLaunch::Unattended)
                .map_err(|_| "no forge client".to_string())?;
            let forge = forge::for_repo(&gh, &settings, repo)
                .map_err(|_| "no forge for the repository".to_string())?;
            main_file(&forge, repo, path).await
        })
    }
}

/// `path` on `main` of `repo`. The provider's error text stays out of doctor's output.
async fn main_file(forge: &impl Forge, repo: &str, path: &str) -> Result<Option<Vec<u8>>, String> {
    forge
        .file_at(repo, path, "main")
        .await
        .map(|file| file.map(|f| f.content))
        .map_err(|_| "cannot read the file".to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hgl_ai_gh::forge::forgejo::ForgejoForge;
    use hgl_ai_gh::forge::http::{Boxed, Reply, Request, Transport};
    use hgl_ai_gh::forge::{Adapter, RoleCredential};

    use super::*;

    /// Replies from a function; records each URL.
    struct Scripted {
        seen: Mutex<Vec<String>>,
        reply: fn(&str) -> Reply,
    }

    impl Transport for Scripted {
        fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_gh::Result<Reply>> {
            self.seen.lock().unwrap().push(request.url.to_string());
            let reply = (self.reply)(request.url);
            Box::pin(async move { Ok(reply) })
        }
    }

    const CONFIG: &str = r#"
host = "test"
[github]
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
[forge]
default_profile = "mirror"
[forge.profiles.mirror]
provider = "forgejo"
owner = "mirror-owner"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "https://forge.example.test/forge/{owner}/{repo}.git"
"#;

    /// The Forgejo provider for `alpha` over `reply`, with a read token in `dir`.
    fn forge_of(
        dir: &std::path::Path,
        reply: fn(&str) -> Reply,
    ) -> (Arc<Scripted>, Adapter<'static>) {
        use std::os::unix::fs::PermissionsExt as _;
        let token = dir.join("forge.token");
        std::fs::write(&token, "fixturetoken\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg: Config = toml::from_str(CONFIG).unwrap();
        cfg.validate().unwrap();
        let transport = Arc::new(Scripted {
            seen: Mutex::new(Vec::new()),
            reply,
        });
        let forge = ForgejoForge::with_transport(
            transport.clone(),
            forge::ResolvedRepo::from_config(cfg.resolve_forge_repo("alpha").unwrap()),
            RoleCredential {
                token_file: Some(token),
                ..RoleCredential::default()
            },
        )
        .unwrap();
        (transport, Adapter::Forgejo(forge))
    }

    /// The owner's report on #839: doctor compared a recipe imported to the forge with
    /// GitHub's frozen main. A repository on a Forgejo profile is read from that forge's
    /// API, under its path prefix, as its configured owner.
    #[tokio::test]
    async fn a_recipe_source_is_read_from_the_forge_its_profile_names() {
        let dir = tempfile::tempdir().unwrap();
        let (transport, forge) = forge_of(dir.path(), |_| {
            Reply::new(
                200,
                r#"{"type":"file","encoding":"base64","sha":"0123456789abcdef0123456789abcdef01234567","content":"cmVwbyA9ICdhbHBoYScK"}"#,
            )
        });
        let file = main_file(&forge, "alpha", "recipes/alpha.toml").await;
        assert_eq!(file, Ok(Some(b"repo = 'alpha'\n".to_vec())));
        assert_eq!(
            *transport.seen.lock().unwrap(),
            [
                "https://forge.example.test/forge/api/v1/repos/mirror-owner/alpha/contents/recipes/alpha.toml?ref=main"
            ]
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_none_and_a_failure_shows_no_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (_, forge) = forge_of(dir.path(), |_| Reply::new(404, "{}"));
        assert_eq!(
            main_file(&forge, "alpha", "recipes/alpha.toml").await,
            Ok(None)
        );
        let (_, forge) = forge_of(dir.path(), |_| Reply::new(500, "secret-in-reply"));
        let err = main_file(&forge, "alpha", "recipes/alpha.toml")
            .await
            .unwrap_err();
        assert!(!err.contains("secret-in-reply"), "{err}");
    }
}
