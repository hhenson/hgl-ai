//! The Codex half of the nine seat commands and health. The kit's adaptor frame owns
//! dispatch, request validation and JSON output.

use std::ffi::OsStr;
use std::io::BufRead;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::{Path, PathBuf};

use hgl_ai_kit::command::Ctx;
use hgl_ai_kit::way::Check;
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, fstat, openat, statat};
use rustix::io::Errno;
use serde_json::{Value, json};

use crate::codex::auth::{self, Renewal, Status};
use crate::codex::session::{self, Ending, Level};
use crate::codex::{Config, RUNTIME, UNIT, VARIABLE, login, run};

use hgl_ai_kit::adaptor::binding::{Binding, account_ok, model_ok};
use hgl_ai_kit::adaptor::frame::{LoginInput, NotInstalled, Refusal, Vendor, refuse, tags_ok};
use hgl_ai_kit::adaptor::login::{
    LoginError, Logins, binding_dir, canonical_or_missing, plain_absolute,
};
use hgl_ai_kit::adaptor::proc;

/// The levels of a handover that this adaptor's own tests prove on the real CLI, each
/// for a pair of models: none until #2450 probes them.
pub const PROVEN: &[(&str, &str, &str)] = &[];

#[derive(Default)]
pub struct SeatCodex {
    #[cfg(feature = "integration")]
    stand_in: Option<crate::codex::Settings>,
}

impl SeatCodex {
    #[cfg(feature = "integration")]
    pub fn stand_in(program: &Path, logins: &Path) -> Self {
        Self {
            stand_in: Some(crate::codex::Settings {
                program: Some(program.to_str().unwrap().to_owned()),
                logins: Some(logins.to_str().unwrap().to_owned()),
                host: Some("test-host".into()),
                ..Default::default()
            }),
        }
    }

    fn config_by(
        &self,
        host_file: Option<&Path>,
        ctx: &Ctx,
        load: impl FnOnce(&Path, &Ctx) -> anyhow::Result<Config>,
    ) -> anyhow::Result<Config> {
        #[cfg(feature = "integration")]
        if let Some(settings) = &self.stand_in {
            return Config::resolve(settings, ctx);
        }
        let host = match host_file {
            Some(p) => p.to_path_buf(),
            None => hgl_ai_kit::settings::host_file_from(|k| ctx.env.get(OsStr::new(k)).cloned())?,
        };
        load(&host, ctx)
    }
}

impl Vendor for SeatCodex {
    const RUNTIME: &'static str = RUNTIME;
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PROVEN: &[(&str, &str, &str)] = PROVEN;
    type Config = Config;
    type Args = run::Args;
    type Ready = run::Ready;

    fn load(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        self.config_by(host_file, ctx, Config::load)
    }

    fn look(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        self.config_by(host_file, ctx, Config::look)
    }

    fn version(&self, cfg: &Self::Config) -> Result<String, NotInstalled> {
        match runtime(crate::codex::version(cfg)) {
            Ok(result) => result,
            Err(e) => Err(NotInstalled {
                not_installed: false,
                why: format!("the runtime: {e}"),
            }),
        }
    }

    fn parse_run(&self, args: &[String]) -> Result<Self::Args, String> {
        run::Args::parse(args).map_err(|e| e.0)
    }

    fn check_run(&self, cfg: &Self::Config, args: Self::Args) -> Result<Self::Ready, String> {
        run::check(cfg, &args)
    }

    fn prompt(
        &self,
        cfg: &Self::Config,
        _ready: &Self::Ready,
        input: &mut dyn BufRead,
    ) -> Result<Vec<u8>, String> {
        run::read_prompt(input, cfg.max_prompt, cfg.max_prompt_chars)
    }

    fn turn(
        &self,
        cfg: &Self::Config,
        ready: &Self::Ready,
        prompt: &[u8],
        line: &mut dyn FnMut(&Value),
    ) -> (bool, Value) {
        match runtime(run::run(cfg, ready, prompt, line)) {
            Ok(outcome) => outcome,
            Err(e) => {
                let why = format!("the runtime: {e}");
                let mut value = run::cannot_start(&why);
                value["error"] = why.chars().take(500).collect::<String>().into();
                (false, value)
            }
        }
    }

    fn sign_in(
        &self,
        cfg: &Self::Config,
        account: &str,
        by: &str,
        _input: &LoginInput,
        line: &mut dyn FnMut(&Value),
    ) -> Result<Value, Refusal> {
        runtime(async {
            let give_up = login::deadline(cfg);
            login::login(cfg, account, by, give_up, line).await
        })
        .map_err(|e| Refusal {
            code: None,
            error: format!("the runtime: {e}"),
        })?
    }

    fn usage(&self, cfg: &Self::Config, account: &str) -> anyhow::Result<Value> {
        usage_of(cfg, account)
    }

    fn export(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
        export(cfg, req)
    }

    fn import(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
        import(cfg, req)
    }

    fn place(&self, cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value> {
        where_(cfg, account, binding)
    }

    fn forget(
        &self,
        cfg: &Self::Config,
        account: &str,
        binding: &Binding,
    ) -> anyhow::Result<Value> {
        forget(cfg, account, binding)
    }

    fn checks(&self, cfg: anyhow::Result<Self::Config>) -> Vec<Check> {
        checks(cfg)
    }
}

fn runtime<T>(f: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(f))
}

/// The login of `account`, checked; a missing one has `missing`'s code.
fn login_of(cfg: &Config, account: &str, missing: Option<&'static str>) -> anyhow::Result<PathBuf> {
    cfg.logins.checked(account).map_err(|e| match e {
        LoginError::Missing(_) => refuse(missing, format!("no login for the account {account}")),
        e => refuse(None, format!("the login of {account}: {e}")),
    })
}

fn binding_of(req: &Value) -> anyhow::Result<Binding> {
    Binding::from_value(&req["binding"]).map_err(|e| refuse(None, e))
}

fn str_of<'a>(req: &'a Value, k: &str) -> &'a str {
    req[k].as_str().unwrap_or_default()
}

fn usage_of(cfg: &Config, account: &str) -> anyhow::Result<Value> {
    let login = login_of(cfg, account, Some("no-login"))?;
    // The bridge calls this at its own interval, for a signed-out login too.
    expire(cfg, &login, chrono::Utc::now());
    let read_credentials =
        || auth::credentials(&login).map_err(|e| refuse(None, format!("reading auth.json: {e}")));
    let signed_out = || {
        refuse(
            Some("not-signed-in"),
            format!("the login {account} is not signed in"),
        )
    };
    let Some(before) = read_credentials()? else {
        if let Err(e) = auth::sync_refreshed(&login) {
            tracing::warn!("clearing signed-out binding credentials: {e}");
        }
        return Err(signed_out());
    };
    let result = match runtime(crate::codex::usage::collect(cfg, &login, account))? {
        Ok(record) => Ok(serde_json::to_value(record)?),
        Err(why) => Err(refuse(None, why)),
    };
    let after = read_credentials()?;
    if after.as_deref() != Some(before.as_slice()) {
        if let Err(e) = auth::sync_refreshed(&login) {
            tracing::warn!("syncing refreshed binding credentials: {e}");
        }
    } else if let Err(e) = auth::retry_pending(&login) {
        tracing::warn!("retrying pending binding credentials: {e}");
    }
    if after.is_none() {
        return Err(signed_out());
    }
    result
}

/// Delete the transcripts of ended tasks whose time is up; nothing waits for it.
fn expire(cfg: &Config, login: &Path, now: chrono::DateTime<chrono::Utc>) {
    let keep = &cfg.keep_transcripts;
    if let Some(why) = &keep.unsure {
        tracing::warn!("no old transcript is deleted: {why}");
        return;
    }
    if let Some(time) = keep.time
        && let Err(e) = session::expire(login, time, now)
    {
        tracing::warn!("deleting the old transcripts: {e}");
    }
}

fn export(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let account = str_of(req, "account");
    let b = binding_of(req)?;
    let login = login_of(cfg, account, Some("no-session"))?;
    let out = Path::new(str_of(req, "out"));
    let e = session::export(&login, &b, str_of(req, "session"), out)
        .map_err(|r| refuse(r.code, r.error))?;
    Ok(json!({
        "tags": {
            "runtime": RUNTIME,
            "runtime_version": e.runtime_version,
            "model": e.tag.model,
            "account": account,
        },
        "bytes": e.bytes,
        "sha256": e.sha256,
    }))
}

fn import(cfg: &Config, req: &Value) -> anyhow::Result<Value> {
    let tags = &req["tags"];
    tags_ok(tags).map_err(|e| refuse(Some("not-accepted"), e))?;
    if tags["runtime"] != RUNTIME {
        return Err(refuse(
            Some("not-accepted"),
            "a session of another runtime is task-only here",
        ));
    }
    let level = match str_of(req, "level") {
        "full" => Level::Full,
        _ => Level::Replay,
    };
    let from = tags["model"].as_str().unwrap_or_default();
    let model = match req.get("model") {
        None => from,
        Some(m) => m.as_str().ok_or_else(|| {
            refuse(
                Some("not-accepted"),
                "the request's model is not a model's name",
            )
        })?,
    };
    if !model_ok(model) {
        return Err(refuse(
            Some("not-accepted"),
            "the model is not a model's name",
        ));
    }
    let b = binding_of(req)?;
    let login = login_of(cfg, str_of(req, "account"), Some("not-accepted"))?;
    let bytes = session::read_bounded(Path::new(str_of(req, "in")))
        .map_err(|e| refuse(Some("bad-bundle"), e))?;
    let version = tags["runtime_version"].as_str().unwrap_or("unknown");
    let tag = session::import(&login, &b, &bytes, level, from, version, model)
        .map_err(|r| refuse(r.code, r.error))?;
    Ok(json!({ "session": tag.name, "level": str_of(req, "level") }))
}

/// The binding's directory, made ready: cap is given it before the run.
/// Codex keeps a private copy of `auth.json` inside `dir`, so a confined run needs no
/// extra files outside `dir`.
fn where_(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    let login = login_of(cfg, account, Some("no-login"))?;
    let dir = session::prepare(&login, b)
        .map_err(|e| refuse(None, format!("the binding's directory: {e}")))?;
    debug_assert_eq!(dir, binding_dir(&login, b));
    if let Err(e) = auth::retry_pending(&login) {
        tracing::warn!("retrying pending binding credentials: {e}");
    }
    expire(cfg, &login, chrono::Utc::now());
    Ok(json!({
        "dir": dir.to_string_lossy(),
        "login_files": [],
    }))
}

fn forget(cfg: &Config, account: &str, b: &Binding) -> anyhow::Result<Value> {
    forget_at(cfg, account, b, chrono::Utc::now)
}

fn forget_at(
    cfg: &Config,
    account: &str,
    b: &Binding,
    clock: impl Fn() -> chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Value> {
    let login = login_of(cfg, account, Some("no-login"))?;
    let keep = &cfg.keep_transcripts;
    let kept = keep.unsure.is_some() || keep.time != Some(std::time::Duration::ZERO);
    let forgotten = session::forget(&login, b, kept, clock())
        .map_err(|e| refuse(None, format!("forgetting: {e}")))?;
    if let Err(e) = auth::retry_pending(&login) {
        tracing::warn!("retrying pending binding credentials: {e}");
    }
    // The copy and the wait for the login's lock can have taken long.
    expire(cfg, &login, clock());
    Ok(json!({ "forgotten": forgotten }))
}

fn checks(config: anyhow::Result<Config>) -> Vec<Check> {
    let cfg = match config {
        Ok(c) => c,
        Err(e) => {
            return vec![Check::fail(
                "settings",
                format!("{e:#}"),
                format!("correct [{UNIT}] of the host file"),
            )];
        }
    };
    let cleanup = cfg.cleanup();
    let in_force = format!(
        "usage_timeout {:?}, login_timeout {:?}, cleanup_timeout {:?}, drain_timeout {:?}",
        cfg.usage_timeout(),
        cfg.login_timeout(),
        cleanup.gone,
        cleanup.drain
    );
    let bad: Vec<_> = cfg
        .kept
        .bad()
        .map(|(name, why)| format!("{name}: {why}"))
        .collect();
    let mut out = vec![if bad.is_empty() {
        Check::ok("settings", format!("[{UNIT}] reads: {in_force}"))
    } else {
        Check::warn(
            "settings",
            format!("{}. In force: {in_force}", bad.join(", ")),
            format!("correct [{UNIT}] of the host file"),
        )
    }];
    let spec = proc::CmdSpec {
        program: cfg.program.clone(),
        args: Vec::new(),
        env: cfg.env.clone(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        input: Vec::new(),
    };
    out.push(match proc::missing_program(&spec) {
        None => Check::ok("cli", format!("{} is there", cfg.program.display())),
        Some(why) => Check::warn("cli", why, "install Codex, or set program"),
    });
    out.push(Check::ok(
        "login-dir",
        format!("{VARIABLE} places each login"),
    ));
    let kept = &cfg.keep_transcripts;
    let time = match kept.time.map(|t| t.as_secs()) {
        None => "until the setting is corrected".to_string(),
        Some(t) if t % 86_400 == 0 => format!("for {}d", t / 86_400),
        Some(t) if t % 3600 == 0 => format!("for {}h", t / 3600),
        Some(t) => format!("for {t}s"),
    };
    let time = format!("the transcript of an ended task is kept {time}");
    out.push(match (&kept.bad, &kept.unsure) {
        (None, None) => Check::ok("transcripts", time),
        (None, Some(why)) => Check::warn(
            "transcripts",
            format!("no transcript is deleted, though the setting reads: {time}: {why}"),
            "correct what is named in the logins' directory",
        ),
        (Some(bad), _) => Check::warn(
            "transcripts",
            format!("{time}: {bad}"),
            format!("correct keep_transcripts in [{UNIT}] of the host file"),
        ),
    });
    login_checks(&cfg.logins, &mut out);
    out
}

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn root_placeable(logins: &Logins, root: &Path) -> Result<(), &'static str> {
    let dir = canonical_or_missing(root)?;
    if let Some(native) = logins.native.as_deref() {
        let native = canonical_or_missing(native)?;
        if dir.starts_with(&native) {
            return Err("login directories must be separate");
        }
    }
    Ok(())
}

fn login_checks(logins: &Logins, out: &mut Vec<Check>) {
    if !plain_absolute(&logins.root) {
        out.push(Check::fail(
            "logins",
            "the logins' path must be an absolute path without `..`",
            "set logins to an absolute path",
        ));
        return;
    }
    // Strip trailing `/` and `/.` so the final component is checked without following symlinks.
    let root: PathBuf = logins.root.components().collect();
    let root_fd = match openat(CWD, &root, DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => {
            if let Err(why) = root_placeable(logins, &root) {
                out.push(Check::fail(
                    "logins",
                    why,
                    "set logins to a directory apart from the native Codex directory",
                ));
            } else {
                out.push(Check::warn("logins", "no login yet", "seat-codex login"));
            }
            return;
        }
        Err(Errno::LOOP | Errno::NOTDIR) => {
            let meta = std::fs::symlink_metadata(&root);
            if meta.is_ok_and(|m| m.file_type().is_symlink()) {
                out.push(Check::fail(
                    "logins",
                    "the logins' path is a symlink",
                    "set logins to a real directory",
                ));
            } else {
                out.push(Check::fail(
                    "logins",
                    "the logins' path is not a directory",
                    "set logins to a directory",
                ));
            }
            return;
        }
        Err(e) => {
            out.push(Check::fail(
                "logins",
                format!("cannot open the logins' directory: {e}"),
                "check permissions on the logins path",
            ));
            return;
        }
    };
    let st = match fstat(&root_fd) {
        Ok(st) => st,
        Err(e) => {
            out.push(Check::fail(
                "logins",
                format!("cannot inspect the logins' directory: {e}"),
                "check permissions on the logins path",
            ));
            return;
        }
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        out.push(Check::fail(
            "logins",
            "the logins' directory is not owned by this user",
            "fix ownership of the logins directory",
        ));
        return;
    }
    let mode = st.st_mode & 0o7777;
    if mode & 0o022 != 0 {
        out.push(Check::fail(
            "logins",
            format!("the logins' directory is group/other writable (mode {mode:04o})"),
            "chmod 700 on the logins directory",
        ));
        return;
    }
    if let Err(why) = root_placeable(logins, &root) {
        out.push(Check::fail(
            "logins",
            why,
            "set logins to a directory apart from the native Codex directory",
        ));
        return;
    }
    let dir = match Dir::read_from(&root_fd) {
        Ok(dir) => dir,
        Err(e) => {
            out.push(Check::fail(
                "logins",
                format!("cannot read the logins' directory: {e}"),
                "check permissions on the logins directory",
            ));
            return;
        }
    };
    let mut accounts = Vec::new();
    for entry in dir {
        match entry {
            Ok(e) => {
                let Ok(name) = e.file_name().to_str() else {
                    continue;
                };
                if account_ok(name) {
                    accounts.push(name.to_owned());
                }
            }
            Err(e) => {
                out.push(Check::fail(
                    "logins",
                    format!("cannot read an entry in the logins' directory: {e}"),
                    "check permissions on the logins directory",
                ));
                return;
            }
        }
    }
    accounts.sort();

    out.push(Check::ok("logins", "the logins' directory is there"));

    for account in &accounts {
        account_checks(logins, root_fd.as_fd(), account, uid, out);
    }
}

fn account_checks(
    logins: &Logins,
    root_fd: BorrowedFd<'_>,
    account: &str,
    uid: u32,
    out: &mut Vec<Check>,
) {
    let name = format!("login {account}");
    let st = match statat(root_fd, account, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(e) => {
            out.push(Check::fail(
                name,
                format!("cannot inspect account directory: {e}"),
                "check permissions on the account directory",
            ));
            return;
        }
    };
    match FileType::from_raw_mode(st.st_mode as _) {
        FileType::Symlink => {
            out.push(Check::fail(
                name,
                "account directory is a symlink",
                "replace the symlink with a private directory (mode 0700)",
            ));
            return;
        }
        FileType::Directory => {}
        _ => {
            out.push(Check::fail(
                name,
                "account path is not a directory",
                "remove it or replace with a private directory (mode 0700)",
            ));
            return;
        }
    }
    if st.st_uid != uid {
        out.push(Check::fail(
            name,
            "account directory is not owned by this user",
            "fix ownership of the account directory",
        ));
        return;
    }
    let dir_fd = match openat(root_fd, account, DIR, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => {
            out.push(Check::fail(
                name,
                "account directory is a symlink",
                "replace the symlink with a private directory (mode 0700)",
            ));
            return;
        }
        Err(Errno::NOTDIR) => {
            out.push(Check::fail(
                name,
                "account path is not a directory",
                "remove it or replace with a private directory (mode 0700)",
            ));
            return;
        }
        Err(e) => {
            out.push(Check::fail(
                name,
                format!("cannot open account directory: {e}"),
                "check permissions on the account directory",
            ));
            return;
        }
    };
    let st = match fstat(&dir_fd) {
        Ok(st) => st,
        Err(e) => {
            out.push(Check::fail(
                name,
                format!("cannot inspect account directory: {e}"),
                "check permissions on the account directory",
            ));
            return;
        }
    };
    if st.st_uid != uid {
        out.push(Check::fail(
            name,
            "account directory is not owned by this user",
            "fix ownership of the account directory",
        ));
        return;
    }
    let mode = st.st_mode & 0o7777;
    if let Err(LoginError::Unusable(why)) = logins.placeable(account) {
        out.push(Check::fail(
            name,
            why,
            "set logins to a directory apart from the native Codex directory",
        ));
    } else if mode != 0o700 {
        out.push(Check::fail(
            name,
            format!("account directory must be private (mode {mode:04o})"),
            "chmod 700 on the account directory",
        ));
    } else {
        out.push(match auth::inspect_at(dir_fd.as_fd()) {
            Status::SignedIn => Check::ok(name, "signed in"),
            Status::Missing => Check::warn(
                name,
                "not signed in (missing auth.json)",
                format!("sign in with seat-codex login for account {account}"),
            ),
            Status::Unsigned => Check::warn(
                name,
                "not signed in (auth.json holds no credentials)",
                format!("sign in with seat-codex login for account {account}"),
            ),
            Status::Unsafe { detail, fix } => Check::fail(name, detail, fix),
            Status::Unreadable(why) => Check::fail(
                name,
                why,
                format!("check auth.json or sign in again for account {account}"),
            ),
            Status::Malformed(why) => Check::fail(
                name,
                why,
                format!("replace corrupt auth.json by signing in again for account {account}"),
            ),
        });
    }

    // Inspect staging independently when the directory is owned and not group/other writable.
    if mode & 0o022 == 0 {
        ending_checks(dir_fd.as_fd(), account, uid, out);
        sign_in_checks(dir_fd.as_fd(), account, out);
        pending_checks(dir_fd.as_fd(), account, out);
    }
}

fn pending_checks(dir: BorrowedFd<'_>, account: &str, out: &mut Vec<Check>) {
    let name = format!("login {account} bindings");
    match auth::renewal_at(dir) {
        Ok(Renewal::Clean | Renewal::Busy) => {}
        Ok(Renewal::Incomplete) => out.push(Check::warn(
            name,
            "some bindings still hold older credentials from an incomplete login renewal",
            "fix or forget broken bindings, then run seat-codex where, usage, or login",
        )),
        Err(e) => out.push(Check::warn(
            name,
            format!("cannot inspect .auth.pending and its lock: {e}"),
            "check permissions on the account directory",
        )),
    }
}

fn sign_in_checks(dir: BorrowedFd<'_>, account: &str, out: &mut Vec<Check>) {
    let name = format!("login {account} sign-in");
    match login::abandoned_at(dir) {
        Ok(0) => {}
        Ok(n) => out.push(Check::warn(
            name,
            format!("interrupted sign-ins left {n} private .device-* in the account directory"),
            format!("sign in again with seat-codex login for account {account}"),
        )),
        Err(e) => out.push(Check::warn(
            name,
            format!("cannot inspect .device-*: {e}"),
            "check permissions on the account directory",
        )),
    }
}

fn ending_checks(dir: BorrowedFd<'_>, account: &str, uid: u32, out: &mut Vec<Check>) {
    let ending_name = format!("login {account} ending");
    match session::ending_at(dir, uid) {
        Ok(Ending::Clean | Ending::Busy) => {}
        Ok(Ending::Leftover(n)) => {
            let noun = if n == 1 { "entry" } else { "entries" };
            out.push(Check::warn(
                ending_name,
                format!("{n} leftover {noun} in sessions/.ending from an interrupted forget"),
                "re-run seat-codex forget or remove stale sessions/.ending entries when idle",
            ));
        }
        Err(e) => {
            out.push(Check::warn(
                ending_name,
                format!("cannot inspect sessions/.ending: {e}"),
                "check permissions and symlinks under sessions/.ending",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::adaptor::frame::{self, Frame};
    use hgl_ai_kit::command::{Command as _, WithValue};

    fn ctx(args: &[&str], request: Option<Value>, host_file: Option<PathBuf>) -> Ctx {
        Ctx {
            json: true,
            args: args.iter().map(|s| s.to_string()).collect(),
            request,
            host_file,
            ..Ctx::default()
        }
    }

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = frame::main::<SeatCodex>(
            &args,
            Box::new(std::io::Cursor::new(input.to_vec())),
            &mut out,
            &mut err,
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
    }

    fn binding(seat: Value) -> Value {
        json!({"seat": seat, "number": 2})
    }

    fn worker() -> Value {
        binding(json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}))
    }

    fn worker_binding() -> Binding {
        Binding::from_value(&worker()).unwrap()
    }

    fn cfg(root: &Path) -> Config {
        Config::resolve(
            &crate::codex::Settings {
                logins: Some(root.join("logins").to_string_lossy().into_owned()),
                program: Some("/nonexistent/codex".into()),
                host: Some("h".into()),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap()
    }

    fn code(e: &anyhow::Error) -> Value {
        e.downcast_ref::<WithValue>().unwrap().value["code"].clone()
    }

    #[test]
    fn frame_wires_seat_codex_for_run_login_accepts_and_where() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-codex]\nlogins = \"{}\"\nprogram = \"{}\"\n",
                d.path().join("logins").display(),
                d.path().join("no-codex").display()
            ),
        )
        .unwrap();
        let host_s = host.to_str().unwrap();

        let (code, lines, _) = call(&["--host-file", host_s, "run", "--model", "m"], b"prompt");
        assert_eq!((code, lines.len()), (1, 1));
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(
            lines[0]["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("--account")
        );

        let req = d.path().join("login.json");
        std::fs::write(&req, r#"{"account":"codex-a","by":"pasted"}"#).unwrap();
        let (code, lines, _) = call(
            &[
                "login",
                "--request",
                req.to_str().unwrap(),
                "--host-file",
                host_s,
            ],
            b"",
        );
        assert_eq!(
            (code, lines[0]["code"].clone()),
            (1, json!("not-available"))
        );

        let tags = json!({"runtime": "codex", "runtime_version": "0.172.0",
                          "model": "gpt-5", "account": "codex-a"});
        let accepts_req = json!({"tags": tags, "account": "codex-b", "model": "gpt-5"});
        let done = Frame::<SeatCodex>::default()
            .run(&ctx(&["accepts"], Some(accepts_req), Some(host.clone())))
            .unwrap();
        assert_eq!(done.value, json!({"levels": ["task-only"]}));
    }

    /// #4801: where and forget refuse a control seat that has a repo and an issue (that is
    /// a topic sent with the wrong kind), and name the login that is missing.
    #[test]
    fn where_and_forget_refuse_a_control_seat_with_a_topic() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("codex-a").unwrap();
        let host = d.path().join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-codex]\nlogins = \"{}\"\nprogram = \"/nonexistent/codex\"\n",
                d.path().join("logins").display()
            ),
        )
        .unwrap();
        let control = json!({"account": "codex-a",
                             "binding": binding(json!({"kind": "control", "name": "triage",
                                                       "repo": "demo", "issue": 12}))});
        for verb in ["where", "forget"] {
            let e = Frame::<SeatCodex>::default()
                .run(&ctx(&[verb], Some(control.clone()), Some(host.clone())))
                .unwrap_err();
            let v = &e.downcast_ref::<WithValue>().unwrap().value;
            assert!(
                v["error"].as_str().unwrap().contains("a control seat"),
                "{v}"
            );
        }
        let b = worker_binding();
        let placed = where_(&cfg, "codex-a", &b).unwrap();
        let dir = placed["dir"].as_str().unwrap().to_string();
        assert!(Path::new(&dir).is_dir());
        assert!(dir.ends_with("sessions/worker.impl.demo.12.2"), "{dir}");
        assert_eq!(placed["login_files"], json!([]));
        assert_eq!(
            forget(&cfg, "codex-a", &b).unwrap(),
            json!({"forgotten": true})
        );
        assert_eq!(
            forget(&cfg, "codex-a", &b).unwrap(),
            json!({"forgotten": false})
        );
        assert_eq!(code(&where_(&cfg, "codex-b", &b).unwrap_err()), "no-login");
        assert_eq!(code(&forget(&cfg, "codex-b", &b).unwrap_err()), "no-login");
    }

    #[test]
    fn a_login_with_no_credentials_is_not_signed_in() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        assert_eq!(code(&usage_of(&cfg, "codex-b").unwrap_err()), "no-login");
        cfg.logins.create("codex-b").unwrap();
        let e = usage_of(&cfg, "codex-b").unwrap_err();
        assert_eq!(code(&e), "not-signed-in");
        assert_eq!(e.to_string(), "the login codex-b is not signed in");
    }

    /// hgl-ai#7496: the next slip in the setting would fall back on an older time.
    #[test]
    fn a_time_for_transcripts_that_is_not_kept_deletes_none() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("logins");
        let host = d.path().join("host.toml");
        let text = format!(
            "[seat-codex]\nlogins = \"{}\"\nkeep_transcripts = \"0d\"\n",
            root.display()
        );
        std::fs::write(&host, text).unwrap();
        let load = || Config::load(&host, &Ctx::default()).unwrap();
        let login = cfg(d.path()).logins.create("codex-a").unwrap();
        // No file can take this name.
        let last = root.join(".keep_transcripts");
        std::fs::create_dir(&last).unwrap();
        let unkept = load();
        let b = worker_binding();
        let rollout = include_bytes!("../fixtures/codex-rollout.jsonl");
        session::import(&login, &b, rollout, Level::Full, "m", "1", "m").unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z").unwrap();
        let done = forget_at(&unkept, "codex-a", &b, || now.into()).unwrap();
        assert_eq!(done, json!({"forgotten": true}));
        let ended = login.join("sessions/.ended");
        let kept = ended.read_dir().unwrap().next().unwrap().unwrap().path();
        assert!(kept.ends_with("worker.impl.demo.12.2.20261202T000000000Z"));
        let file = kept.read_dir().unwrap().next().unwrap().unwrap().path();
        assert_eq!(std::fs::read(file).unwrap(), rollout);

        let old = ended.join("worker.impl.demo.12.1.20261201T000000000Z");
        std::fs::create_dir(&old).unwrap();
        expire(&unkept, &login, now.into());
        assert!(old.exists());
        std::fs::remove_dir(&last).unwrap();
        expire(&load(), &login, now.into());
        assert!(!old.exists());
    }

    /// hgl-ai#8182: what comes of age while a `forget` works goes with it.
    #[test]
    fn a_forget_expires_by_the_time_at_its_end() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        let login = cfg.logins.create("codex-a").unwrap();
        let old = login.join("sessions/.ended/worker.impl.demo.12.1.20261201T000000000Z");
        std::fs::create_dir_all(&old).unwrap();
        let end = chrono::DateTime::parse_from_rfc3339("2026-12-15T00:00:00Z").unwrap();
        // The default of 14 days is up at the second reading.
        let left = std::cell::Cell::new(1);
        let clock = || (end - chrono::Duration::seconds(left.replace(0))).into();
        let b = worker_binding();
        forget_at(&cfg, "codex-a", &b, clock).unwrap();
        assert!(!old.exists());
    }

    /// hgl-ai#8182: `health` says so when a missing root cannot be made either.
    #[test]
    fn health_warns_of_a_logins_root_that_cannot_be_made() {
        use hgl_ai_kit::way::Level as CheckLevel;
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let parent = d.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let root = parent.join("a/logins");
        let host = d.path().join("host.toml");
        let text = format!(
            "[seat-codex]\nlogins = \"{}\"\nkeep_transcripts = \"0d\"\n",
            root.display()
        );
        std::fs::write(&host, text).unwrap();
        for mode in [0o500, 0o700] {
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
            // hgl-ai#8342: 0500 stops no root, so a real attempt gives the expected level.
            let probe = parent.join("probe");
            let level = match std::fs::create_dir(&probe) {
                Ok(()) => {
                    std::fs::remove_dir(&probe).unwrap();
                    CheckLevel::Ok
                }
                Err(e) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
                    assert_eq!(mode, 0o500);
                    CheckLevel::Warn
                }
            };
            let got = checks(Config::look(&host, &Ctx::default()));
            assert_eq!(level_of(&got, "transcripts"), level, "{mode:o}");
            assert!(!parent.join("a").exists());
            let loaded = Config::load(&host, &Ctx::default()).unwrap();
            let unsure = loaded.keep_transcripts.unsure.is_some();
            assert_eq!(unsure, level == CheckLevel::Warn, "{mode:o}");
            if !unsure {
                // The load made the root.
                std::fs::remove_dir_all(parent.join("a")).unwrap();
            }
        }
    }

    /// hgl-ai#8182: `health` says so when a good time cannot be kept, as the commands then
    /// delete nothing, and it changes nothing.
    #[test]
    fn health_warns_of_a_time_for_transcripts_that_cannot_be_kept() {
        use hgl_ai_kit::way::Level as CheckLevel;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("logins");
        let host = d.path().join("host.toml");
        let text = format!(
            "[seat-codex]\nlogins = \"{}\"\nkeep_transcripts = \"0d\"\n",
            root.display()
        );
        std::fs::write(&host, text).unwrap();
        let transcripts = || {
            let got = checks(Config::look(&host, &Ctx::default()));
            find_check(&got, "transcripts").clone()
        };
        // The first command makes the directory.
        assert_eq!(transcripts().level, CheckLevel::Ok);
        assert!(!root.exists());
        hgl_ai_kit::adaptor::login::private_dir(&root).unwrap();
        for name in [".keep_transcripts", ".hgl-settings.lock"] {
            let taken = root.join(name);
            std::fs::create_dir(&taken).unwrap();
            let got = transcripts();
            assert_eq!(got.level, CheckLevel::Warn, "{name}");
            assert!(got.detail.contains("no transcript is deleted"), "{got:?}");
            assert!(
                got.detail.contains("keep_transcripts cannot be kept"),
                "{got:?}"
            );
            let loaded = Config::load(&host, &Ctx::default()).unwrap();
            assert!(loaded.keep_transcripts.unsure.is_some(), "{name}");
            std::fs::remove_dir(&taken).unwrap();
            let _ = std::fs::remove_file(root.join(".hgl-settings.lock"));
        }
        assert_eq!(transcripts().level, CheckLevel::Ok);
        assert_eq!(root.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn import_refuses_another_runtime_and_a_bundle_that_is_not_there() {
        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());
        cfg.logins.create("codex-b").unwrap();
        let mut req = json!({"account": "codex-b", "binding": worker(), "level": "replay",
            "in": d.path().join("none").to_string_lossy(),
            "tags": {"runtime": "claude", "runtime_version": "1", "model": "m",
                     "account": "codex-a"}});
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "not-accepted");
        req["tags"]["runtime"] = "codex".into();
        assert_eq!(code(&import(&cfg, &req).unwrap_err()), "bad-bundle");
    }

    fn write_auth(dir: &Path, content: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("auth.json");
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn find_check<'a>(list: &'a [Check], name: &str) -> &'a Check {
        list.iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing check {name:?} in {list:?}"))
    }

    fn level_of(list: &[Check], name: &str) -> hgl_ai_kit::way::Level {
        find_check(list, name).level
    }

    #[test]
    fn health_checks_validate_logins_root_and_clean_accounts() {
        use hgl_ai_kit::way::{Level as CheckLevel, any_fail};
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let set_mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };

        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());

        // Missing logins root warns and preserves the five core check names.
        let initial = checks(Ok(cfg.clone()));
        let names: Vec<&str> = initial.iter().map(|c| c.name.as_str()).collect();
        let expected = ["settings", "cli", "login-dir", "transcripts", "logins"];
        assert_eq!(names, expected);
        assert_eq!(level_of(&initial, "logins"), CheckLevel::Warn);
        assert!(!any_fail(&initial));

        // Symlinked logins root fails, including with trailing `/` or `/.`.
        let real = d.path().join("real-logins");
        std::fs::create_dir(&real).unwrap();
        set_mode(&real, 0o700);
        symlink(&real, &cfg.logins.root).unwrap();
        let base = cfg.logins.root.display();
        for spelling in [base.to_string(), format!("{base}/"), format!("{base}/.")] {
            let mut c = cfg.clone();
            c.logins.root = PathBuf::from(spelling);
            let linked = checks(Ok(c));
            assert_eq!(level_of(&linked, "logins"), CheckLevel::Fail);
            assert!(any_fail(&linked));
        }
        std::fs::remove_file(&cfg.logins.root).unwrap();

        // Logins inside the native Codex directory fail placement even with a signed-in child.
        let native = d.path().join(".codex");
        let mut inside = cfg.clone();
        inside.logins.root = native.clone();
        inside.logins.native = Some(native);
        let child = inside.logins.create("codex-a").unwrap();
        write_auth(&child, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o600);
        let placed = checks(Ok(inside));
        assert_eq!(level_of(&placed, "logins"), CheckLevel::Fail);
        assert!(any_fail(&placed));

        // A symlinked account `a -> native` must fail account `a` and still inspect `b`.
        let sep_root = d.path().join("separate");
        let sep_native = d.path().join("native-home/.codex");
        std::fs::create_dir_all(&sep_native).unwrap();
        let mut sep = cfg.clone();
        sep.logins.root = sep_root;
        sep.logins.native = Some(sep_native.clone());
        let b_dir = sep.logins.create("b").unwrap();
        write_auth(&b_dir, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o600);
        std::fs::create_dir_all(b_dir.join("sessions/.ending/stale")).unwrap();
        symlink(&sep_native, sep.logins.dir("a")).unwrap();
        let got = checks(Ok(sep));
        assert_eq!(level_of(&got, "logins"), CheckLevel::Ok);
        assert_eq!(level_of(&got, "login a"), CheckLevel::Fail);
        assert!(find_check(&got, "login a").detail.contains("symlink"));
        assert_eq!(level_of(&got, "login b"), CheckLevel::Ok);
        assert_eq!(level_of(&got, "login b ending"), CheckLevel::Warn);

        // Relative logins path fails placement.
        let mut rel = cfg.clone();
        rel.logins.root = PathBuf::from("relative-logins");
        assert_eq!(level_of(&checks(Ok(rel)), "logins"), CheckLevel::Fail);

        // Non-directory logins root fails.
        std::fs::write(&cfg.logins.root, "not a dir").unwrap();
        let file_root = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&file_root, "logins"), CheckLevel::Fail);
        std::fs::remove_file(&cfg.logins.root).unwrap();

        // Group/other-writable logins root fails.
        let dir = cfg.logins.create("codex-a").unwrap();
        write_auth(&dir, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o600);
        set_mode(&cfg.logins.root, 0o775);
        let writable = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&writable, "logins"), CheckLevel::Fail);

        // Clean logins root, non-account entries ignored, signed-in account, and empty .ending/.
        set_mode(&cfg.logins.root, 0o700);
        std::fs::write(cfg.logins.root.join(".keep_transcripts"), "1209600s").unwrap();
        std::fs::write(cfg.logins.root.join("README"), "notes").unwrap();
        std::fs::create_dir(cfg.logins.root.join("codex-a ending")).unwrap();
        std::fs::create_dir(cfg.logins.root.join("bad\nname")).unwrap();
        std::fs::create_dir_all(dir.join("sessions/.ending")).unwrap();
        let clean = checks(Ok(cfg.clone()));
        assert!(!any_fail(&clean), "{clean:?}");
        assert_eq!(level_of(&clean, "logins"), CheckLevel::Ok);
        assert_eq!(level_of(&clean, "login codex-a"), CheckLevel::Ok);
        assert_eq!(clean.len(), 6, "only core checks plus codex-a: {clean:?}");
    }

    #[test]
    fn health_checks_report_unsafe_corrupt_unsigned_and_leftover_ending() {
        use hgl_ai_kit::way::{Level as CheckLevel, any_fail};
        use rustix::fs::{FlockOperation, flock};
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let d = tempfile::tempdir().unwrap();
        let cfg = cfg(d.path());

        // Unsigned account directory (missing auth.json): warns, does not fail.
        let unsigned = cfg.logins.create("codex-unsigned").unwrap();
        let got = checks(Ok(cfg.clone()));
        assert!(!any_fail(&got), "{got:?}");
        assert_eq!(level_of(&got, "login codex-unsigned"), CheckLevel::Warn);

        // Account with blank token in auth.json: warns, does not fail.
        write_auth(&unsigned, r#"{"tokens":{"access_token":"  "}}"#, 0o600);
        let got = checks(Ok(cfg.clone()));
        assert!(!any_fail(&got), "{got:?}");
        assert_eq!(level_of(&got, "login codex-unsigned"), CheckLevel::Warn);

        // Active forget lock suppresses leftover warning; unlocked leftover warns with fix hint.
        let leftover = cfg.logins.create("codex-ending").unwrap();
        let refresh = r#"{"tokens":{"refresh_token":"fixture"}}"#;
        write_auth(&leftover, refresh, 0o600);
        let ending_root = leftover.join("sessions/.ending");
        let entry = ending_root.join("worker.impl.demo.12.1.deadbeef");
        std::fs::create_dir_all(&entry).unwrap();
        let hold = openat(CWD, &ending_root, DIR, Mode::empty()).unwrap();
        flock(&hold, FlockOperation::LockExclusive).unwrap();
        let busy = checks(Ok(cfg.clone()));
        assert!(!any_fail(&busy), "{busy:?}");
        assert_eq!(level_of(&busy, "login codex-ending"), CheckLevel::Ok);
        assert!(
            !busy.iter().any(|c| c.name == "login codex-ending ending"),
            "active forget lock must not warn: {busy:?}"
        );
        drop(hold);
        let got = checks(Ok(cfg.clone()));
        assert!(!any_fail(&got), "{got:?}");
        assert_eq!(level_of(&got, "login codex-ending"), CheckLevel::Ok);
        let ending = find_check(&got, "login codex-ending ending");
        assert_eq!(ending.level, CheckLevel::Warn);
        assert!(ending.detail.contains("sessions/.ending"), "{ending:?}");
        let fix = ending.fix.as_deref().unwrap_or_default();
        assert!(fix.contains("forget"), "{ending:?}");
        assert!(fix.contains("sessions/.ending"), "{ending:?}");

        // What a killed sign-in left warns, and the login stays good.
        let staged = leftover.join(".device-aB3xY9");
        std::fs::create_dir(&staged).unwrap();
        let got = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&got, "login codex-ending"), CheckLevel::Ok);
        assert_eq!(
            level_of(&got, "login codex-ending sign-in"),
            CheckLevel::Warn
        );
        assert!(staged.exists());

        // Symlinked account directory fails.
        let outside = d.path().join("outside-account");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, cfg.logins.dir("codex-link")).unwrap();
        let got = checks(Ok(cfg.clone()));
        assert!(any_fail(&got));
        assert_eq!(level_of(&got, "login codex-link"), CheckLevel::Fail);

        // Owned 0755 account dir fails mode AND still reports leftover sessions/.ending/.
        let open = cfg.logins.create("codex-open").unwrap();
        write_auth(&open, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o600);
        std::fs::create_dir_all(open.join("sessions/.ending/stale")).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&got, "login codex-open"), CheckLevel::Fail);
        assert_eq!(level_of(&got, "login codex-open ending"), CheckLevel::Warn);

        // World-readable, group-readable, and symlinked auth.json fail.
        let world = cfg.logins.create("codex-world").unwrap();
        write_auth(&world, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o644);
        let group = cfg.logins.create("codex-group").unwrap();
        write_auth(&group, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o640);
        let auth_link = cfg.logins.create("codex-auth-link").unwrap();
        let target = d.path().join("external-auth.json");
        std::fs::write(&target, r#"{"OPENAI_API_KEY":"fixture"}"#).unwrap();
        symlink(&target, auth_link.join("auth.json")).unwrap();
        let got = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&got, "login codex-world"), CheckLevel::Fail);
        assert_eq!(level_of(&got, "login codex-group"), CheckLevel::Fail);
        assert_eq!(level_of(&got, "login codex-auth-link"), CheckLevel::Fail);

        // Corrupt (malformed JSON), non-object JSON, and oversized auth.json fail.
        let corrupt = cfg.logins.create("codex-corrupt").unwrap();
        write_auth(&corrupt, "{not valid json", 0o600);
        let non_obj = cfg.logins.create("codex-array").unwrap();
        write_auth(&non_obj, "[1, 2, 3]", 0o600);
        let big = cfg.logins.create("codex-big").unwrap();
        let oversized = " ".repeat(auth::LIMIT as usize + 1);
        write_auth(&big, &oversized, 0o600);
        let got = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&got, "login codex-corrupt"), CheckLevel::Fail);
        assert_eq!(level_of(&got, "login codex-array"), CheckLevel::Fail);
        assert_eq!(level_of(&got, "login codex-big"), CheckLevel::Fail);

        // Unreadable auth.json (mode 0000) fails for non-root users.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let unread = cfg.logins.create("codex-unread").unwrap();
            write_auth(&unread, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o000);
            let got = checks(Ok(cfg.clone()));
            assert_eq!(level_of(&got, "login codex-unread"), CheckLevel::Fail);
            let mode600 = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(unread.join("auth.json"), mode600).unwrap();
        }

        // Pending binding credential update warns without failing healthy logins.
        let pending = cfg.logins.create("codex-pending").unwrap();
        write_auth(&pending, r#"{"OPENAI_API_KEY":"fixture"}"#, 0o600);
        std::fs::write(pending.join(".auth.pending"), "deadbeef").unwrap();
        // While a live command holds the login's lock, the renewal is not incomplete.
        // The lock is released before anything is asserted, so a check that waited for it ends.
        let busy = std::thread::scope(|s| {
            let held = auth::lock(&pending).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let cfg = cfg.clone();
            s.spawn(move || tx.send(checks(Ok(cfg))));
            // test-sleeps: exception: guard a hang of a check that waits for the lock.
            let busy = rx.recv_timeout(std::time::Duration::from_secs(30));
            drop(held);
            busy
        });
        let busy = busy.expect("health never waits for the lock");
        assert_eq!(level_of(&busy, "login codex-pending"), CheckLevel::Ok);
        assert!(
            !busy
                .iter()
                .any(|c| c.name == "login codex-pending bindings"),
            "an active renewal must not warn: {busy:?}"
        );
        let got = checks(Ok(cfg.clone()));
        assert_eq!(level_of(&got, "login codex-pending"), CheckLevel::Ok);
        assert_eq!(
            level_of(&got, "login codex-pending bindings"),
            CheckLevel::Warn
        );
    }

    #[test]
    fn health_reports_cleanup_and_drain_timeouts_and_writes_nothing() {
        use hgl_ai_kit::way::{Level as CheckLevel, any_fail};

        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let root = home.join("logins");
        let host = home.join("host.toml");
        let ctx = Ctx {
            env: [("HOME".into(), home.clone().into())].into(),
            host_file: Some(host.clone()),
            ..Default::default()
        };
        let write = |extra: &str| {
            std::fs::write(
                &host,
                format!("[seat-codex]\nlogins = \"{}\"\n{extra}\n", root.display()),
            )
            .unwrap();
        };

        // Defaults: reported in `settings` with no writes.
        write("");
        let got = Frame::<SeatCodex>::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = find_check(&got, "settings");
        assert_eq!(settings.level, CheckLevel::Ok);
        let expected =
            "usage_timeout 120s, login_timeout 900s, cleanup_timeout 5s, drain_timeout 2s";
        assert!(settings.detail.contains(expected), "{}", settings.detail);
        assert!(!root.exists());

        // Bad/zero values before any persisted value warn with defaults and write nothing.
        write("usage_timeout = \"0s\"\nlogin_timeout = \"soon\"");
        let got = Frame::<SeatCodex>::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = find_check(&got, "settings");
        assert_eq!(settings.level, CheckLevel::Warn);
        for part in [
            "usage_timeout: not a positive duration",
            "login_timeout: not a duration",
            "In force: usage_timeout 120s, login_timeout 900s, cleanup_timeout 5s, drain_timeout 2s",
        ] {
            assert!(
                settings.detail.contains(part),
                "{}: {part}",
                settings.detail
            );
        }
        assert!(!root.exists());

        // Valid overrides: `health` reads them without creating `logins`.
        let valid = r#"usage_timeout = "45s"
login_timeout = "10m"
cleanup_timeout = "9s"
drain_timeout = "4s""#;
        write(valid);
        let got = Frame::<SeatCodex>::default().checks(&ctx);
        let settings = find_check(&got, "settings");
        assert_eq!(settings.level, CheckLevel::Ok);
        let expected =
            "usage_timeout 45s, login_timeout 600s, cleanup_timeout 9s, drain_timeout 4s";
        assert!(settings.detail.contains(expected), "{}", settings.detail);
        assert!(!root.exists());

        // Persist the good overrides via a normal command load, then introduce bad/zero values.
        let loaded = Config::load(&host, &ctx).unwrap();
        assert_eq!(loaded.usage_timeout(), std::time::Duration::from_secs(45));
        assert_eq!(loaded.login_timeout(), std::time::Duration::from_secs(600));
        assert_eq!(loaded.cleanup().gone, std::time::Duration::from_secs(9));
        assert_eq!(loaded.cleanup().drain, std::time::Duration::from_secs(4));

        let bad = r#"usage_timeout = "soon"
login_timeout = "0s"
cleanup_timeout = "0s"
drain_timeout = "soon""#;
        write(bad);
        let got = Frame::<SeatCodex>::default().checks(&ctx);
        assert!(!any_fail(&got), "{got:?}");
        let settings = find_check(&got, "settings");
        assert_eq!(settings.level, CheckLevel::Warn);
        for part in [
            "usage_timeout: not a duration",
            "login_timeout: not a positive duration",
            "cleanup_timeout: not a positive duration",
            "drain_timeout: not a duration",
            "In force: usage_timeout 45s, login_timeout 600s, cleanup_timeout 9s, drain_timeout 4s",
        ] {
            assert!(
                settings.detail.contains(part),
                "{}: {part}",
                settings.detail
            );
        }
    }
}
