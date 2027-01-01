//! How many files this process may have open (hgl-ai#7997). A service gets a soft limit of 256
//! from launchd, which its connections, locks and children soon use up. So each service raises
//! its own as it starts, and health has the limit in force.

use crate::way::Check;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const NAME: &str = "open-files";

/// Why the limit could not be raised, where it could not.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone)]
pub(super) struct OpenFiles(Option<String>);

/// No such limit is known here.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Clone)]
pub(super) struct OpenFiles;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl OpenFiles {
    /// Raise the soft limit to [`nofile::SERVICE`](crate::nofile::SERVICE), or to what the host
    /// allows where that is less. One that is higher stays. A failure ends nothing.
    pub(super) fn raise() -> Self {
        use crate::nofile;
        let raised = nofile::limits().and_then(|now| nofile::raise_to(now, nofile::SERVICE));
        Self(match raised {
            Ok(Some(limit)) => {
                tracing::info!(limit, "the limit on open files is raised");
                None
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("the limit on open files could not be raised: {e}");
                Some(e.to_string())
            }
        })
    }

    pub(super) fn check(&self) -> Option<Check> {
        Some(self.of(crate::nofile::in_force()))
    }

    fn of(&self, limit: std::io::Result<libc::rlim_t>) -> Check {
        let (known, limit) = match limit {
            Ok(libc::RLIM_INFINITY) => (true, "no limit on open files".to_owned()),
            Ok(limit) => (true, format!("at most {limit} open files")),
            Err(e) => (false, format!("the limit on open files is not known: {e}")),
        };
        match &self.0 {
            Some(why) => Check::warn(
                NAME,
                format!("{limit}; it could not be raised: {why}"),
                "raise the soft limit on open files where the service is defined, and restart it",
            ),
            None if known => Check::ok(NAME, limit),
            None => Check::warn(
                NAME,
                limit,
                "ask again; if it stays, see why this host refuses getrlimit",
            ),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl OpenFiles {
    pub(super) fn raise() -> Self {
        Self
    }

    pub(super) fn check(&self) -> Option<Check> {
        None
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::way::Level;

    #[test]
    fn health_has_the_limit_in_force_and_warns_where_the_raise_or_the_read_failed() {
        let check = OpenFiles(None).of(Ok(65_536));
        assert_eq!((check.name.as_str(), check.level), (NAME, Level::Ok));
        assert_eq!(check.detail, "at most 65536 open files");
        let check = OpenFiles(None).of(Ok(libc::RLIM_INFINITY));
        assert_eq!(check.detail, "no limit on open files");

        let check = OpenFiles(Some("not permitted".into())).of(Ok(256));
        assert_eq!(check.level, Level::Warn);
        assert_eq!(
            check.detail,
            "at most 256 open files; it could not be raised: not permitted"
        );

        let unread = std::io::Error::from_raw_os_error(libc::EPERM);
        let check = OpenFiles(None).of(Err(unread));
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("is not known"), "{check:?}");
    }
}
