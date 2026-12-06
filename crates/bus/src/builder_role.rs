//! The `builder` hub role, as the hub decides it: a probe write of both gate verdict
//! copies (docs/build.md BUILD-15). A lane serves only with a hub user that passes it
//! (BUILD-16); `hgl-ai doctor` runs the same probe.

use super::{Bus, BusError, Result};

impl Bus {
    /// Why this connection's hub user may not write the gate verdicts (`HGL_VERDICTS` and
    /// the legacy copy in `HGL_STATE`); `None` when it may. Probes with a disposable key
    /// outside every repository, deleted again. A shared token passes; for a role
    /// credential the hub decides. `Err`: the probe could not tell.
    pub async fn verdict_write_denial(&self, host: &str) -> Result<Option<String>> {
        let key = format!("verdict._probe.0.{host}");
        let result = async {
            self.verdict_put(&key, "probe").await?;
            self.verdict_del(&key).await?;
            self.state_put(&key, "probe").await?;
            self.state_del(&key).await
        }
        .await;
        probe_denial(result, &key)
    }
}

fn probe_denial(result: Result<()>, key: &str) -> Result<Option<String>> {
    match result {
        Ok(()) => Ok(None),
        Err(BusError::Denied { subject, .. }) => {
            // Use the subject of the refused operation, including the role-account
            // prefix if present. Report the grant without the host-specific probe key.
            let grant = match subject.strip_suffix(key) {
                Some(prefix) if prefix.ends_with("$KV.HGL_STATE.") => format!("{prefix}verdict.>"),
                Some(prefix) => format!("{prefix}>"),
                None => subject, // STREAM.INFO when opening the bucket was denied.
            };
            Ok(Some(format!(
                "verdict write probe denied: missing publish permission for {grant}. \
                 A builder serves only as a `builder` hub user (docs/build.md BUILD-16): \
                 point [builder] credential at one (`hgl-ai server user add <host>-builder \
                 --role builder` on the hub), or rerun `hgl-ai server install` on the hub to \
                 refresh its grants; then restart the builder"
            )))
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_denied_probe_names_the_failed_grant_and_recovery() {
        let key = "verdict._probe.0.private-host";
        for (subject, grant) in [
            (format!("$KV.HGL_VERDICTS.{key}"), "$KV.HGL_VERDICTS.>"),
            (
                format!("JS.HUB.API.$KV.HGL_STATE.{key}"),
                "JS.HUB.API.$KV.HGL_STATE.verdict.>",
            ),
            (
                "JS.HUB.API.STREAM.INFO.KV_HGL_VERDICTS".into(),
                "JS.HUB.API.STREAM.INFO.KV_HGL_VERDICTS",
            ),
        ] {
            let refused = BusError::Denied {
                subject,
                who: "credential metadata\n".repeat(4096),
            };
            let reason = probe_denial(Err(refused), key).unwrap().unwrap();
            assert!(
                reason.contains(grant)
                    && reason.contains("--role builder")
                    && reason.contains("hgl-ai server install"),
                "{reason}"
            );
            assert!(!reason.contains("private-host") && !reason.contains("credential metadata"));
        }
        assert!(probe_denial(Ok(()), key).unwrap().is_none());
        assert!(probe_denial(Err(BusError::Nats("timeout".into())), key).is_err());
    }
}
