//! What a token may do, as the forge recorded it when the token was issued, bound to the token.
//!
//! A consuming host cannot read the forge's token table and no request shows every scope without
//! risking a change. So the hub, which issues each token with an exact scope list and reads that
//! list back from the forge's own table, writes an attestation beside the token: the token's
//! SHA-256, its user and role, and the scopes the forge recorded. `credential install` refuses a
//! token with no attestation that names that token, that user and that role, and whose scopes
//! reach beyond the row; `doctor` on the holder asks for the same. The attestation holds no
//! secret. It is evidence of the issuance: the hub's `doctor` reads the table again for every
//! token, so a scope added later is found there.

use hgl_ai_config::ForgeRole;
use sha2::{Digest as _, Sha256};

use super::scopes::{Recorded, excess};

const HEADER: &str = "hgl-ai forge token attestation v1";

/// The attestation file that belongs beside a token file.
pub fn beside(token_file: &std::path::Path) -> std::path::PathBuf {
    let mut name = token_file.as_os_str().to_os_string();
    name.push(".attest");
    std::path::PathBuf::from(name)
}

/// The token's SHA-256, lower-case hex.
pub fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

/// The attestation of `token`, issued to `user` as `role`, with the scopes the forge recorded.
pub fn render(token: &str, user: &str, role: ForgeRole, scopes: &[String]) -> String {
    format!(
        "{HEADER}\nsha256={}\nuser={user}\nrole={role}\nscopes={}\n",
        digest(token),
        scopes.join(",")
    )
}

/// The scopes the attestation records for exactly this token, user and role, or what is wrong.
pub fn verify(text: &str, token: &str, user: &str, role: ForgeRole) -> Result<Vec<String>, String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some(HEADER) {
        return Err("the attestation is not one this install made".into());
    }
    let get = |key: &str| -> Option<String> {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .map(|v| v.trim().to_string())
    };
    if get("sha256").as_deref() != Some(digest(token).as_str()) {
        return Err("the attestation is for another token".into());
    }
    if get("user").as_deref() != Some(user) {
        return Err(format!("the attestation is not for {user}"));
    }
    if get("role").as_deref() != Some(role.as_str()) {
        return Err(format!("the attestation is not for the {role} role"));
    }
    let scopes: Vec<String> = get("scopes")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let extra = excess(
        role,
        &Recorded {
            user: user.to_string(),
            name: String::new(),
            scopes: scopes.clone(),
        },
    );
    if extra.is_empty() {
        Ok(scopes)
    } else {
        Err(format!(
            "the forge recorded {} beyond the {role} row",
            extra.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_attestation_binds_the_token_the_user_and_the_role() {
        let a = render(
            "tok",
            "bridge-a",
            ForgeRole::Bridge,
            &scopes(&["read:user", "write:repository", "write:issue"]),
        );
        assert!(
            !a.contains("tok\n") && !a.contains("=tok"),
            "no token in it: {a}"
        );
        assert_eq!(
            verify(&a, "tok\n", "bridge-a", ForgeRole::Bridge)
                .unwrap()
                .len(),
            3
        );
        assert!(
            verify(&a, "other", "bridge-a", ForgeRole::Bridge)
                .unwrap_err()
                .contains("another token")
        );
        assert!(
            verify(&a, "tok", "lander", ForgeRole::Bridge)
                .unwrap_err()
                .contains("not for lander")
        );
        assert!(
            verify(&a, "tok", "bridge-a", ForgeRole::Builder)
                .unwrap_err()
                .contains("role")
        );
        assert!(verify("junk", "tok", "bridge-a", ForgeRole::Bridge).is_err());
    }

    #[test]
    fn scopes_beyond_the_row_or_none_at_all_do_not_attest() {
        let over = render(
            "t",
            "b",
            ForgeRole::Builder,
            &scopes(&["read:repository", "write:misc"]),
        );
        assert!(
            verify(&over, "t", "b", ForgeRole::Builder)
                .unwrap_err()
                .contains("write:misc")
        );
        let none = render("t", "b", ForgeRole::Builder, &[]);
        assert!(
            verify(&none, "t", "b", ForgeRole::Builder).is_err(),
            "an empty list is the forge's oldest `all`"
        );
    }
}
