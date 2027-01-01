//! `[console.sign_in]`: who may sign in and by which provider. v2's `[console] users`,
//! `github`, `apple` and `google` (`crates/config/src/console.rs`). A bad value keeps the
//! last good one of its key, as in the rest of `[console]`.

use std::{collections::BTreeMap, ops::RangeInclusive, path::PathBuf};

use chrono::Duration;
use hgl_ai_kit::redact::single_line;
use serde::{Deserialize, de::DeserializeOwned};
use toml::{Table, Value};
use url::{Host, Url};

use crate::settings::unknown;

/// The values in force.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SignIn {
    /// Holds the passkeys and the cookie key. It belongs to the login of the service.
    pub dir: Option<PathBuf>,
    pub users: Vec<Person>,
    pub github: Option<GithubOAuth>,
    pub apple: Option<AppleOAuth>,
    pub google: Option<GoogleOAuth>,
    pub figures: Figures,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Figures {
    /// Days for which a sign-in lasts.
    pub session_days: u32,
    /// Minutes for which a started sign-in or enrolment stays valid, and after a sign-in
    /// by a passkey in which another one can be added.
    pub pending_minutes: u32,
    /// How many enrolments are kept at most, and how many used links of a provider. One
    /// more ends the oldest.
    pub pending_most: u32,
    /// Seconds in which a provider answers.
    pub provider_seconds: u32,
    /// Hours for which a provider's signing keys are kept at most, whatever it says.
    pub keys_hours: u32,
    /// Minutes for which they are kept where it says nothing.
    pub keys_unstated_minutes: u32,
    /// Seconds between two fetches for a key that they lack.
    pub keys_again_seconds: u32,
    /// Seconds by which a provider's clock may differ.
    pub clock_leeway_seconds: u32,
    /// Seconds for which a client secret made for Apple is valid.
    pub apple_secret_seconds: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            session_days: 30,
            pending_minutes: 10,
            pending_most: 1000,
            provider_seconds: 15,
            keys_hours: 24,
            keys_unstated_minutes: 60,
            keys_again_seconds: 60,
            clock_leeway_seconds: 60,
            apple_secret_seconds: 300,
        }
    }
}

type Slot = fn(&mut Figures) -> &mut u32;

const FIGURES: [(&str, RangeInclusive<u32>, Slot); 9] = [
    ("session_days", 1..=365, |f| &mut f.session_days),
    ("pending_minutes", 1..=60, |f| &mut f.pending_minutes),
    ("pending_most", 10..=100_000, |f| &mut f.pending_most),
    ("provider_seconds", 1..=120, |f| &mut f.provider_seconds),
    ("keys_hours", 1..=168, |f| &mut f.keys_hours),
    ("keys_unstated_minutes", 1..=1440, |f| {
        &mut f.keys_unstated_minutes
    }),
    ("keys_again_seconds", 1..=3600, |f| {
        &mut f.keys_again_seconds
    }),
    ("clock_leeway_seconds", 0..=300, |f| {
        &mut f.clock_leeway_seconds
    }),
    ("apple_secret_seconds", 60..=3600, |f| {
        &mut f.apple_secret_seconds
    }),
];

impl Figures {
    pub(crate) fn override_with(&mut self, table: &serde_json::Value) {
        for (name, _, slot) in &FIGURES {
            if let Some(value) = table[*name].as_u64().and_then(|n| u32::try_from(n).ok()) {
                *slot(self) = value;
            }
        }
    }

    pub fn session(&self) -> Duration {
        Duration::days(self.session_days.into())
    }

    pub fn pending(&self) -> Duration {
        Duration::minutes(self.pending_minutes.into())
    }

    pub fn provider(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.provider_seconds.into())
    }
}

/// `{ email = "...", handle = "...", github = "<login>", apple = "...", google = "..." }`
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    /// The user's key (lower-cased).
    pub email: String,
    /// The name the user chooses to sign with (OWN-10): 1 to 31 letters, digits, spaces
    /// or `-_.'`, unique among users ignoring case and repeated spaces.
    #[serde(default)]
    pub handle: Option<String>,
    /// A GitHub login; without one, a GitHub account whose verified emails include
    /// `email` signs in as this user.
    #[serde(default)]
    pub github: Option<String>,
    /// The email Apple gives (it may be a private relay address); default `email`.
    #[serde(default)]
    pub apple: Option<String>,
    /// The Google account email; default `email`.
    #[serde(default)]
    pub google: Option<String>,
}

impl Person {
    /// Each value in the form in which it is compared, or what is wrong with it.
    fn checked(self) -> Result<Self, String> {
        if !is_email(&self.email) {
            return Err(format!("email {:?} is not an email", self.email));
        }
        for (what, v) in [("apple", &self.apple), ("google", &self.google)] {
            if let Some(v) = v.as_ref().filter(|v| !is_email(v)) {
                return Err(format!("{what} {v:?} is not an email"));
            }
        }
        if let Some(g) = &self.github
            && (g.trim().is_empty() || g.contains(['@', ':', ' ']))
        {
            return Err(format!("github {g:?} is not a login"));
        }
        if let Some(h) = &self.handle {
            check_handle(h)?;
        }
        let email = lower(&self.email);
        let or_email = |v: Option<String>| Some(v.map_or_else(|| email.clone(), |v| lower(&v)));
        Ok(Self {
            github: self.github.map(|g| lower(&g)),
            apple: or_email(self.apple),
            google: or_email(self.google),
            handle: self.handle,
            email,
        })
    }
}

fn lower(s: &str) -> String {
    s.trim().to_lowercase()
}

fn is_email(s: &str) -> bool {
    let s = s.trim();
    matches!(s.split_once('@'), Some((a, b)) if !a.is_empty() && b.contains('.') && !s.contains(char::is_whitespace))
}

/// v2's `check_handle` (`crates/proto/src/note.rs`).
fn check_handle(h: &str) -> Result<(), String> {
    let ok = (1..=31).contains(&h.chars().count())
        && h.trim() == h
        && h.chars()
            .all(|c| c.is_alphanumeric() || " -_.'".contains(c));
    if ok {
        return Ok(());
    }
    Err(format!(
        "handle {h:?}: 1 to 31 letters, digits, spaces or -_.' with no space at either end"
    ))
}

/// Handles are the same when they match ignoring case and runs of spaces.
fn handle_key(h: &str) -> String {
    let words: Vec<&str> = h.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

fn checked(users: Vec<Person>) -> Result<Vec<Person>, String> {
    let users = users
        .into_iter()
        .map(Person::checked)
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = BTreeMap::new();
    for u in &users {
        for (what, v) in [
            ("handle", u.handle.as_deref().map(handle_key)),
            ("email", Some(u.email.clone())),
            ("github", u.github.clone()),
            ("apple", u.apple.clone()),
            ("google", u.google.clone()),
        ] {
            let Some(v) = v else { continue };
            if seen.insert((what, v.clone()), ()).is_some() {
                return Err(format!("{what} {v} is listed twice"));
            }
        }
    }
    Ok(users)
}

// No provider's address has a default: it belongs to the deployment, not to the code.

/// A GitHub OAuth app (first sign-in and new-device enrolment).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubOAuth {
    pub client_id: String,
    /// The client secret, mode 0600.
    pub secret_file: String,
    pub authorize_url: String,
    pub token_url: String,
    /// The REST API root; `<api_url>/user` names the signed-in login.
    pub api_url: String,
}

/// Sign in with Apple: a Services ID and its signing key.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppleOAuth {
    /// The Services ID, such as `com.example.hgl-console`.
    pub client_id: String,
    pub team_id: String,
    pub key_id: String,
    /// The `.p8` private key of `key_id`, mode 0600.
    pub key_file: String,
    pub authorize_url: String,
    pub token_url: String,
    /// Apple's issuer, and the audience of its client secrets.
    pub issuer: String,
    /// Apple's signing keys; the `id_token`'s signature is checked against them.
    pub jwks_url: String,
}

/// Google sign-in: an OAuth 2.0 client (OpenID Connect, authorization code with PKCE).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleOAuth {
    pub client_id: String,
    /// The client secret, mode 0600.
    pub secret_file: String,
    pub authorize_url: String,
    pub token_url: String,
    /// Google's issuer. Its `id_token`s name it with or without the scheme.
    pub issuer: String,
    /// Google's signing keys (JWKS); the `id_token`'s signature is checked against them.
    pub jwks_url: String,
}

/// Who signed in, as the provider named them. Three kinds, never confused:
/// `github:<login>`, `apple:<email>`, `google:<email>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identity {
    Github(String),
    Apple(String),
    Google(String),
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Identity::Github(l) => write!(f, "github:{l}"),
            Identity::Apple(e) => write!(f, "apple:{e}"),
            Identity::Google(e) => write!(f, "google:{e}"),
        }
    }
}

/// Why an identity signs in as nobody.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unresolved {
    NotListed,
    /// More than one user matches: refused rather than guessed.
    Ambiguous(Vec<String>),
}

impl SignIn {
    pub(crate) fn apply(&mut self, table: Option<&Value>, bad: &mut Vec<String>) {
        let empty = Table::new();
        let table = match table {
            None => &empty,
            Some(Value::Table(t)) => t,
            Some(_) => return bad.push("sign_in is not a table".into()),
        };
        take(table, "dir", &mut self.dir, bad, |dir: String| {
            let dir = hgl_ai_kit::settings::expand(&dir).map_err(|e| e.to_string())?;
            let whole = dir.is_absolute().then_some(Some(dir));
            whole.ok_or("not an absolute path".into())
        });
        take(table, "users", &mut self.users, bad, checked);
        take(table, "github", &mut self.github, bad, |v: GithubOAuth| {
            private(&[&v.authorize_url, &v.token_url, &v.api_url])?;
            Ok(Some(v))
        });
        take(table, "apple", &mut self.apple, bad, |v: AppleOAuth| {
            private(&[&v.authorize_url, &v.token_url, &v.jwks_url])?;
            Ok(Some(v))
        });
        take(table, "google", &mut self.google, bad, |v: GoogleOAuth| {
            private(&[&v.authorize_url, &v.token_url, &v.jwks_url])?;
            Ok(Some(v))
        });
        let default = Figures::default();
        for (name, range, slot) in &FIGURES {
            let own = slot(&mut self.figures);
            take(table, name, own, bad, |n: i64| {
                let good = u32::try_from(n).ok().filter(|n| range.contains(n));
                good.ok_or(format!(
                    "{n} is not from {} to {}",
                    range.start(),
                    range.end()
                ))
            });
            if !table.contains_key(*name) {
                *own = *slot(&mut default.clone());
            }
        }
        let keys = ["dir", "users", "github", "apple", "google"];
        let known = |name: &str| keys.contains(&name) || FIGURES.iter().any(|f| f.0 == name);
        unknown(table, known, bad);
    }

    /// The values in force, for a check that anyone can read: no user is named.
    pub(crate) fn shown(&self) -> String {
        let mut own = self.figures;
        let mut default = Figures::default();
        let figures: Vec<String> = (FIGURES.iter())
            .map(|(name, _, slot)| {
                format!("{name} {} (default {})", slot(&mut own), slot(&mut default))
            })
            .collect();
        let dir = self.dir.as_ref().map(|d| d.display().to_string());
        format!(
            "sign_in: dir {}, users {}, {}",
            dir.unwrap_or("none".into()),
            self.users.len(),
            figures.join(", ")
        )
    }

    /// The user an identity signs in as. GitHub matches a configured login; failing
    /// that, a user without one whose `email` is among `github_emails` (the account's
    /// verified emails). Apple and Google match their links (by default the email). No
    /// match, or two, is refused.
    pub fn resolve(&self, id: &Identity, github_emails: &[String]) -> Result<Person, Unresolved> {
        let of = |is: &dyn Fn(&Person) -> bool| -> Vec<&Person> {
            self.users.iter().filter(|u| is(u)).collect()
        };
        let same = |v: &Option<String>, name: &str| v.as_deref() == Some(lower(name).as_str());
        let found = match id {
            Identity::Github(login) => {
                let by_login = of(&|u| same(&u.github, login));
                if by_login.is_empty() {
                    let verified: Vec<String> = github_emails.iter().map(|e| lower(e)).collect();
                    of(&|u| u.github.is_none() && verified.contains(&u.email))
                } else {
                    by_login
                }
            }
            Identity::Apple(email) => of(&|u| same(&u.apple, email)),
            Identity::Google(email) => of(&|u| same(&u.google, email)),
        };
        match found[..] {
            [] => Err(Unresolved::NotListed),
            [one] => Ok(one.clone()),
            _ => Err(Unresolved::Ambiguous(
                found.iter().map(|u| u.email.clone()).collect(),
            )),
        }
    }

    /// The user with this key, if still listed.
    pub fn member(&self, key: &str) -> Option<&Person> {
        self.users.iter().find(|u| u.email == key)
    }

    /// Whether a GitHub sign-in needs the account's verified emails: no user has its login.
    pub fn github_needs_emails(&self, login: &str) -> bool {
        let l = lower(login);
        !(self.users.iter()).any(|u| u.github.as_deref() == Some(l.as_str()))
    }
}

/// A provider's addresses carry secrets, and its answers say who signs in. So they are
/// `https`, or on this host.
fn private(addresses: &[&str]) -> Result<(), String> {
    for address in addresses {
        let url = Url::parse(address).map_err(|e| format!("{address}: {e}"))?;
        let here = match url.host() {
            Some(Host::Domain(name)) => name == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if url.scheme() != "https" && !(url.scheme() == "http" && here) {
            return Err(format!("{address} is not an https address"));
        }
    }
    Ok(())
}

/// Take a good value of `name`, or the default of one that is left out.
fn take<V: DeserializeOwned, T: Default>(
    table: &Table,
    name: &str,
    slot: &mut T,
    bad: &mut Vec<String>,
    good: impl FnOnce(V) -> Result<T, String>,
) {
    let read = match table.get(name) {
        None => Ok(T::default()),
        Some(v) => (v.clone().try_into::<V>())
            .map_err(|e| e.message().to_owned())
            .and_then(good),
    };
    match read {
        Ok(v) => *slot = v,
        Err(why) => bad.push(single_line(&format!("sign_in.{name}: {why}"), 300)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (SignIn, Vec<String>) {
        let mut s = SignIn::default();
        let mut bad = Vec::new();
        s.apply(Some(&Value::Table(toml::from_str(text).unwrap())), &mut bad);
        (s, bad)
    }

    /// The users as a file has them: email, handle, GitHub login, Apple address.
    fn users(users: &[(&str, &str, Option<&str>, Option<&str>)]) -> (SignIn, Vec<String>) {
        let rows: Vec<String> = (users.iter())
            .map(|(email, handle, github, apple)| {
                let link = |name: &str, v: &Option<&str>| {
                    v.map(|v| format!(", {name} = {v:?}")).unwrap_or_default()
                };
                format!(
                    "{{ email = {email:?}, handle = {handle:?}{}{} }}",
                    link("github", github),
                    link("apple", apple)
                )
            })
            .collect();
        read(&format!("users = [{}]", rows.join(", ")))
    }

    #[test]
    fn users_by_email() {
        let (c, bad) = users(&[
            (
                "Owner@Example.com",
                "This Dude",
                Some("hhenson"),
                Some("relay@privaterelay.example.com"),
            ),
            ("second@example.com", "Two", None, None),
        ]);
        assert_eq!(bad, Vec::<String>::new());
        let key = |id: Identity, emails: &[&str]| {
            let e: Vec<String> = emails.iter().map(|s| s.to_string()).collect();
            c.resolve(&id, &e).map(|m| m.email)
        };
        // Each provider reaches the same user.
        let me = Ok("owner@example.com".to_string());
        assert_eq!(key(Identity::Github("HHenson".into()), &[]), me, "by login");
        assert_eq!(
            key(Identity::Google("owner@example.com".into()), &[]),
            me,
            "google defaults to email"
        );
        assert_eq!(
            key(
                Identity::Apple("relay@privaterelay.example.com".into()),
                &[]
            ),
            me,
            "apple relay link"
        );
        assert_eq!(
            key(Identity::Apple("owner@example.com".into()), &[]),
            Err(Unresolved::NotListed),
            "apple is linked to the relay address"
        );
        // GitHub by a verified email, for a user without a login.
        assert_eq!(
            key(Identity::Github("someone".into()), &["SECOND@example.com"]),
            Ok("second@example.com".to_string())
        );
        assert_eq!(
            key(Identity::Github("someone".into()), &[]),
            Err(Unresolved::NotListed)
        );
        // A login takes precedence; the first user's email does not match by email
        // because it has a login configured.
        assert_eq!(
            key(Identity::Github("someone".into()), &["owner@example.com"]),
            Err(Unresolved::NotListed)
        );
        assert!(c.github_needs_emails("someone") && !c.github_needs_emails("hhenson"));
        // Two users whose emails one GitHub account has verified: refused.
        let (two, _) = users(&[
            ("a@example.com", "A", None, None),
            ("b@example.com", "B", None, None),
        ]);
        assert!(matches!(
            two.resolve(
                &Identity::Github("x".into()),
                &["a@example.com".into(), "b@example.com".into()]
            ),
            Err(Unresolved::Ambiguous(_))
        ));
        let m = c.member("owner@example.com").unwrap();
        assert_eq!(m.handle.as_deref(), Some("This Dude"));
        assert_eq!(
            Identity::Github("hhenson".into()).to_string(),
            "github:hhenson"
        );
    }

    #[test]
    fn users_are_checked() {
        let long = "x".repeat(32);
        let one = |email, handle| users(&[(email, handle, None, None)]).1;
        for (email, handle, why) in [
            ("not-an-email", "A", "not an email"),
            ("a@example.com", "", "handle"),
            ("a@example.com", &long, "handle"),
            ("a@example.com", "H@P", "handle"),
            ("a@example.com", " Dude", "handle"),
        ] {
            let bad = one(email, handle);
            assert!(bad.len() == 1 && bad[0].contains(why), "{bad:?}");
        }
        assert!(one("a@example.com", "This Dude").is_empty());
        for (what, a, b) in [
            // Handles are the same ignoring case and repeated spaces.
            (
                "handle",
                ("a@example.com", "This  Dude", None, None),
                ("b@example.com", "this dude", None, None),
            ),
            (
                "email",
                ("A@example.com", "One", None, None),
                ("a@example.com", "Two", None, None),
            ),
            (
                "github",
                ("a@example.com", "One", Some("hh"), None),
                ("b@example.com", "Two", Some("HH"), None),
            ),
            // An Apple address belongs to one user.
            (
                "apple",
                ("a@example.com", "One", None, None),
                ("b@example.com", "Two", None, Some("a@example.com")),
            ),
        ] {
            let (_, bad) = users(&[a, b]);
            assert!(
                bad.len() == 1 && bad[0].contains(what) && bad[0].contains("twice"),
                "{bad:?}"
            );
        }
        let (_, bad) = read("users = [{ email = 'a@example.com', extra = 1 }]");
        assert!(bad[0].contains("extra"), "{bad:?}");
    }

    #[test]
    fn toml_shape() {
        let text = r#"
dir = "/var/lib/console"
users = [{ email = "owner@example.com", handle = "This Dude", github = "hhenson" }]
session_days = 7

[github]
client_id = "Iv1.example"
secret_file = "/etc/console/github.secret"
authorize_url = "https://github.example/authorize"
token_url = "https://github.example/token"
api_url = "https://api.github.example"

[apple]
client_id = "com.example.console"
team_id = "TEAM123456"
key_id = "KEY1234567"
key_file = "/etc/console/apple.p8"
issuer = "https://apple.example"
authorize_url = "https://apple.example/authorize"
token_url = "https://apple.example/token"
jwks_url = "https://apple.example/keys"

[google]
client_id = "0123-example"
secret_file = "/etc/console/google.secret"
issuer = "https://google.example"
authorize_url = "https://google.example/authorize"
token_url = "https://google.example/token"
jwks_url = "https://google.example/keys"
"#;
        let (mut c, bad) = read(text);
        assert_eq!(bad, Vec::<String>::new());
        assert!(c.github.is_some() && c.apple.is_some() && c.google.is_some());
        assert_eq!(c.figures.session(), Duration::days(7));

        // A bad value keeps the last good one of its key, and the others are taken.
        let good = c.clone();
        let mut bad = Vec::new();
        let text = "dir = 'here'\nusers = [{ email = 'x' }]\nsession_days = 0\n\
                    pending_minutes = 5\nbogus = 1\ngithub = 1\napple = {}\n\
                    google = { client_id = 'g', secret_file = '/g', extra = 1 }";
        c.apply(Some(&Value::Table(toml::from_str(text).unwrap())), &mut bad);
        assert_eq!(bad.len(), 7, "{bad:?}");
        assert!(bad.iter().any(|b| b.contains("0 is not from 1 to 365")));
        assert_eq!(c.figures.pending_minutes, 5);
        c.figures.pending_minutes = good.figures.pending_minutes;
        assert_eq!(c, good);

        // A provider is asked over TLS, or on this host.
        for (host, taken) in [
            ("http://p.example", false),
            ("http://127.0.0.1.p.example", false),
            ("ftp://127.0.0.1", false),
            ("http://127.0.0.1:1", true),
            ("http://localhost", true),
            ("https://p.example", true),
        ] {
            let (c, bad) = read(&format!(
                "[github]\nclient_id = 'g'\nsecret_file = '/g'\ntoken_url = '{host}/t'\n\
                 authorize_url = 'https://p.example'\napi_url = 'https://p.example'"
            ));
            assert_eq!(
                (c.github.is_some(), bad.is_empty()),
                (taken, taken),
                "{host}"
            );
        }

        // One that is gone has its default again: nobody may sign in.
        c.apply(None, &mut Vec::new());
        assert_eq!(c, SignIn::default());
        assert!(c.shown().contains("session_days 30 (default 30)"));
    }
}
