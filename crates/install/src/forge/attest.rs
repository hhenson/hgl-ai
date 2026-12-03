//! What a token may do, as the forge recorded it when the token was issued, bound to the token and
//! signed by the issuer.
//!
//! A consuming host cannot read the forge's token table and no request shows every scope without
//! risking a change. So the hub, which issues each token with an exact scope list and reads that
//! list back from the forge's own table, writes an attestation beside the token: the token's
//! SHA-256, its last eight characters (the forge's own handle for the row), its user and role,
//! and the scopes the forge recorded, all under one Ed25519 signature made with the hub's issuer
//! key. A host that holds or places a token has the issuer's public key in its configuration
//! (`attestation_key`) and accepts nothing the key did not sign: editing any field, the scopes
//! included, breaks the signature. The file holds no secret. It is evidence of the issuance: the
//! hub's `doctor` reads the table again for every token, so a scope added later is found there.

use hgl_ai_config::ForgeRole;
use nkeys::KeyPair;
use sha2::{Digest as _, Sha256};

use super::scopes::{Recorded, excess};

const HEADER: &str = "hgl-ai forge token attestation v2";

/// The issuer's public key this host trusts: `attestation_key`, or on the forge's own host the
/// `attest.pub` its provision made.
pub fn issuer_public_key(
    sys: &dyn crate::sys::System,
    f: &hgl_ai_config::ForgeInstall,
) -> Result<String, String> {
    if let Some(k) = &f.attestation_key {
        return Ok(k.clone());
    }
    let s = f.server.as_ref().ok_or_else(|| {
        "set [forge_install] attestation_key to the issuer's public key (printed by `forge provision`)"
            .to_string()
    })?;
    let p = std::path::Path::new(&s.data_dir).join("attest.pub");
    sys.read_to_string(&p)
        .map(|t| t.trim().to_string())
        .map_err(|e| format!("no issuer key at {} ({})", p.display(), e.kind()))
}

/// A signing key for tests, the same for the whole process.
#[cfg(test)]
pub(crate) fn test_key() -> KeyPair {
    static SEED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KeyPair::from_seed(SEED.get_or_init(|| KeyPair::new_user().seed().unwrap())).unwrap()
}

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

/// The last eight characters of the token, which the forge keeps beside each token's row.
pub fn last_eight(token: &str) -> String {
    let t = token.trim();
    t.chars()
        .skip(t.chars().count().saturating_sub(8))
        .collect()
}

fn statement(token: &str, user: &str, role: ForgeRole, scopes: &[String]) -> String {
    format!(
        "{HEADER}\nsha256={}\nlast_eight={}\nuser={user}\nrole={role}\nscopes={}\n",
        digest(token),
        last_eight(token),
        scopes.join(",")
    )
}

/// The attestation of `token`, issued to `user` as `role`, with the scopes the forge recorded,
/// signed by the issuer.
pub fn render(
    token: &str,
    user: &str,
    role: ForgeRole,
    scopes: &[String],
    issuer: &KeyPair,
) -> Result<String, String> {
    let body = statement(token, user, role, scopes);
    let sig = issuer
        .sign(body.as_bytes())
        .map_err(|_| "the issuer key cannot sign".to_string())?;
    Ok(format!("{body}sig={}\n", hex::encode(sig)))
}

/// The scopes the attestation records for exactly this token, user and role, signed by
/// `issuer_public_key`, or what is wrong.
pub fn verify(
    text: &str,
    token: &str,
    user: &str,
    role: ForgeRole,
    issuer_public_key: &str,
) -> Result<Vec<String>, String> {
    let at = text
        .rfind("sig=")
        .filter(|i| *i == 0 || text.as_bytes()[*i - 1] == b'\n')
        .ok_or("the attestation is not signed")?;
    let (body, sig) = text.split_at(at);
    let sig = hex::decode(sig.trim_start_matches("sig=").trim())
        .map_err(|_| "the attestation's signature is unreadable".to_string())?;
    let key = KeyPair::from_public_key(issuer_public_key)
        .map_err(|_| "attestation_key is not a public key".to_string())?;
    key.verify(body.as_bytes(), &sig)
        .map_err(|_| "the attestation was not signed by the issuer".to_string())?;
    if body.lines().next().map(str::trim) != Some(HEADER) {
        return Err("the attestation is not one this install made".into());
    }
    let get = |k: &str| -> Option<String> {
        body.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim().to_string())
    };
    if get("sha256").as_deref() != Some(digest(token).as_str())
        || get("last_eight").as_deref() != Some(last_eight(token).as_str())
    {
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
            last_eight: last_eight(token),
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

    fn issued(token: &str, user: &str, role: ForgeRole, s: &[&str]) -> (String, KeyPair) {
        let k = KeyPair::new_user();
        (render(token, user, role, &scopes(s), &k).unwrap(), k)
    }

    #[test]
    fn an_attestation_binds_the_token_the_user_and_the_role_under_the_issuers_signature() {
        let (a, k) = issued(
            "tok-0123456789",
            "bridge-a",
            ForgeRole::Bridge,
            &["read:user", "write:repository", "write:issue"],
        );
        let pk = k.public_key();
        assert!(!a.contains("tok-0123456789"), "no token in it: {a}");
        assert_eq!(
            verify(&a, "tok-0123456789\n", "bridge-a", ForgeRole::Bridge, &pk)
                .unwrap()
                .len(),
            3
        );
        let bad = |t, u, r| verify(&a, t, u, r, &pk).unwrap_err();
        assert!(bad("other-token-0123", "bridge-a", ForgeRole::Bridge).contains("another token"));
        assert!(bad("tok-0123456789", "lander", ForgeRole::Bridge).contains("not for lander"));
        assert!(bad("tok-0123456789", "bridge-a", ForgeRole::Builder).contains("role"));
        assert!(verify("junk", "t", "u", ForgeRole::Bridge, &pk).is_err());
    }

    #[test]
    fn editing_any_field_or_signing_with_another_key_breaks_it() {
        let (a, k) = issued(
            "tok-0123456789",
            "b",
            ForgeRole::Builder,
            &["read:repository"],
        );
        let pk = k.public_key();
        // The scopes are the point of the record: adding one is exactly what must not pass.
        let edited = a.replace(
            "scopes=read:repository",
            "scopes=read:repository,write:misc",
        );
        let e = verify(&edited, "tok-0123456789", "b", ForgeRole::Builder, &pk).unwrap_err();
        assert!(e.contains("not signed by the issuer"), "{e}");
        let other = a.replace("user=b", "user=c");
        assert!(verify(&other, "tok-0123456789", "c", ForgeRole::Builder, &pk).is_err());
        // Another issuer's key, or none.
        let stranger = KeyPair::new_user().public_key();
        assert!(verify(&a, "tok-0123456789", "b", ForgeRole::Builder, &stranger).is_err());
        assert!(verify(&a, "tok-0123456789", "b", ForgeRole::Builder, "not-a-key").is_err());
        // A statement with its signature removed is nothing.
        let unsigned = a.split("sig=").next().unwrap();
        assert!(verify(unsigned, "tok-0123456789", "b", ForgeRole::Builder, &pk).is_err());
    }

    #[test]
    fn scopes_beyond_the_row_or_none_at_all_do_not_attest_even_when_signed() {
        let (over, k) = issued(
            "tok-0123456789",
            "b",
            ForgeRole::Builder,
            &["read:repository", "write:misc"],
        );
        let pk = k.public_key();
        assert!(
            verify(&over, "tok-0123456789", "b", ForgeRole::Builder, &pk)
                .unwrap_err()
                .contains("write:misc")
        );
        let (none, k) = issued("tok-0123456789", "b", ForgeRole::Builder, &[]);
        assert!(
            verify(
                &none,
                "tok-0123456789",
                "b",
                ForgeRole::Builder,
                &k.public_key()
            )
            .is_err(),
            "an empty list is the forge's oldest `all`"
        );
    }
}
