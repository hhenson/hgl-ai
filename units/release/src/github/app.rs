//! The release App's credential. Its key signs a statement of nine minutes, and GitHub
//! gives a token for it: for one repository, with the rights of one step, for an hour. Both
//! are in memory only. From v2's `App` and `exchange`
//! (`crates/forge/src/forge/github/app.rs`).

use std::{collections::BTreeMap, fmt, io::Read as _, os::unix::fs::MetadataExt as _};

use anyhow::{Context as _, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::Duration;
use hgl_ai_kit::{Time, settings::expand};
use rustls::{
    SignatureScheme,
    pki_types::{PrivateKeyDer, pem::PemObject as _},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::figures::{App, Public};

/// By the name of a right, `read` or `write`.
pub type Rights = BTreeMap<String, String>;

/// Something that no error, log or test output shows.
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<secret>")
    }
}

impl Secret {
    /// The value of an `Authorization` header.
    pub(super) fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }

    /// The same for Git over HTTP.
    pub(super) fn basic(&self) -> String {
        use base64::engine::general_purpose::STANDARD;
        let pair = STANDARD.encode(format!("x-access-token:{}", self.0));
        format!("Basic {pair}")
    }

    /// `text` without it.
    pub(super) fn out_of(&self, text: &str) -> String {
        text.replace(&self.0, "[redacted]")
    }
}

pub(super) struct Token {
    pub secret: Secret,
    pub until: Time,
}

impl Token {
    /// One that the caller was given. Nobody here can renew it, so its end is not known.
    pub(super) fn given(token: &str) -> Self {
        Self {
            secret: Secret(token.to_owned()),
            until: Time::MAX_UTC,
        }
    }
}

/// The App's key, read at each use. No error shows what the file holds.
fn key(app: &App) -> Result<PrivateKeyDer<'static>> {
    ensure!(
        app.app_id != 0 && !app.key_file.is_empty(),
        "[release.github] names no App (app_id, key_file)"
    );
    let unread = || anyhow!("the App's key_file cannot be read");
    let path = expand(&app.key_file).map_err(|_| unread())?;
    let mut file = std::fs::File::open(path).map_err(|_| unread())?;
    let held = file.metadata().map_err(|_| unread())?;
    ensure!(
        held.is_file() && held.mode() & 0o077 == 0,
        "the App's key_file is not a file of mode 0600: others could read the key"
    );
    let mut pem = Vec::new();
    file.read_to_end(&mut pem).map_err(|_| unread())?;
    PrivateKeyDer::from_pem_slice(&pem)
        .map_err(|_| anyhow!("the App's key_file holds no private key in PEM form"))
}

fn sign(app: &App, message: &str) -> Result<String> {
    let key = rustls::crypto::ring::sign::any_supported_type(&key(app)?)
        .map_err(|_| anyhow!("the App's key cannot sign"))?;
    let signer = key
        .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
        .context("the App's key is no RSA key")?;
    let signature = signer
        .sign(message.as_bytes())
        .map_err(|_| anyhow!("the App's key did not sign"))?;
    Ok(format!("{message}.{}", B64.encode(signature)))
}

/// What the App says of itself to get a token. GitHub takes at most ten minutes, and its
/// clock may be behind.
pub(super) fn statement(app: &App, now: Time) -> Result<Secret> {
    let header = B64.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": app.app_id.to_string(),
        "iat": now.timestamp() - 60,
        "exp": now.timestamp() + 540,
    });
    let message = format!("{header}.{}", B64.encode(claims.to_string()));
    sign(app, &message).map(Secret)
}

/// Whether the key can sign, for `health`.
pub(super) fn check(app: &App) -> Result<()> {
    sign(app, "").map(drop)
}

/// The App as it is installed at a repository's owner.
#[derive(Clone, Debug, Deserialize)]
pub struct Installed {
    pub id: u64,
    #[serde(default)]
    pub permissions: Rights,
    #[serde(default)]
    pub suspended_at: Option<String>,
}

pub(super) fn wanted(repo: &str, rights: &Rights) -> Value {
    json!({ "repositories": [repo], "permissions": rights })
}

/// The token of GitHub's answer, if it is for this repository, with these rights and no
/// others, with the time left that `figures` allow.
pub(super) fn token(
    figures: &Public,
    body: &str,
    owner: &str,
    repo: &str,
    rights: &Rights,
    now: Time,
) -> Result<Token> {
    #[derive(Deserialize)]
    struct Repo {
        full_name: String,
    }
    #[derive(Deserialize)]
    struct Grant {
        token: String,
        expires_at: Time,
        permissions: Rights,
        repositories: Vec<Repo>,
    }
    let mut grant: Grant =
        serde_json::from_str(body).map_err(|_| anyhow!("GitHub's answer holds no token"))?;
    // Every token has it.
    if grant
        .permissions
        .get("metadata")
        .is_some_and(|v| v == "read")
    {
        grant.permissions.remove("metadata");
    }
    let one = match &grant.repositories[..] {
        [one] => one
            .full_name
            .eq_ignore_ascii_case(&format!("{owner}/{repo}")),
        _ => false,
    };
    ensure!(
        one && grant.permissions == *rights,
        "GitHub's token is not for this repository and this step alone; it is not used"
    );
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    ensure!(
        (20..=4096).contains(&grant.token.len()) && grant.token.bytes().all(plain),
        "GitHub's token has not the form of one"
    );
    // An hour, and what the two clocks may differ.
    let left = grant.expires_at - now;
    ensure!(
        (figures.min_life..=Duration::hours(1) + figures.clock_skew).contains(&left),
        "GitHub's token does not end within the hour, or has ended"
    );
    Ok(Token {
        secret: Secret(grant.token),
        until: grant.expires_at,
    })
}

#[cfg(test)]
#[path = "../../tests/support/key.rs"]
mod key;

#[cfg(test)]
mod tests {
    use super::*;

    fn app(file: std::path::PathBuf) -> App {
        App {
            app_id: 7,
            key_file: file.to_str().unwrap().into(),
        }
    }

    /// The example of RFC 7515, appendix A.2: its key, message and signature.
    #[test]
    fn the_signature_is_the_one_of_the_standard() {
        let file = key::File::new(0o600);
        assert_eq!(
            sign(&app(file.path()), key::MESSAGE).unwrap(),
            key::signed()
        );
    }

    #[test]
    fn a_key_that_others_can_read_or_that_is_none_is_refused_and_not_shown() {
        let refused = |app: &App| format!("{:?}", sign(app, "x").unwrap_err());
        assert!(refused(&app(key::File::new(0o640).path())).contains("0600"));
        let file = key::File::new(0o600);
        std::fs::write(file.path(), "hidden").unwrap();
        let error = refused(&app(file.path()));
        assert!(
            error.contains("PEM") && !error.contains("hidden"),
            "{error}"
        );
        assert!(refused(&app(file.path().with_file_name("none"))).contains("cannot be read"));
        assert!(refused(&App::default()).contains("names no App"));
    }

    #[test]
    fn a_statement_is_short_and_says_who() {
        let file = key::File::new(0o600);
        let now = "2026-12-24T08:00:00Z".parse::<Time>().unwrap();
        let said = statement(&app(file.path()), now).unwrap();
        assert_eq!(format!("{said:?}"), "<secret>");
        let claims = said.0.split('.').nth(1).unwrap();
        let claims: Value = serde_json::from_slice(&B64.decode(claims).unwrap()).unwrap();
        let at = now.timestamp();
        assert_eq!(
            claims,
            json!({ "iss": "7", "iat": at - 60, "exp": at + 540 })
        );
    }

    /// v2's `exchange_refuses_wrong_owner_missing_or_extra_repos_stale_and_overbroad_tokens`.
    #[test]
    fn v2_a_token_with_another_reach_or_time_is_refused_and_not_shown() {
        let now = "2026-12-24T08:00:00Z".parse::<Time>().unwrap();
        let secret = "hidden-installation-token";
        let rights = Rights::from([("contents".into(), "write".into())]);
        let good = json!({
            "token": secret,
            "expires_at": now + Duration::hours(1),
            "permissions": { "contents": "write", "metadata": "read" },
            "repositories": [{ "full_name": "Some/Lib" }],
        });
        let read_by = |figures: &Public, answer: &Value| {
            token(figures, &answer.to_string(), "some", "lib", &rights, now)
        };
        let read = |answer: &Value| read_by(&Public::default(), answer);
        assert_eq!(read(&good).unwrap().secret.0, secret);
        for (field, value) in [
            ("repositories", json!([])),
            ("repositories", json!([{ "full_name": "other/lib" }])),
            (
                "repositories",
                json!([{ "full_name": "some/lib" }, { "full_name": "some/more" }]),
            ),
            (
                "permissions",
                json!({ "contents": "write", "actions": "write" }),
            ),
            ("permissions", json!({ "contents": "read" })),
            ("permissions", json!({ "issues": "write" })),
            ("expires_at", json!(now)),
            ("expires_at", json!(now + Duration::days(1))),
            ("token", json!("malformed\ntoken-that-is-long")),
            ("token", json!("short")),
            ("token", json!(null)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = format!("{:?}", read(&bad).err().expect(field));
            assert!(!error.contains(secret), "{error}");
        }
        // The time that it may have left is a setting.
        let others = Public {
            min_life: Duration::minutes(2),
            clock_skew: Duration::minutes(10),
            ..Public::default()
        };
        for (left, by_default, by_others) in [
            (59, false, false),
            (60, true, false),
            (120, true, true),
            (3900, true, true),
            (4200, false, true),
            (4201, false, false),
        ] {
            let mut answer = good.clone();
            answer["expires_at"] = json!(now + Duration::seconds(left));
            assert_eq!(read(&answer).is_ok(), by_default, "{left}");
            assert_eq!(read_by(&others, &answer).is_ok(), by_others, "{left}");
        }
    }
}
