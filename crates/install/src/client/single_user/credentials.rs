use super::{
    PATH,
    files::{child_dir, directory, private_file, read_at},
};
use crate::{Cmd, Result, System, other};
use hgl_ai_config::Config;
use hgl_ai_proto::Runtime;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

fn secret_line(path: &Path) -> Result<Vec<u8>> {
    let data = private_file(path, 16384)?;
    let line = std::str::from_utf8(&data)
        .ok()
        .map(str::trim_end)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| other("expected a single credential value"))?;
    Ok(line.as_bytes().to_vec())
}

pub(crate) fn hub_key(path: &Path, role: &str) -> Result<(Vec<u8>, hgl_ai_bus::Credential)> {
    let bytes = private_file(path, 16384)?;
    let cred = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|s| hgl_ai_bus::parse_credential(s).ok().flatten());
    if !matches!(&cred, Some(hgl_ai_bus::Credential::Nkey { role: Some(r), seed, .. }) if r == role && nkeys::KeyPair::from_seed(seed).is_ok())
    {
        return Err(other(format!("expected a {role}-role hub NKey")));
    }
    Ok((bytes, cred.expect("validated hub NKey")))
}

/// The files preflighted here are the only login sources the launcher may use.
pub(crate) fn check_credentials(sys: &dyn System, cfg: &Config, root: &Path) -> Result<()> {
    directory(root, false)?;
    let home = root.join("cli-home");
    let cli_home = directory(&home, false)?;
    let runtimes = cfg
        .seats
        .iter()
        .flat_map(|s| s.runtimes())
        .chain(
            cfg.screen
                .iter()
                .flat_map(|s| s.bindings.iter().map(|b| b.runtime)),
        )
        .collect::<BTreeSet<_>>();
    for rt in runtimes {
        match rt {
            Runtime::Codex => {
                let dir = child_dir(
                    &cli_home,
                    &hgl_ai_config::account_paths::runtime(rt).home,
                    false,
                )?;
                let bytes = read_at(&dir, "auth.json", 256 * 1024)?;
                let v: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|_| other("invalid Codex file login"))?;
                if ![
                    &v["OPENAI_API_KEY"],
                    &v["tokens"]["access_token"],
                    &v["tokens"]["refresh_token"],
                ]
                .iter()
                .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                {
                    return Err(other("missing Codex file login"));
                }
                let bytes = read_at(&dir, "config.toml", 256 * 1024)?;
                let conf = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|s| toml::from_str::<toml::Table>(s).ok());
                if conf
                    .as_ref()
                    .and_then(|c| c.get("cli_auth_credentials_store"))
                    .and_then(|v| v.as_str())
                    != Some("file")
                {
                    return Err(other(
                        "set cli_auth_credentials_store to file in the stack Codex configuration",
                    ));
                }
            }
            Runtime::Kimi => {
                let managed = cfg
                    .usage
                    .kimi
                    .as_ref()
                    .map(|k| k.managed.as_str())
                    .ok_or_else(|| {
                        other("set [usage.kimi] managed for the Kimi CLI profile (examples/hgl-host.toml)")
                    })?;
                let dir = child_dir(
                    &cli_home,
                    &hgl_ai_config::account_paths::runtime(rt).home,
                    false,
                )?;
                let config = read_at(&dir, "config.toml", 256 * 1024)?;
                let credentials = child_dir(&dir, "credentials", false)?;
                if !hgl_ai_usage::auth::kimi_file_login(
                    &config,
                    |name| read_at(&credentials, name, 256 * 1024).ok(),
                    managed,
                ) {
                    return Err(other("missing Kimi file login"));
                }
            }
            Runtime::Claude => {
                secret_line(&root.join("claude.oauth"))?;
            }
            Runtime::Agy => {
                secret_line(&root.join("gemini.key"))?;
            }
        }
    }
    let mut token = secret_line(&root.join("github.token"))?;
    token.push(b'\n');
    // env -i also drops GH_HOST, alternate tokens, keychain helpers and the
    // owner's SSH agent. The token is stdin, never argv, a plist, or a log.
    let probe_home = root.join("probe-home");
    directory(&probe_home, false)?;
    let cmd = Cmd::new("/usr/bin/env").args([
        "-i",
        &format!("HOME={}", probe_home.display()),
        &format!("PATH={PATH}"),
        "GH_PROMPT_DISABLED=1",
        "/bin/sh",
        "-ec",
        "IFS= read -r GH_TOKEN; export GH_TOKEN; exec gh api --hostname github.com user --jq .login",
    ]).bounded_output(1024)
        .cwd(&probe_home).secret(token).timeout(Duration::from_secs(20));
    let expected = &cfg
        .single_user
        .as_ref()
        .ok_or_else(|| other("missing single-user policy"))?
        .fleet_bot;
    if !sys.query(&cmd).is_ok_and(|o| {
        o.ok() && o.stdout.len() < 1024 && o.stdout.trim().eq_ignore_ascii_case(expected)
    }) {
        return Err(other(
            "GitHub did not authenticate the configured fleet bot",
        ));
    }
    Ok(())
}
