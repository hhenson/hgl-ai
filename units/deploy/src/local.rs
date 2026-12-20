//! The four verbs of the privileged helper. Each configured unit has its
//! own executable, private stage and A/B journal. No message supplies a path.
use super::*;
use base64::Engine;
use slots::{Selection, Slot};
use std::{fs::File, io::Write, path::Path, time::Duration};
use tokio::{process::Command, time::Instant};

const LIMIT: u64 = 128 * 1024;

#[derive(Deserialize)]
pub struct Config {
    pub platform: String,
    pub units: Map<String, Local>,
    pub reboot: PathBuf,
    pub lock: PathBuf,
}
#[derive(Deserialize)]
pub struct Local {
    pub helper: PathBuf,
    pub stage: PathBuf,
    pub binary: PathBuf,
    pub artifact: String,
    pub service: bool,
    #[serde(skip)]
    pub(crate) host_file: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub version: String,
    pub build: String,
}
impl Image {
    pub fn stamp(&self) -> String {
        format!("{}.{}", self.version, self.build)
    }
    pub fn parse(s: &str) -> Result<Self> {
        let (version, build) = s.split_once('.').context("missing build")?;
        ensure!(
            hgl_ai_kit::hub::is_head(version) && build_id(build),
            "invalid helper commit"
        );
        Ok(Self {
            version: version.into(),
            build: build.into(),
        })
    }
}
#[derive(Clone, Debug)]
pub enum Inspection {
    Complete {
        installed: Image,
        previous: Option<Image>,
    },
    Incomplete {
        candidate: Image,
        prior: Image,
    },
}
fn receipt(line: &str, verb: &str) -> Result<(Image, Image)> {
    let Some((a, b)) = line
        .strip_prefix(verb)
        .and_then(|s| s.strip_prefix(' '))
        .and_then(|s| s.split_once(" over "))
    else {
        bail!("missing helper receipt");
    };

    Ok((Image::parse(a)?, Image::parse(b)?))
}
fn parse(out: &str) -> Result<Inspection> {
    let mut lines = out.lines();
    let first = lines.next().context("empty helper receipt")?;
    if first.starts_with("install ") || first.starts_with("rollback ") {
        let (candidate, prior) = if first.starts_with("rollback ") {
            let (p, c) = receipt(first, "rollback")?;
            (c, p)
        } else {
            receipt(first, "install")?
        };
        ensure!(lines.next().is_none(), "extra receipt");
        return Ok(Inspection::Incomplete { candidate, prior });
    }
    let installed = Image::parse(
        first
            .strip_prefix("installed ")
            .context("invalid installed stamp")?,
    )?;
    let previous = match lines.next().and_then(|s| s.strip_prefix("previous ")) {
        Some("none") => None,
        Some(s) => Some(Image::parse(s)?),
        None => bail!("invalid previous stamp"),
    };
    ensure!(lines.next().is_none(), "extra receipt");
    Ok(Inspection::Complete {
        installed,
        previous,
    })
}

#[async_trait::async_trait]
pub trait Helper: Send + Sync {
    async fn inspect(&self) -> Result<Inspection>;
    async fn inspect_before(&self, _deadline: Instant) -> Result<Inspection> {
        self.inspect().await
    }
    async fn check(&self, h: &dyn Hub, build: &Value, main: &Image, base: &Image) -> Result<()>;
    async fn install(&self) -> Result<()>;
    async fn rollback(&self) -> Result<()>;
    async fn hand_over(&self) -> Result<()>;
    async fn settle(&self, success: bool) -> Result<()>;
    async fn command_health(&self) -> Result<Value>;
    fn install_in_flight(&self) -> Result<bool> {
        Ok(false)
    }
}

async fn invoke(
    path: &Path,
    verb: &str,
    reservation: Option<File>,
    until: Instant,
) -> Result<String> {
    ensure!(path.is_absolute(), "helper must be absolute");
    let mut cmd = sys::Cmd::new("/usr/bin/sudo").args([
        "-n",
        "--",
        path.to_str().context("invalid helper path")?,
    ]);
    if matches!(verb, "status" | "check") {
        cmd = cmd.arg("--supervised");
    }
    if verb == "install" {
        cmd = cmd.arg("--reserved");
    }
    let cmd = cmd
        .arg(verb)
        .bounded_output(LIMIT)
        .finish_by(until.into_std());
    let out = tokio::task::spawn_blocking(move || match reservation {
        Some(file) => sys::run_reserved(&cmd, file),
        None => sys::run_command(&cmd),
    })
    .await??;
    supervised(verb, out)
}

fn supervised(verb: &str, out: sys::Output) -> Result<String> {
    ensure!(
        out.ok() && !out.stdout_invalid && !out.timed_out && out.stdout.len() < LIMIT as usize,
        "deploy command failed"
    );
    if matches!(verb, "status" | "check") {
        ensure!(
            out.stderr.lines().any(|s| s == "deploy: supervised"),
            "missing deployment supervisor"
        );
    }
    Ok(out.stdout)
}

impl Local {
    async fn helper(&self, verb: &str) -> Result<String> {
        invoke(
            &self.helper,
            verb,
            None,
            Instant::now() + Duration::from_secs(600),
        )
        .await
    }
    pub async fn verify_helper(&self) -> Result<()> {
        ensure!(
            matches!(self.inspect().await?, Inspection::Complete { .. }),
            "incomplete helper"
        );
        Ok(())
    }
    async fn selection(&self) -> Result<Selection> {
        Selection::parse(&self.helper("selection").await?).context("invalid slot journal")
    }

    // Fetch exactly the configured program from the artifact list. An
    // independent receipt below binds its private copy to the streamed bytes.
    async fn snapshot(&self, h: &dyn Hub, build: &Value, main: &Image) -> Result<String> {
        ensure!(
            build["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|s| s["status"] == "pass"
                    && s["artifacts"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!(self.artifact)))),
            "missing program artifact"
        );
        let mut file = tempfile::NamedTempFile::new_in(&self.stage)?;
        let mut offset = 0;
        let mut size = None;
        let mut hash = Sha256::new();
        loop {
            let body = json!({"id":main.build,"step":self.artifact,"bytes":format!("{offset}-{}",offset+65536)});
            let reply = ask(h, Draft::new("req.builder.artifact", body)).await?;
            let n = reply["size"].as_u64().context("missing artifact size")?;
            ensure!(
                (1..=512 * 1024 * 1024).contains(&n)
                    && *size.get_or_insert(n) == n
                    && reply["mode"].as_u64().is_some_and(|m| m & 0o111 != 0),
                "invalid artifact"
            );
            let data = base64::engine::general_purpose::STANDARD.decode(string(&reply["data"]))?;
            ensure!(
                data.len() as u64 == (n - offset).min(65536),
                "incomplete artifact"
            );
            hash.update(&data);
            file.write_all(&data)?;
            offset += data.len() as u64;
            if offset == n {
                break;
            }
        }
        file.as_file().sync_all()?;
        file.persist(self.stage.join("program"))?;
        let mut ticket = tempfile::NamedTempFile::new_in(&self.stage)?;
        writeln!(ticket, "{}", main.stamp())?;
        ticket.persist(self.stage.join("commit"))?;
        Ok(hex::encode(hash.finalize()))
    }
}

#[async_trait::async_trait]
impl Helper for Local {
    async fn inspect(&self) -> Result<Inspection> {
        self.inspect_before(Instant::now() + Duration::from_secs(15))
            .await
    }
    async fn inspect_before(&self, deadline: Instant) -> Result<Inspection> {
        let s = invoke(
            &self.helper,
            "status",
            None,
            deadline.min(Instant::now() + Duration::from_secs(15)),
        )
        .await?;
        parse(&s)
    }
    async fn check(&self, h: &dyn Hub, build: &Value, main: &Image, base: &Image) -> Result<()> {
        if self.service {
            ensure!(
                matches!(self.selection().await?, Selection::Active(_)),
                "standby busy"
            );
        }
        let hash = self.snapshot(h, build, main).await?;
        let out = self.helper("check").await?;
        let mut lines = out.lines();
        ensure!(
            lines.next() == Some(hash.as_str())
                && receipt(lines.next().unwrap_or_default(), "checked")?
                    == (main.clone(), base.clone())
                && lines.next().is_none(),
            "check refused"
        );
        Ok(())
    }
    async fn install(&self) -> Result<()> {
        let reservation = File::open(&self.binary)?;
        reservation.try_lock()?;
        invoke(
            &self.helper,
            "install",
            Some(reservation),
            Instant::now() + Duration::from_secs(600),
        )
        .await?;
        Ok(())
    }
    fn install_in_flight(&self) -> Result<bool> {
        let file = File::open(&self.binary)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
    async fn rollback(&self) -> Result<()> {
        self.helper("rollback").await?;
        Ok(())
    }
    async fn hand_over(&self) -> Result<()> {
        if !self.service {
            return Ok(());
        }
        match self.selection().await? {
            Selection::Active(slot) => {
                self.helper(match slot.other() {
                    Slot::A => "start-a",
                    Slot::B => "start-b",
                })
                .await?;
            }
            Selection::Starting(_) | Selection::Switching(_) => {}
            Selection::Legacy => bail!("unpaired service"),
        }
        Ok(())
    }
    async fn settle(&self, success: bool) -> Result<()> {
        if self.service {
            self.helper(if success { "drain" } else { "abandon" })
                .await?;
        }
        Ok(())
    }
    async fn command_health(&self) -> Result<Value> {
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            Command::new(&self.binary)
                .args(["--json", "health"])
                .env_clear()
                .env(hgl_ai_kit::settings::HOST_FILE_ENV, &self.host_file)
                .envs(
                    ["HOME", "XDG_CONFIG_HOME", "PATH"]
                        .into_iter()
                        .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
                )
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            out.status.success() && out.stdout.len() < LIMIT as usize,
            "command health failed"
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

pub async fn reboot(path: &Path) -> Result<()> {
    invoke(
        path,
        "reboot",
        None,
        Instant::now() + Duration::from_secs(30),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "1111111111111111111111111111111111111111.20261218-160000-000000";
    const B: &str = "2222222222222222222222222222222222222222.20261218-160001-000001";
    fn status(text: String) -> sys::Output {
        sys::Output {
            stdout: text,
            code: Some(0),
            stderr: "deploy: supervised\n".into(),
            ..Default::default()
        }
    }
    #[test]
    fn rollout_only_accepts_a_supervised_clean_status_and_never_repairs() {
        let text = format!("installed {A}\nprevious {B}\n");
        assert!(matches!(
            parse(&supervised("status", status(text.clone())).unwrap()),
            Ok(Inspection::Complete { .. })
        ));
        assert!(parse(&format!("{text}installed {B}")).is_err());
        assert!(parse(&format!("installed {A}\n")).is_err());
        let mut bad = status(text);
        bad.timed_out = true;
        assert!(supervised("status", bad).is_err());
    }
    #[test]
    fn unguarded_helper_status_cannot_authorize_recovery() {
        let mut out = status(format!("install {A} over {B}"));
        out.stderr.clear();
        assert!(supervised("status", out).is_err());
        for text in [
            format!("install {A} over {B}"),
            format!("rollback {B} over {A}"),
        ] {
            let Inspection::Incomplete { candidate, prior } = parse(&text).unwrap() else {
                panic!()
            };
            assert_eq!(candidate.stamp(), A);
            assert_eq!(prior.stamp(), B);
        }
    }
}
