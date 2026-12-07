//! Whether a token is the user's own and holds its row's rights and no others. Used by
//! `doctor` on a token already in place and by the credential install before it places one.

use hgl_ai_config::{ForgeInstall, ForgeRole};

use super::api::{Client, Req, Target};
use super::rights::{PROBES, Seen, UNPROBED, classify, compare, row};

/// A string the forge sent, bounded for a report line.
pub fn short(s: &str) -> String {
    s.chars().take(40).collect()
}

/// `Ok(detail)` when `token` belongs to `user` and has exactly `role`'s row; `Err(detail)` with
/// what is wrong otherwise. Reads, and writes the forge must refuse or reject; never the owner's
/// token.
pub async fn verify_token(
    http: &Client,
    f: &ForgeInstall,
    user: &str,
    role: ForgeRole,
    token: &str,
) -> Result<String, String> {
    let who = match http.send(Req::get("/user", token)).await {
        Ok(r) if r.ok() => r.json(),
        Ok(r) if matches!(r.status, 401 | 403) => {
            return Err(format!("the forge refuses the token ({})", r.status));
        }
        Ok(r) => return Err(format!("the forge answered {}", r.status)),
        Err(e) => return Err(e),
    };
    let login = who
        .as_ref()
        .and_then(|v| v["login"].as_str())
        .unwrap_or_default();
    if login != user {
        return Err(format!(
            "the token belongs to {:?}, not {user}",
            short(login)
        ));
    }
    let is_admin = who
        .as_ref()
        .and_then(|v| v["is_admin"].as_bool())
        .unwrap_or(false);
    if is_admin != row(role).admin {
        return Err(if is_admin {
            format!("{user} is an administrator; its row ({role}) is not")
        } else {
            format!("{user} is not an administrator; its row ({role}) is")
        });
    }
    let Some(repo) = f.repos.first() else {
        return Err("no repository to probe".into());
    };
    let mut seen = Vec::new();
    for p in PROBES {
        let req = Req {
            method: p.method,
            target: Target::Api(p.path_for(f.owner(), repo)),
            token: Some(token.to_string()),
            body: p.body.map(str::to_string),
        };
        let s = match http.send(req).await {
            Ok(r) => classify(p, r.status),
            Err(_) => Seen::Unclear,
        };
        seen.push((*p, s));
    }
    let drift = compare(role, &seen);
    if drift.is_clean() {
        return Ok(format!(
            "{role}: {} and no more (not probed: {})",
            row(role).scopes.join(", "),
            UNPROBED.join(", ")
        ));
    }
    let mut parts = Vec::new();
    if !drift.extra.is_empty() {
        parts.push(format!(
            "rights outside its row ({role}): {}",
            drift.extra.join("; ")
        ));
    }
    if !drift.missing.is_empty() {
        parts.push(format!(
            "lacks rights of its row: {}",
            drift.missing.join("; ")
        ));
    }
    if !drift.unclear.is_empty() {
        parts.push(format!("no clear answer to {}", drift.unclear.join("; ")));
    }
    Err(parts.join("; "))
}
