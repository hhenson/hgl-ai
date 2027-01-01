//! What a per-login file says: `logins/<account>.toml` in the bridge's data directory. One
//! decoder for the bridge, which reads these files, and for install, which writes them too.
//!
//! Opening a file, its mode, its locks and what holds while one is bad stay with the unit.
//!
//! From `units/bridge/src/logins.rs` and `units/install/src/logins.rs` (hgl-ai#7164).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::settings::{ConfigError, Result, parse_at};

/// The most that a file may have. Read one byte more at most: [`Entry::decode`] refuses it.
pub const MAX_BYTES: u64 = 16 * 1024;

/// The one table of the file that is read.
const TABLE: &str = "login";

/// A login of this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Login {
    /// The operating-system user whose login it is.
    pub user: String,
    pub runtime: String,
    /// Whether the adaptor could keep the login in a directory of its own when it was
    /// registered.
    pub login_dir: bool,
}

/// What the file of an account says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Login(Login),
    /// The login is gone, also where the host file still names it.
    Removed,
}

/// `[login]` as it is read, before the rules on which keys go together.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    #[serde(default)]
    removed: bool,
    user: Option<String>,
    runtime: Option<String>,
    login_dir: Option<bool>,
}

impl Entry {
    /// Decode the content of the file. `path` is how an error names it. An error can name a
    /// key, and never has a value of the file.
    pub fn decode(bytes: &[u8], path: &Path) -> Result<Self> {
        let invalid = |why: String| ConfigError::Invalid(format!("{}: {why}", path.display()));
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid(format!("more than {MAX_BYTES} bytes")));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("not UTF-8".into()))?;
        let keys: Keys = parse_at(text, path, TABLE)?;
        let fault = |fault: String| ConfigError::Table {
            unit: TABLE.into(),
            path: path.into(),
            fault,
        };
        if keys.removed {
            if keys.user.is_some() || keys.runtime.is_some() || keys.login_dir.is_some() {
                return Err(fault("`removed = true` goes with no other key".into()));
            }
            return Ok(Self::Removed);
        }
        let missing = |key: &str| fault(format!("missing key `{key}`"));
        Ok(Self::Login(Login {
            user: keys.user.ok_or_else(|| missing("user"))?,
            runtime: keys.runtime.ok_or_else(|| missing("runtime"))?,
            login_dir: keys.login_dir.ok_or_else(|| missing("login_dir"))?,
        }))
    }

    /// The text of the file that says this. One over [`MAX_BYTES`] is an error, as
    /// [`Entry::decode`] would refuse it.
    pub fn text(&self) -> Result<String> {
        #[derive(Serialize)]
        struct File<'a> {
            login: &'a Login,
        }
        let text = match self {
            Self::Login(login) => {
                toml::to_string(&File { login }).expect("strings and a bool are TOML")
            }
            Self::Removed => format!("[{TABLE}]\nremoved = true\n"),
        };
        if text.len() as u64 > MAX_BYTES {
            return Err(ConfigError::Invalid(format!(
                "the file of the login would have more than {MAX_BYTES} bytes"
            )));
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: &str = "[login]\nuser = \"svc\"\nruntime = \"claude\"\nlogin_dir = true\n";

    fn login() -> Login {
        Login {
            user: "svc".into(),
            runtime: "claude".into(),
            login_dir: true,
        }
    }

    fn decode(text: &str) -> Result<Entry> {
        Entry::decode(text.as_bytes(), Path::new("a.toml"))
    }

    fn refused(text: &str) -> String {
        let e = decode(text).unwrap_err();
        assert!(!format!("{e} {e:?}").contains("SECRETMARK"), "{e:?}");
        e.to_string()
    }

    #[test]
    fn the_text_is_as_install_writes_it_and_reads_back() {
        let active = Entry::Login(login());
        assert_eq!(active.text().unwrap(), WHOLE);
        assert_eq!(Entry::Removed.text().unwrap(), "[login]\nremoved = true\n");
        let odd = Entry::Login(Login {
            user: "a\"b\\c\n\u{e9}".into(),
            login_dir: false,
            ..login()
        });
        for entry in [active, Entry::Removed, odd] {
            assert_eq!(decode(&entry.text().unwrap()).unwrap(), entry);
        }
    }

    #[test]
    fn no_text_is_over_the_limit_of_the_decoder() {
        let of = |user: String| Entry::Login(Login { user, ..login() });
        let rest = WHOLE.len() - login().user.len();
        let most = MAX_BYTES as usize - rest;
        let full = of("x".repeat(most));
        let text = full.text().unwrap();
        assert_eq!(text.len() as u64, MAX_BYTES);
        assert_eq!(decode(&text).unwrap(), full);
        // Counted as written: an escape makes the text longer than the name.
        for user in ["x".repeat(most + 1), "\u{1}".repeat(most / 2)] {
            let e = of(user).text().unwrap_err().to_string();
            assert!(e.ends_with("more than 16384 bytes"), "{e}");
        }
    }

    #[test]
    fn removed_false_is_as_if_it_were_not_there() {
        let text = format!("{WHOLE}removed = false\n");
        assert_eq!(decode(&text).unwrap(), Entry::Login(login()));
        assert_eq!(
            refused("[login]\nremoved = false\n"),
            "[login] of a.toml: missing key `user`"
        );
    }

    #[test]
    fn removed_goes_with_no_other_key() {
        for key in [
            "user = 'SECRETMARK'",
            "runtime = 'SECRETMARK'",
            "login_dir = false",
        ] {
            assert_eq!(
                refused(&format!("[login]\nremoved = true\n{key}\n")),
                "[login] of a.toml: `removed = true` goes with no other key"
            );
        }
    }

    #[test]
    fn a_login_has_all_its_keys() {
        for key in ["user", "runtime", "login_dir"] {
            let text: String = WHOLE
                .lines()
                .filter(|line| !line.starts_with(&format!("{key} =")))
                .map(|line| format!("{line}\n"))
                .collect();
            assert_eq!(
                refused(&text),
                format!("[login] of a.toml: missing key `{key}`")
            );
        }
        for text in ["", "[other]\nuser = 'SECRETMARK'\n"] {
            assert_eq!(refused(text), "[login] of a.toml: missing key `user`");
        }
    }

    #[test]
    fn a_fault_names_the_key_and_never_the_value() {
        assert_eq!(
            refused(&format!("{WHOLE}extra = 'SECRETMARK'\n")),
            "[login] of a.toml: unknown key `extra`"
        );
        assert_eq!(
            refused("[login]\nremoved = 'SECRETMARK'\n"),
            "[login] of a.toml: a value of the wrong type, in `removed`"
        );
        assert!(refused("login = 'SECRETMARK'\n").contains("is not a table"));
        assert!(refused("[login]\nuser = 'SECRETMARK\n").starts_with("parsing a.toml: "));
    }

    #[test]
    fn the_limit_and_the_encoding() {
        let most = MAX_BYTES as usize;
        let full = format!("{WHOLE}#{}", "x".repeat(most - WHOLE.len() - 1));
        assert_eq!(full.len(), most);
        assert_eq!(decode(&full).unwrap(), Entry::Login(login()));
        assert!(refused(&format!("{full}x")).ends_with("a.toml: more than 16384 bytes"));
        let e = Entry::decode(b"[login]\nuser = '\xff'\n", Path::new("a.toml")).unwrap_err();
        assert!(e.to_string().ends_with("a.toml: not UTF-8"), "{e}");
    }
}
