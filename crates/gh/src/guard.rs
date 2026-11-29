//! The one way a landing writes (hgl-ai#241, r5's second round): every durable write
//! (the landing record, `landed.log`, `main`, the `landed` notes) and every GitHub write
//! (update-branch, the merge request, the comment, the pin tree, commit, branch and pull
//! request) goes through a [`Guard`], which confirms the landing lock ours and reads the
//! hold again right before it. A lost lease is [`Error::LeaseLost`], an active hold
//! [`Error::Held`]; either way nothing is written. A source test
//! ([`tests::no_landing_write_bypasses_the_guard`]) keeps the landing modules free of
//! direct writes.

use hgl_ai_bus::Bus;
use hgl_ai_proto::Note;
use serde_json::Value;

use crate::exec::{self, Gh, Output};
use crate::intent::Change;
use crate::lock::LandLock;
use crate::{Error, Result, progress, store};

/// The landing's hub and its lock, if any: what each write is checked against.
#[derive(Clone, Copy)]
pub struct Guard<'a> {
    bus: Option<&'a Bus>,
    lock: Option<&'a LandLock>,
}

impl<'a> Guard<'a> {
    /// A guard over `bus` (the hold) and `lock` (the lease). Without the hub nothing is
    /// read (a dry run); without a lock no lease is confirmed (a write outside a landing,
    /// such as the pin pull request's branch, which the hold still stops).
    pub fn new(bus: Option<&'a Bus>, lock: Option<&'a LandLock>) -> Guard<'a> {
        Guard { bus, lock }
    }

    pub fn bus(&self) -> Option<&'a Bus> {
        self.bus
    }

    /// Right before the write `before`: the lease confirmed ours, then the hold read.
    pub async fn check(&self, before: &str) -> Result<()> {
        if let Some(l) = self.lock {
            l.confirm(before).await?;
        }
        if let Some(b) = self.bus
            && let Some(until) = crate::intent::hold_now(b).await?
        {
            return Err(Error::Held {
                until,
                before: before.to_string(),
            });
        }
        Ok(())
    }

    fn hub(&self, what: &str) -> Result<&'a Bus> {
        self.bus
            .ok_or_else(|| Error::Invalid(format!("{what}: no hub to write to")))
    }

    /// The landing record changed by `c`, only at `rev` (the revision the change was
    /// decided on). Returns the revision after it (0: absent).
    pub async fn record(&self, repo: &str, number: u64, c: &Change, rev: u64) -> Result<u64> {
        let key = progress::key(repo, number);
        match c {
            Change::Keep => Ok(rev),
            Change::Write(p) => {
                let b = self.hub(&key)?;
                self.check(&format!("writing {key}")).await?;
                progress::write(b, repo, number, p, rev).await
            }
            Change::Delete => {
                let b = self.hub(&key)?;
                self.check(&format!("deleting {key}")).await?;
                progress::delete(b, repo, number, rev).await.map(|()| 0)
            }
        }
    }

    /// `key` set to `value` (a fresh reading, the newest wins: `main`).
    pub async fn put_latest(&self, key: &str, value: &str) -> Result<u64> {
        let b = self.hub(key)?;
        self.check(&format!("writing {key}")).await?;
        store::put_latest(b, key, value).await
    }

    /// A line appended to `key`, trimmed to its newest `keep` (`landed.log`).
    pub async fn append_bounded(&self, key: &str, line: &str, keep: usize) -> Result<()> {
        let b = self.hub(key)?;
        self.check(&format!("writing {key}")).await?;
        store::append_bounded(b, key, line, keep).await
    }

    /// A note sent (`landed`).
    pub async fn send_note(&self, n: &Note) -> Result<()> {
        let b = self.hub("a note")?;
        self.check(&format!("sending {} to {}", n.kind, n.recipient))
            .await?;
        b.send(n).await?;
        Ok(())
    }

    /// [`exec::write`], checked.
    pub async fn gh_write<G: Gh>(
        &self,
        gh: &G,
        method: &str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value> {
        self.check(&format!("{method} {path}")).await?;
        exec::write(gh, method, path, fields).await
    }

    /// [`exec::write_json`], checked.
    pub async fn gh_write_json<G: Gh>(
        &self,
        gh: &G,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value> {
        self.check(&format!("{method} {path}")).await?;
        exec::write_json(gh, method, path, body).await
    }

    /// [`exec::send_json`], checked: the run as it was, a failed one included.
    pub(crate) async fn gh_send_json<G: Gh>(
        &self,
        gh: &G,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Result<std::result::Result<(Output, String), Error>> {
        self.check(&format!("{method} {path}")).await?;
        Ok(exec::send_json(gh, method, path, body).await)
    }
}

#[cfg(test)]
mod tests {
    /// The landing modules, as compiled (their test modules left out).
    const SOURCES: &[(&str, &str)] = &[
        ("land.rs", include_str!("land.rs")),
        ("gate.rs", include_str!("gate.rs")),
        ("gate/carry.rs", include_str!("gate/carry.rs")),
        ("pins.rs", include_str!("pins.rs")),
        ("merge.rs", include_str!("merge.rs")),
        ("intent.rs", include_str!("intent.rs")),
        ("landing.rs", include_str!("landing.rs")),
        ("progress.rs", include_str!("progress.rs")),
    ];

    /// Calls that write the hub or GitHub directly.
    const WRITES: &[&str] = &[
        "exec::write(",
        "exec::write_json(",
        "exec::send_json(",
        "store::put_latest(",
        "store::append_bounded(",
        "store::clear_if(",
        "progress::write(",
        "progress::delete(",
        ".send(&",
        ".state_put(",
        ".state_update(",
        ".state_create(",
        ".state_del(",
        ".append_line(",
        ".purge(",
    ];

    /// The lines of `src` as built outside tests: before its test module, without
    /// comments and without `#[cfg(test)]` items (an item at the margin to its closing
    /// `}` or `;`, a statement inside a body to the end of its line).
    fn compiled(src: &str) -> Vec<(usize, &str)> {
        let mut out = Vec::new();
        let mut skip: Option<&str> = None;
        let mut lines = src.lines().enumerate().peekable();
        while let Some((n, line)) = lines.next() {
            if line == "mod tests {" {
                break;
            }
            if let Some(end) = skip {
                if line == end || (end == ";" && line.ends_with(';')) {
                    skip = None;
                }
                continue;
            }
            let t = line.trim_start();
            if t.starts_with("#[cfg(test)]") {
                if line.starts_with('#') {
                    let one = lines.peek().is_some_and(|(_, l)| l.ends_with(';'));
                    skip = Some(if one { ";" } else { "}" });
                } else {
                    lines.next();
                }
                continue;
            }
            if !t.starts_with("//") {
                out.push((n, line));
            }
        }
        out
    }

    /// r5's second round on #241 (the controller's (a)): no landing write outside the
    /// guard. The record's own writes (`progress::write`, `delete`) are only the guard's
    /// to call; their bodies are the one place the record key is changed.
    #[test]
    fn no_landing_write_bypasses_the_guard() {
        let mut found = Vec::new();
        for (name, src) in SOURCES {
            for (n, line) in compiled(src) {
                let allowed =
                    *name == "progress.rs" && line.contains(".state_update(&key(repo, pr)");
                if !allowed && WRITES.iter().any(|w| line.contains(w)) {
                    found.push(format!("{name}:{}: {}", n + 1, line.trim()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "writes outside the guard:\n{}",
            found.join("\n")
        );
    }

    /// The scan sees a write: a guard against the test passing on nothing.
    #[test]
    fn the_scan_finds_a_direct_write() {
        let src = "#[cfg(test)]\nfn t() {\n    exec::write(a);\n}\nfn f() {\n    #[cfg(test)]\n    fault();\n    exec::write(gh, \"PUT\", &p, &[]).await?;\n}\n";
        let hits: Vec<usize> = compiled(src)
            .into_iter()
            .filter(|(_, l)| WRITES.iter().any(|w| l.contains(w)))
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            hits,
            [7],
            "the test helper's write is left out, the real one found"
        );
    }
}
