//! The internal forge (docs/design.md §12, FORGE-3 and FORGE-4): the install profile, the
//! users and their tokens, branch protection and the upgrade step. `doctor`'s checks are in
//! `doctor/forge.rs`. The product, its address and every name come from `[forge]`.

use std::path::{Path, PathBuf};

use hgl_ai_config::{ForgeInstall, ForgeServer, parse_version};

use crate::sys::{Cmd, System};
use crate::{Result, io_at, other};

pub mod adopt;
pub mod api;
pub mod attest;
pub mod backup;
pub mod credential;
pub mod handoff;
pub mod install;
pub mod probe;
pub mod provision;
pub mod reconcile;
pub mod render;
pub mod rights;
pub mod scopes;
pub mod staging;
pub mod verify;

/// The forge's own command line, for the host's service account: `--config` and
/// `--work-path` first, then `args`.
pub fn product_cmd(f: &ForgeInstall, s: &ForgeServer, args: &[&str]) -> Cmd {
    Cmd::new(f.binary.clone())
        .args(["--config".to_string(), render::ini_path(s)])
        .args(["--work-path".to_string(), s.data_dir.clone()])
        .args(args.iter().map(|a| a.to_string()))
}

/// The owner's administrator token, from `[forge.server] admin_token_file`: mode 0600,
/// one line.
pub fn admin_token(sys: &dyn System, f: &ForgeInstall) -> Result<String> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge.server] on this host"))?;
    read_token(sys, &sys.env().expand(&s.admin_token_file))
}

/// A token file: mode 0600 and a single plain word.
pub fn read_token(sys: &dyn System, path: &Path) -> Result<String> {
    let mode = sys.mode(path).map_err(io_at(path))?;
    if !crate::token::mode_ok(mode) {
        return Err(other(format!(
            "{} has mode {mode:o}; `chmod 600` it",
            path.display()
        )));
    }
    let text = sys.read_to_string(path).map_err(io_at(path))?;
    let t = text.trim();
    if t.is_empty() || t.len() > 256 || !t.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(other(format!("{}: not a token", path.display())));
    }
    Ok(t.to_string())
}

/// A token as the forge's command prints it with `--raw`.
pub(crate) fn token_from_output(stdout: &str) -> Option<String> {
    let t = stdout.trim();
    (!t.is_empty() && t.len() <= 256 && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| t.to_string())
}

/// The hub-resident token file of `user`.
pub fn token_path(s: &ForgeServer, user: &str) -> PathBuf {
    PathBuf::from(render::tokens_dir(s)).join(user)
}

/// The latest `MAJOR.MINOR.PATCH` of `line` in a releases listing (a JSON array of objects
/// with `tag_name`, drafts and pre-releases ignored).
pub fn latest_of_line(listing: &str, line: &str) -> Option<(u32, u32, u32)> {
    let v: serde_json::Value = serde_json::from_str(listing).ok()?;
    v.as_array()?
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter(|r| !r["prerelease"].as_bool().unwrap_or(false))
        .filter_map(|r| parse_version(r["tag_name"].as_str()?))
        .filter(|(major, _, _)| major.to_string() == line)
        .max()
}

pub fn version_text(v: (u32, u32, u32)) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_of_a_line_ignores_other_lines_and_pre_releases() {
        let listing = r#"[
            {"tag_name":"v17.0.2"},
            {"tag_name":"v15.0.12"},
            {"tag_name":"v15.0.11"},
            {"tag_name":"v15.1.0-rc1","prerelease":true},
            {"tag_name":"v15.0.13","draft":true},
            {"tag_name":"nonsense"}
        ]"#;
        assert_eq!(latest_of_line(listing, "15"), Some((15, 0, 12)));
        assert_eq!(latest_of_line(listing, "17"), Some((17, 0, 2)));
        assert_eq!(latest_of_line(listing, "14"), None);
        assert_eq!(latest_of_line("not json", "15"), None);
        assert_eq!(version_text((15, 0, 12)), "15.0.12");
    }

    #[test]
    fn a_token_from_the_forges_output_is_one_plain_word() {
        assert_eq!(token_from_output("abc123\n"), Some("abc123".into()));
        assert_eq!(token_from_output("a b"), None);
        assert_eq!(token_from_output("Token created: abc"), None);
        assert_eq!(token_from_output(""), None);
    }
}
