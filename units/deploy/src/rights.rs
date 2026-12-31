//! What a unit may do on the hub follows its versions in use (hgl-ai#4088). The service
//! runs `install rights` on the hub's host before it orders a version, and the unit waits
//! while the hub lacks a right that this version needs.
use super::*;
use limits::Limits;
use proof::{Plan, Proof};
use service::Hosts;
use std::io::Seek;

/// Of the installer's output. No setting: a list of rights, so more than this is no answer.
const LIMIT: u64 = 1024 * 1024;
/// Of a reason in the set, in characters.
const SHOWN: usize = 400;

/// A right that a version has and the hub was not given.
#[derive(Clone, Debug, Deserialize)]
pub struct Left {
    pub unit: String,
    pub version: String,
    /// Whose right it would be: a unit, `operator` or `hub`.
    pub of: String,
    pub right: String,
    /// Whether `install apply` of this installer can give it.
    pub by_apply: bool,
}

/// What an installer did with a request.
#[derive(Clone, Debug, Default)]
pub struct Given {
    pub left_out: Vec<Left>,
    /// The versions whose files it certainly went by. Of another one `left_out` can lack
    /// rights, as the installer names none without the files.
    pub read: Set<String>,
}

#[async_trait::async_trait]
pub trait Installer: Send + Sync {
    /// `install rights` with this request. Once it returns the hub has what was given.
    async fn give(&self, request: &Value, limits: &Limits) -> Result<Given>;
}

/// The staged `hgl-ai-install`, run as this login. It has the hub's administrator key, and
/// deploy never sees that.
pub struct Program(pub PathBuf);

#[async_trait::async_trait]
impl Installer for Program {
    async fn give(&self, request: &Value, limits: &Limits) -> Result<Given> {
        ensure!(
            self.0.is_absolute(),
            "`installer` of [deploy] is no absolute path"
        );
        // A file and no pipe: an installer that does not read it holds up nobody.
        let mut input = tempfile::tempfile()?;
        serde_json::to_writer(&input, request)?;
        input.rewind()?;
        let until = tokio::time::Instant::now() + limits.rights_wait();
        let cmd = sys::Cmd::new(self.0.to_str().context("invalid `installer` of [deploy]")?)
            .args(["--json", "install", "rights"])
            .bounded_output(LIMIT)
            .exit_poll(limits.exit_poll())
            .finish_by(until.into_std());
        let out = tokio::task::spawn_blocking(move || sys::run_with_input(&cmd, input))
            .await?
            .context("cannot run `installer` of [deploy]")?;
        let given = request["files"]
            .as_object()
            .into_iter()
            .flat_map(|f| f.values());
        let given = given.filter_map(Value::as_object).flat_map(|f| f.keys());
        Ok(Given {
            left_out: answer(&out)?,
            read: given.cloned().collect(),
        })
    }
}

fn answer(out: &sys::Output) -> Result<Vec<Left>> {
    #[derive(Deserialize)]
    struct Said {
        ok: bool,
        error: Option<String>,
        left_out: Option<Vec<Left>>,
    }
    ensure!(!out.timed_out, "no end within rights_seconds");
    let said: Option<Said> = serde_json::from_str(&out.stdout).ok();
    let said = said.context("the installer gave no answer")?;
    if !said.ok || !out.ok() {
        bail!(said.error.unwrap_or_else(|| "the installer failed".into()));
    }
    said.left_out
        .context("the installer does not say what it left out")
}

/// The versions of the unit that can run on some host, now or after a roll-back, and the
/// one to order. The installer takes a right away with the last version that has it.
fn in_use(p: &Plan, hosts: &Hosts, unit: &str, version: &str) -> Set<String> {
    let records = hosts.values().filter_map(|host| host.units.get(unit));
    let installed = records.flat_map(|r| [&r.installed, &r.prior]).flatten();
    // Its host may have either one, and may not say which.
    let ended = p.ended.values().map(|f| f.op());
    let ended = ended.filter(|op| op.unit == unit);
    let ended = ended.flat_map(|op| [&op.version, &op.prior]);
    let observed = hosts.values().filter_map(|host| host.observed.get(unit));
    let observed = observed.map(|o| &o.version);
    let wanted = p.wanted.get(unit);
    let all = installed.chain(observed).chain(ended).chain(wanted);
    all.cloned().chain([version.to_owned()]).collect()
}

impl Proof<'_> {
    /// Have the hub know the unit's versions in use. An error holds the order: the hub was
    /// not asked, it lacks a right of the unit's own that this version needs, or nobody can
    /// tell. Asked for each order: an answer kept from before could outlive a right.
    pub(crate) async fn give_rights(
        &self,
        installer: &dyn Installer,
        p: &Plan,
        hosts: &Hosts,
        op: &Operation,
    ) -> Result<()> {
        let (unit, version) = (op.unit.as_str(), op.version.as_str());
        let versions = in_use(p, hosts, unit, version);
        // Without its files the installer goes by those that it holds, or else takes no
        // right of the unit away.
        let mut files = Map::new();
        for version in &versions {
            if let Some((_, found)) = self.built_files(p, unit, version).await? {
                files.insert(version, found);
            }
        }
        let request = json!({"in_use": {unit: versions}, "files": {unit: files}});
        let mut given = installer
            .give(&request, &p.limits.values)
            .await
            .map_err(|e| shown(format!("cannot give {unit} its rights on the hub: {e:#}")))?;
        // One of the operator's or of the hub's own settings holds nothing.
        let left = &mut given.left_out;
        left.retain(|l| l.unit == unit && l.of == unit && l.version == version);
        if !left.is_empty() {
            let way = match left.iter().all(|l| l.by_apply) {
                true => "run install apply",
                false => "run install apply of an installer that knows them",
            };
            let rights: Vec<_> = left.iter().map(|l| l.right.as_str()).collect();
            return Err(shown(format!(
                "the hub lacks rights of {unit}, {way}: {}",
                rights.join(", ")
            )));
        }
        // Also what the host has or kept: a unit can have left its settings meanwhile, and
        // a right of this version with it.
        ensure!(
            given.read.contains(version),
            "no build record has the files of {unit} {version}, so nobody knows its rights on the hub"
        );
        Ok(())
    }
}

fn shown(why: String) -> anyhow::Error {
    anyhow::Error::msg(why.chars().take(SHOWN).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(code: i32, stdout: &str) -> Result<Vec<Left>> {
        answer(&sys::Output {
            code: Some(code),
            stdout: stdout.into(),
            ..Default::default()
        })
    }

    /// The installer takes a right away with the last version that has it.
    #[test]
    fn a_version_that_another_host_only_observes_keeps_its_rights() {
        let observed = Observed {
            version: "3".repeat(40),
            place: "program hgl-ai-roles".into(),
        };
        let host = Host {
            observed: Map::from([("roles".into(), observed)]),
            ..Default::default()
        };
        let hosts = Hosts::from([("demo".into(), host)]);
        let used = |unit: &str| in_use(&Plan::default(), &hosts, unit, "new");
        assert_eq!(used("roles"), Set::from(["3".repeat(40), "new".into()]));
        assert_eq!(used("bridge"), Set::from(["new".into()]));
    }

    // As units/install prints them.
    #[test]
    fn only_a_whole_answer_of_the_installer_counts() {
        let left = r#"{"ok":true,"messages":["said"],"left_out":[{"unit":"bridge",
            "version":"1111111111111111111111111111111111111111","of":"operator",
            "right":"sending req.bridge.stop","by_apply":true}]}"#;
        let left = said(0, left).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].of.as_str(), left[0].by_apply), ("operator", true));
        assert!(
            said(0, r#"{"ok":true,"messages":[],"left_out":[]}"#)
                .unwrap()
                .is_empty()
        );
        for (code, text, why) in [
            (1, r#"{"ok":false,"error":"busy"}"#, "busy"),
            (1, r#"{"ok":true,"left_out":[]}"#, "the installer failed"),
            (0, r#"{"ok":true,"messages":[]}"#, "does not say"),
            (0, r#"{"ok":true,"left_o"#, "no answer"),
            (0, "", "no answer"),
        ] {
            let error = said(code, text).unwrap_err().to_string();
            assert!(error.contains(why), "{text}: {error}");
        }
        let late = sys::Output {
            timed_out: true,
            ..Default::default()
        };
        let error = answer(&late).unwrap_err().to_string();
        assert!(error.contains("rights_seconds"), "{error}");
    }
}
