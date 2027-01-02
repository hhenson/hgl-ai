//! Two processes of a unit on one host during a roll: who takes work in `dir` is the
//! holder of `<name>.lock`, and the other waits for it, up and healthy
//! ([`Service::standby`](crate::Service::standby)).

use std::io;
use std::path::{Path, PathBuf};

pub mod live;
pub mod lock;

pub use lock::FileLock;

/// Whether this process takes work.
#[must_use]
pub enum Post {
    /// It does, for as long as it keeps the lock.
    Serving(FileLock),
    /// Another process does.
    Standby(Waiting),
}

/// The post that another process has.
#[must_use]
pub struct Waiting(PathBuf);

/// Take the post `name` in `dir`, where no other process has it.
pub fn post(dir: &Path, name: &str) -> io::Result<Post> {
    let path = dir.join(format!("{name}.lock"));
    Ok(match FileLock::try_lock(&path)? {
        Some(lock) => Post::Serving(lock),
        None => Post::Standby(Waiting(path)),
    })
}

impl Waiting {
    /// Wait until the other process lets the post go, and take it. Dropped, it takes nothing.
    pub async fn taken(self) -> io::Result<FileLock> {
        FileLock::wait(self.0).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;

    #[tokio::test]
    async fn the_second_is_a_standby_until_the_first_lets_the_post_go() {
        let dir = OwnedDir::new("kit-post").unwrap();
        let Post::Serving(first) = post(dir.path(), "worker").unwrap() else {
            panic!("the post is free")
        };
        assert!(!FileLock::is_free(&dir.path().join("worker.lock")).unwrap());
        let Post::Standby(waiting) = post(dir.path(), "worker").unwrap() else {
            panic!("the first has the post")
        };
        assert!(matches!(
            post(dir.path(), "other").unwrap(),
            Post::Serving(_)
        ));
        let mut taken = Box::pin(waiting.taken());
        assert!(futures::poll!(&mut taken).is_pending());
        drop(first);
        let _second = taken.await.unwrap();
        assert!(matches!(
            post(dir.path(), "worker").unwrap(),
            Post::Standby(_)
        ));
    }
}
