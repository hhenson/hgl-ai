//! A hub identity's credential: a file of mode 0600 that holds one identity's NKey seed.
//!
//! ```text
//! # hgl-ai hub credential; mode 0600, never commit or print it.
//! user = "lander"
//! seed = "SU..."
//! ```
//!
//! `crates/bus/src/cred.rs` (`Credential`, `parse_credential`, `read_credential`,
//! `render_nkey`, `nkey_keypair`, `inbox_prefix`), moved: the `Token` variant and the
//! `role` and `seat` lines are dropped. The `user` line names the hub identity, which a
//! bare seed cannot: the envelope's sender is that identity.

use std::path::Path;

use crate::hub::{HubError, Result, is_sender};

/// One identity and its seed.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Credential {
    pub identity: String,
    seed: String,
}

impl std::fmt::Debug for Credential {
    // Never the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// `identity` with the NKey user seed `seed`.
    pub fn new(identity: &str, seed: &str) -> Result<Self> {
        if !is_sender(identity) {
            return Err(HubError::Invalid(format!(
                "{identity:?} is not a hub identity"
            )));
        }
        // The key pair checks the seed; its text is never in the error.
        let kp = nkeys::KeyPair::from_seed(seed).map_err(|_| {
            HubError::Invalid(format!("the seed of {identity} is not an NKey seed"))
        })?;
        if !kp.public_key().starts_with('U') {
            return Err(HubError::Invalid(format!(
                "the seed of {identity} is not an NKey user seed (SU...)"
            )));
        }
        Ok(Self {
            identity: identity.to_owned(),
            seed: seed.to_owned(),
        })
    }

    /// A new identity with a fresh key pair: what **install** writes once for each.
    pub fn generate(identity: &str) -> Result<Self> {
        let seed = nkeys::KeyPair::new_user()
            .seed()
            .map_err(|_| HubError::Invalid("cannot make an NKey seed".into()))?;
        Self::new(identity, &seed)
    }

    /// Read the seed file of `identity` (#2383's form): its `user` line must name it.
    pub fn load(identity: &str, seed_file: &Path) -> Result<Self> {
        let cred = Self::read(seed_file)?;
        match cred.identity == identity {
            true => Ok(cred),
            false => Err(HubError::Invalid(format!(
                "{} is the credential of {}, not of {identity}",
                seed_file.display(),
                cred.identity
            ))),
        }
    }

    /// Read a credential file, of the identity that it names (`read_credential`). Never
    /// in the error: the file's text.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            HubError::Invalid(format!(
                "reading the hub credential {}: {e}",
                path.display()
            ))
        })?;
        Self::parse(&text).map_err(|e| HubError::Invalid(format!("{}: {e}", path.display())))
    }

    /// A credential file's text (`parse_credential`): `user` and `seed` lines, comments
    /// and blank lines; any other key is ignored, as v2 does.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let (mut user, mut seed) = (None, None);
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err("a line that is not `key = value`".into());
            };
            let slot = match k.trim() {
                "user" => &mut user,
                "seed" => &mut seed,
                _ => continue,
            };
            if slot.replace(unquote(v).to_owned()).is_some() {
                return Err(format!("`{}` twice", k.trim()));
            }
        }
        let user = user.ok_or("a hub credential without a `user` line")?;
        let seed = seed.ok_or("a hub credential without a `seed` line")?;
        Self::new(&user, &seed).map_err(|e| e.to_string())
    }

    /// The file text for a hub identity's credential (`render_nkey`).
    pub fn render(&self) -> String {
        format!(
            "# hgl-ai hub credential; mode 0600, never commit or print it.\n\
             user = \"{}\"\nseed = \"{}\"\n",
            self.identity, self.seed
        )
    }

    /// The seed's Ed25519 key pair (`nkey_keypair`).
    pub fn keypair(&self) -> nkeys::KeyPair {
        nkeys::KeyPair::from_seed(&self.seed).expect("checked when made")
    }

    pub(crate) fn seed(&self) -> &str {
        &self.seed
    }

    /// The public key the hub's layout lists for this identity.
    pub fn public_key(&self) -> String {
        self.keypair().public_key()
    }

    /// The only inbox this identity may subscribe to (hgl-ai#111): its public key's.
    pub fn inbox_prefix(&self) -> String {
        inbox_of(&self.public_key())
    }
}

/// The inbox of the identity whose public key is `nkey`.
pub fn inbox_of(nkey: &str) -> String {
    format!("_INBOX.{nkey}")
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    v.strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An identity's inbox is its public key's (hgl-ai#111).
    #[test]
    fn inbox_of_the_public_key() {
        let kp = nkeys::KeyPair::new_user();
        let seed = kp.seed().unwrap();
        let want = format!("_INBOX.{}", kp.public_key());
        let c = Credential::parse(&Credential::new("w1", &seed).unwrap().render()).unwrap();
        assert_eq!(c.inbox_prefix(), want);
        assert_eq!(c.public_key(), kp.public_key());
    }

    /// v2's `tokens_and_users`, without the token: what a file must hold, and the seed is
    /// never in a refusal or in `Debug`.
    #[test]
    fn identities_and_seeds() {
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let text = format!("# c\n\nuser = \"build-1\"\nrole = \"seat\"\nseed = \"{seed}\"\n");
        let c = Credential::parse(&text).unwrap();
        assert_eq!(c.identity, "build-1");
        assert!(!format!("{c:?}").contains(&seed), "Debug hides the seed");
        let account = nkeys::KeyPair::new_account().seed().unwrap();
        for bad in [
            format!("{seed}\n"),
            "user = \"x\"\n".to_owned(),
            "seed = \"nope\"\nuser = \"x\"\n".to_owned(),
            format!("user = \"Not One\"\nseed = \"{seed}\"\n"),
            format!("user = \"x\"\nseed = \"{account}\"\n"),
            format!("{text}user = \"again\"\n"),
        ] {
            let error = Credential::parse(&bad).unwrap_err();
            assert!(
                !error.contains(&seed) && !error.contains(&account),
                "{error}"
            );
        }
    }

    #[test]
    fn read_back() {
        let dir = std::env::temp_dir().join(format!("kit-cred-{}", crate::hub::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.cred");
        let c = Credential::generate("lander").unwrap();
        std::fs::write(&path, c.render()).unwrap();
        assert_eq!(Credential::read(&path).unwrap(), c);
        assert_eq!(Credential::load("lander", &path).unwrap(), c);
        // #2383's form names the identity: another's file is refused.
        let other = Credential::load("rules", &path).unwrap_err();
        assert!(other.to_string().contains("not of rules"), "{other}");
        let missing = Credential::load("lander", &dir.join("none")).unwrap_err();
        assert!(missing.to_string().contains("none"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
