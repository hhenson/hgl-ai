//! The command frame shared by seat adaptors. A vendor supplies settings and the
//! operations of its CLI; the kit owns dispatch, request validation and JSON output.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io::{self, BufRead, Cursor, Read, Write};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::anyhow;
use serde::Deserialize;
use serde_json::{Value, json};

use super::binding::{Binding, account_ok, model_ok};
use crate::command::{self, Command, Ctx, Done, WithValue};
use crate::way::Check;

const VERBS: &[&str] = &[
    "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub runtime: String,
    pub program: String,
    pub family: String,
    pub login_dir: Option<String>,
    #[serde(default)]
    pub login_files: Vec<String>,
}

#[derive(Deserialize)]
struct Rows {
    vendor: Vec<Row>,
}

static VENDORS: LazyLock<Vec<Row>> = LazyLock::new(|| {
    let text = include_str!(concat!(env!("OUT_DIR"), "/seat-vendors.toml"));
    let rows: Rows = toml::from_str(text).expect("the embedded vendor table is valid TOML");
    let mut runtimes = BTreeSet::new();
    let mut programs = BTreeSet::new();
    for row in &rows.vendor {
        assert!(
            runtimes.insert(&row.runtime),
            "duplicate seat runtime {}",
            row.runtime
        );
        assert!(
            programs.insert(&row.program),
            "duplicate seat program {}",
            row.program
        );
    }
    rows.vendor
});

pub fn vendors() -> &'static [Row] {
    VENDORS.as_slice()
}

fn row<V: Vendor>() -> &'static Row {
    vendors()
        .iter()
        .find(|row| row.runtime == V::RUNTIME)
        .unwrap_or_else(|| panic!("no seat vendor row for {}", V::RUNTIME))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotInstalled {
    pub not_installed: bool,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: Option<&'static str>,
    pub error: String,
}

pub trait Vendor: Default {
    const RUNTIME: &'static str;
    const VERSION: &'static str;
    const PROVEN: &[(&str, &str, &str)] = &[];
    type Config;
    type Args;
    type Ready;

    fn load(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config>;

    fn look(&self, host_file: Option<&Path>, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        self.load(host_file, ctx)
    }

    fn version(&self, cfg: &Self::Config) -> Result<String, NotInstalled>;

    fn parse_run(&self, args: &[String]) -> Result<Self::Args, String>;
    fn check_run(&self, cfg: &Self::Config, args: Self::Args) -> Result<Self::Ready, String>;
    fn prompt(
        &self,
        cfg: &Self::Config,
        ready: &Self::Ready,
        input: &mut dyn BufRead,
    ) -> Result<Vec<u8>, String>;

    fn turn(
        &self,
        cfg: &Self::Config,
        ready: &Self::Ready,
        prompt: &[u8],
        line: &mut dyn FnMut(&Value),
    ) -> (bool, Value);

    fn sign_in(
        &self,
        cfg: &Self::Config,
        account: &str,
        by: &str,
        input: &LoginInput,
        line: &mut dyn FnMut(&Value),
    ) -> Result<Value, Refusal>;

    fn usage(&self, cfg: &Self::Config, account: &str) -> anyhow::Result<Value>;
    fn export(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value>;
    fn import(&self, cfg: &Self::Config, req: &Value) -> anyhow::Result<Value>;

    fn place(&self, cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value>;

    fn forget(&self, cfg: &Self::Config, account: &str, binding: &Binding)
    -> anyhow::Result<Value>;

    fn checks(&self, cfg: anyhow::Result<Self::Config>) -> Vec<Check>;
}

enum LoginInputKind<'a> {
    Direct(RefCell<&'a mut dyn BufRead>),
    Paste(&'a Paste),
}

/// A login's pasted-code input. `main_with` reads it on a thread; a direct command call
/// reads it synchronously, as the contract player expects.
pub struct LoginInput<'a>(LoginInputKind<'a>);

impl LoginInput<'_> {
    /// Make a pasted line ready without blocking the vendor's async login deadline.
    pub async fn prepare(&self) {
        if let LoginInputKind::Paste(paste) = &self.0 {
            paste.prepare().await;
        }
    }
}

impl Read for &LoginInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            LoginInputKind::Direct(input) => input.borrow_mut().read(buf),
            LoginInputKind::Paste(paste) => {
                let mut paste = *paste;
                paste.read(buf)
            }
        }
    }
}

// new-copy: exception: the four adaptors move to this frame one by one after hgl-ai#8855.
struct Paste {
    input: Cell<Option<Input>>,
    line: RefCell<Cursor<Vec<u8>>>,
}

impl Paste {
    fn new(input: Input) -> Self {
        Self {
            input: Cell::new(Some(input)),
            line: RefCell::new(Cursor::new(Vec::new())),
        }
    }

    // new-copy: exception: the four adaptors move to this frame one by one after hgl-ai#8855.
    async fn prepare(&self) {
        const MAX_CODE: u64 = 4096;

        let Some(input) = self.input.take() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            if input
                .take(MAX_CODE + 1)
                .read_until(b'\n', &mut line)
                .is_ok()
            {
                let _ = tx.send(line);
            }
        });
        if let Ok(line) = rx.await {
            *self.line.borrow_mut() = Cursor::new(line);
        }
    }
}

impl Read for &Paste {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.line.borrow_mut().read(buf)
    }
}

pub struct Frame<V> {
    vendor: V,
    paste: Option<Paste>,
}

impl<V> Frame<V> {
    pub fn new(vendor: V) -> Self {
        Self {
            vendor,
            paste: None,
        }
    }
}

impl<V: Default> Default for Frame<V> {
    fn default() -> Self {
        Self::new(V::default())
    }
}

impl<V: Vendor> Frame<V> {
    fn config_by(&self, ctx: &Ctx, look: bool) -> anyhow::Result<V::Config> {
        let host = ctx.host_file.as_deref();
        if look {
            self.vendor.look(host, ctx)
        } else {
            self.vendor.load(host, ctx)
        }
    }

    fn config(&self, ctx: &Ctx) -> anyhow::Result<V::Config> {
        self.config_by(ctx, false)
    }

    fn turn(
        &self,
        ctx: &Ctx,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        if ctx.request.is_some() {
            return Err(invalid::<V>(Some("run"), "run takes no request".into()));
        }
        let args = self
            .vendor
            .parse_run(&ctx.args[1..])
            .map_err(|why| invalid::<V>(Some("run"), why))?;
        let cfg = self
            .config(ctx)
            .map_err(|e| cannot_start(format!("{e:#}")))?;
        let ready = self.vendor.check_run(&cfg, args).map_err(cannot_start)?;
        let prompt = self
            .vendor
            .prompt(&cfg, &ready, input)
            .map_err(cannot_start)?;
        let mut written = Ok(());
        let (success, value) = self.vendor.turn(&cfg, &ready, &prompt, &mut |value| {
            if written.is_ok() {
                written = command::write_line(out, value);
            }
        });
        written?;
        if success {
            Ok(done(value))
        } else {
            let why = value["error"].as_str().unwrap_or("run failed");
            Err(WithValue::new(anyhow!("{why}"), value).into())
        }
    }

    fn sign_in(
        &self,
        cfg: &V::Config,
        req: &Value,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Value> {
        let account = str_of(req, "account");
        let by = str_of(req, "by");
        let input = match &self.paste {
            Some(paste) => LoginInput(LoginInputKind::Paste(paste)),
            None => LoginInput(LoginInputKind::Direct(RefCell::new(input))),
        };
        let mut written = Ok(());
        let signed = self.vendor.sign_in(cfg, account, by, &input, &mut |value| {
            if written.is_ok() {
                written = command::write_line(out, value);
            }
        });
        written?;
        signed.map_err(|failure| refuse(failure.code, failure.error))
    }
}

impl<V: Vendor> Command for Frame<V> {
    fn unit(&self) -> &str {
        &row::<V>().program
    }

    fn version(&self) -> &str {
        V::VERSION
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        self.vendor.checks(self.config_by(ctx, true))
    }

    fn words(&self, id: &str) -> Vec<String> {
        id.strip_prefix("cmd.seat.")
            .and_then(|id| id.strip_suffix(".v1"))
            .filter(|verb| VERBS.contains(verb))
            .map(String::from)
            .into_iter()
            .collect()
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        self.run_with_io(ctx, &mut io::empty(), &mut io::sink())
    }

    fn run_with_io(
        &self,
        ctx: &Ctx,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        let verb = ctx.args.first().map(String::as_str);
        if verb == Some("run") {
            return self.turn(ctx, input, out);
        }
        usage::<V>(ctx).map_err(|why| invalid::<V>(verb, why))?;
        let req = ctx.request.as_ref().unwrap_or(&Value::Null);
        let cfg = self.config(ctx)?;
        let value = match verb {
            Some("login") => self.sign_in(&cfg, req, input, out)?,
            Some("describe") => describe(&self.vendor, &cfg)?,
            Some("usage") => self
                .vendor
                .usage(&cfg, usage_account(&ctx.args[1..]).unwrap())?,
            Some("export") => self.vendor.export(&cfg, req)?,
            Some("accepts") => accepts::<V>(req)?,
            Some("import") => self.vendor.import(&cfg, req)?,
            Some("where") => {
                let binding = binding_of(req)?;
                self.vendor.place(&cfg, str_of(req, "account"), &binding)?
            }
            Some("forget") => {
                let binding = binding_of(req)?;
                self.vendor.forget(&cfg, str_of(req, "account"), &binding)?
            }
            _ => return Err(invalid::<V>(verb, "no command".into())),
        };
        Ok(done(value))
    }
}

fn done(value: Value) -> Done {
    Done::new(value.clone(), value.to_string())
}

pub fn refuse(code: Option<&'static str>, error: impl Into<String>) -> anyhow::Error {
    let error = error.into();
    let mut value = json!({"error": error});
    if let Some(code) = code {
        value["code"] = code.into();
    }
    WithValue::new(anyhow!(error), value).into()
}

pub fn cannot_start(why: String) -> anyhow::Error {
    let value = json!({
        "line": "result",
        "result_ok": null,
        "ended": {"kind": "cannot-start", "why": why},
        "error": why.chars().take(500).collect::<String>(),
    });
    WithValue::new(anyhow!(why), value).into()
}

fn invalid<V: Vendor>(verb: Option<&str>, why: String) -> anyhow::Error {
    match verb {
        Some("run") => cannot_start(format!(
            "{why}\nusage: {} run ... < PROMPT",
            row::<V>().program
        )),
        Some("usage") => refuse(None, why),
        _ => command::Usage(format!(
            "{why}\nusage: {} {}|health",
            row::<V>().program,
            VERBS.join("|")
        ))
        .into(),
    }
}

fn str_of<'a>(req: &'a Value, key: &str) -> &'a str {
    req[key].as_str().unwrap_or_default()
}

fn binding_of(req: &Value) -> anyhow::Result<Binding> {
    Binding::from_value(&req["binding"]).map_err(refuse_without_code)
}

fn refuse_without_code(error: String) -> anyhow::Error {
    refuse(None, error)
}

pub fn usage_account(rest: &[String]) -> Option<&str> {
    let account = match rest {
        [flag, account] if flag == "--account" => account.as_str(),
        [one] => one.strip_prefix("--account=")?,
        _ => return None,
    };
    account_ok(account).then_some(account)
}

// new-copy: exception: the four adaptors move to this frame one by one after hgl-ai#8855.
fn usage<V: Vendor>(ctx: &Ctx) -> Result<(), String> {
    let verb = ctx.args.first().map(String::as_str).unwrap_or("");
    let rest = &ctx.args[ctx.args.len().min(1)..];
    let needs_request = matches!(
        verb,
        "login" | "export" | "accepts" | "import" | "where" | "forget"
    );
    match verb {
        "describe" | "health" => {
            if !rest.is_empty() || ctx.request.is_some() {
                return Err(format!("{verb} takes --json alone"));
            }
            return Ok(());
        }
        "usage" => {
            if ctx.request.is_some() {
                return Err("usage takes --account NAME, not a request".into());
            }
            return match usage_account(rest) {
                Some(_) => Ok(()),
                None => Err(format!(
                    "usage: {} usage --account NAME --json",
                    row::<V>().program
                )),
            };
        }
        _ if needs_request => {}
        _ => return Err(format!("not a command: {verb}")),
    }
    if !rest.is_empty() {
        return Err(format!(
            "{verb} takes --request FILE --json: {}",
            rest.join(" ")
        ));
    }
    let req = ctx
        .request
        .as_ref()
        .ok_or_else(|| format!("{verb} needs --request FILE"))?;
    if !req.is_object() {
        return Err("the request is not an object".into());
    }
    let text = |key: &str| {
        req.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let account = || {
        text("account")
            .filter(|account| account_ok(account))
            .map(|_| ())
            .ok_or("the request names no account".to_string())
    };
    let binding = || {
        let binding = req.get("binding").ok_or("the request names no binding")?;
        if binding.get("seat").is_some_and(Value::is_object)
            && binding.get("number").is_some_and(Value::is_u64)
        {
            Ok(())
        } else {
            Err("the request's binding is not a seat and a number".to_string())
        }
    };
    let tags = || {
        let tags = req.get("tags").ok_or("the request has no tags")?;
        let all = ["runtime", "runtime_version", "model", "account"]
            .iter()
            .all(|key| {
                tags.get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            });
        if all {
            Ok(())
        } else {
            Err("the tags need runtime, runtime_version, model and account".to_string())
        }
    };
    let need = |key: &str| {
        text(key)
            .map(|_| ())
            .ok_or_else(|| format!("the request has no {key}"))
    };
    match verb {
        "login" => {
            account()?;
            match text("by") {
                Some("device" | "pasted") => Ok(()),
                _ => Err("the request's by is not device or pasted".into()),
            }
        }
        "export" => {
            account()?;
            binding()?;
            need("session")?;
            need("out")
        }
        "accepts" => {
            account()?;
            tags()?;
            need("model")
        }
        "import" => {
            account()?;
            binding()?;
            tags()?;
            need("in")?;
            if req.get("model").is_some_and(|model| !model.is_string()) {
                return Err("the request's model is not a model's name".into());
            }
            match text("level") {
                Some("full" | "replay") => Ok(()),
                _ => Err("the request's level is not full or replay".into()),
            }
        }
        _ => {
            account()?;
            binding()
        }
    }
}

fn describe<V: Vendor>(vendor: &V, cfg: &V::Config) -> anyhow::Result<Value> {
    let version = vendor.version(cfg).map_err(|failure| {
        refuse(
            failure.not_installed.then_some("not-installed"),
            failure.why,
        )
    })?;
    let row = row::<V>();
    let login_dir = match &row.login_dir {
        Some(name) => json!({"available": true, "how": "env", "name": name}),
        None => json!({"available": false}),
    };
    let proven: Vec<Value> = V::PROVEN
        .iter()
        .map(|(level, from, to)| json!({"level": level, "from": from, "to": to}))
        .collect();
    Ok(json!({
        "runtime": V::RUNTIME,
        "version": version,
        "login_dir": login_dir,
        "proven": proven,
        "fork": false,
    }))
}

pub fn tags_ok(tags: &Value) -> Result<(), String> {
    let runtime = tags["runtime"].as_str().unwrap_or_default();
    if !vendors().iter().any(|row| row.runtime == runtime) {
        return Err(format!("the tags' runtime {runtime} is not one"));
    }
    if !model_ok(tags["model"].as_str().unwrap_or_default()) {
        return Err("the tags' model is not a model's name".into());
    }
    if !account_ok(tags["account"].as_str().unwrap_or_default()) {
        return Err("the tags' account is not an account's name".into());
    }
    Ok(())
}

fn accepts<V: Vendor>(req: &Value) -> anyhow::Result<Value> {
    tags_ok(&req["tags"]).map_err(|why| refuse(Some("bad-tags"), why))?;
    let model = str_of(req, "model");
    if !model_ok(model) {
        return Err(refuse(Some("bad-tags"), "the model is not a model's name"));
    }
    let mut levels = Vec::new();
    for (level, from, to) in V::PROVEN {
        if req["tags"]["runtime"] == V::RUNTIME
            && req["tags"]["model"] == *from
            && model == *to
            && matches!(*level, "full" | "replay")
            && !levels.contains(level)
        {
            levels.push(*level);
        }
    }
    levels.push("task-only");
    Ok(json!({"levels": levels}))
}

pub type Input = Box<dyn BufRead + Send>;

pub fn verb_of(args: &[String]) -> Option<(usize, &str)> {
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => index += 1,
            "--host-file" | "--request" => index += 2,
            arg if arg.starts_with("--host-file=") || arg.starts_with("--request=") => index += 1,
            arg => return Some((index, arg)),
        }
    }
    None
}

pub fn main<V: Vendor>(
    args: &[String],
    input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    main_with(V::default(), args, input, out, err)
}

pub fn main_with<V: Vendor>(
    vendor: V,
    args: &[String],
    mut input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let verb = verb_of(args).map(|(_, verb)| verb);
    let mut flags = args.to_vec();
    let parsed = if matches!(verb, Some("run" | "login")) {
        command::parse_process(args, &mut io::empty())
    } else {
        command::parse_process(args, &mut input)
    }
    .map_err(|error| invalid::<V>(verb, format!("{error:#}")))
    .and_then(|ctx| {
        if verb == Some("health") {
            usage::<V>(&ctx).map_err(|why| invalid::<V>(verb, why))?;
        }
        Ok(ctx)
    });
    if verb != Some("health") && !args.iter().any(|arg| arg == "--json") {
        flags.push("--json".into());
    }
    if verb == Some("login") {
        let frame = Frame {
            vendor,
            paste: Some(Paste::new(input)),
        };
        return command::run_parsed(&frame, &flags, parsed, &mut io::empty(), out, err);
    }
    command::run_parsed(&Frame::new(vendor), &flags, parsed, &mut input, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StandIn {
        installed: bool,
        cancel_paste: RefCell<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl Default for StandIn {
        fn default() -> Self {
            Self {
                installed: true,
                cancel_paste: RefCell::new(None),
            }
        }
    }

    struct Config {
        host: std::path::PathBuf,
        installed: bool,
    }

    impl Vendor for StandIn {
        const RUNTIME: &'static str = "codex";
        const VERSION: &'static str = "9.8.7";
        const PROVEN: &[(&str, &str, &str)] = &[
            ("full", "old", "old"),
            ("replay", "old", "new"),
            ("full", "other", "other"),
        ];
        type Config = Config;
        type Args = Vec<String>;
        type Ready = Vec<String>;

        fn load(&self, host_file: Option<&Path>, _ctx: &Ctx) -> anyhow::Result<Self::Config> {
            let host = host_file
                .map(Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("stand-in.toml"));
            anyhow::ensure!(!host.is_dir(), "the host file is a directory");
            anyhow::ensure!(
                host.file_name().is_none_or(|name| name != "bad.toml"),
                "the host file does not read"
            );
            Ok(Config {
                host,
                installed: self.installed,
            })
        }

        fn version(&self, cfg: &Self::Config) -> Result<String, NotInstalled> {
            if !cfg.installed {
                return Err(NotInstalled {
                    not_installed: true,
                    why: "the stand-in CLI is not installed".into(),
                });
            }
            Ok(cfg
                .host
                .file_name()
                .expect("the test host file has a name")
                .to_string_lossy()
                .into_owned())
        }

        fn parse_run(&self, args: &[String]) -> Result<Self::Args, String> {
            if args.iter().any(|arg| arg == "--bogus") {
                return Err("unknown argument --bogus".into());
            }
            Ok(args.to_vec())
        }

        fn check_run(&self, _cfg: &Self::Config, args: Self::Args) -> Result<Self::Ready, String> {
            if !args
                .iter()
                .any(|arg| arg == "--model" || arg.starts_with("--model="))
            {
                return Err("run needs --model".into());
            }
            Ok(args)
        }

        fn prompt(
            &self,
            _cfg: &Self::Config,
            _ready: &Self::Ready,
            input: &mut dyn BufRead,
        ) -> Result<Vec<u8>, String> {
            use std::io::Read as _;

            let mut prompt = Vec::new();
            input
                .take(17)
                .read_to_end(&mut prompt)
                .map_err(|error| format!("reading the prompt: {error}"))?;
            if prompt.len() > 16 {
                return Err("the stand-in prompt is over 16 bytes".into());
            }
            Ok(prompt)
        }

        fn turn(
            &self,
            _cfg: &Self::Config,
            ready: &Self::Ready,
            prompt: &[u8],
            line: &mut dyn FnMut(&Value),
        ) -> (bool, Value) {
            line(&json!({"line": "started", "args": ready}));
            (
                true,
                json!({
                    "line": "result",
                    "result_ok": true,
                    "prompt": String::from_utf8_lossy(prompt),
                }),
            )
        }

        fn sign_in(
            &self,
            _cfg: &Self::Config,
            account: &str,
            by: &str,
            input: &LoginInput,
            line: &mut dyn FnMut(&Value),
        ) -> Result<Value, Refusal> {
            line(&json!({"line": "code", "code": "ABCD-EFGH"}));
            if account == "refused" {
                return Err(Refusal {
                    code: Some("not-signed-in"),
                    error: "the sign-in was refused".into(),
                });
            }
            let mut pasted = String::new();
            if by == "pasted" {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| Refusal {
                        code: None,
                        error: format!("preparing the pasted code: {error}"),
                    })?;
                if let Some(cancel) = self.cancel_paste.borrow_mut().take() {
                    let cancelled = runtime.block_on(async {
                        tokio::select! {
                            () = input.prepare() => false,
                            _ = cancel => true,
                        }
                    });
                    if cancelled {
                        return Err(Refusal {
                            code: Some("timed-out"),
                            error: "the sign-in was not done in time".into(),
                        });
                    }
                } else {
                    runtime.block_on(input.prepare());
                }
                let mut reader = io::BufReader::new(input);
                reader.read_line(&mut pasted).map_err(|error| Refusal {
                    code: None,
                    error: format!("reading the pasted code: {error}"),
                })?;
            }
            Ok(json!({
                "account": account,
                "by": by,
                "signed_in": true,
                "pasted": pasted.trim_end(),
            }))
        }

        fn usage(&self, _cfg: &Self::Config, account: &str) -> anyhow::Result<Value> {
            if account == "missing" {
                return Err(refuse(Some("no-login"), "no login for the account"));
            }
            Ok(json!({"account": account, "observed": "20270102T000000Z"}))
        }

        fn export(&self, _cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
            Ok(json!({"exported": req["session"], "out": req["out"]}))
        }

        fn import(&self, _cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
            Ok(json!({"session": "new-session", "level": req["level"]}))
        }

        fn place(
            &self,
            _cfg: &Self::Config,
            account: &str,
            binding: &Binding,
        ) -> anyhow::Result<Value> {
            Ok(json!({
                "dir": format!("sessions/{}", binding.key()),
                "account": account,
                "login_files": ["/login/auth.json"],
            }))
        }

        fn forget(
            &self,
            _cfg: &Self::Config,
            account: &str,
            binding: &Binding,
        ) -> anyhow::Result<Value> {
            Ok(json!({"account": account, "forgotten": binding.key()}))
        }

        fn checks(&self, cfg: anyhow::Result<Self::Config>) -> Vec<Check> {
            match cfg {
                Ok(cfg) => vec![Check::ok("settings", cfg.host.display().to_string())],
                Err(error) => vec![Check::fail("settings", format!("{error:#}"), "fix it")],
            }
        }
    }

    fn call_with(
        vendor: StandIn,
        args: &[&str],
        input: Box<dyn BufRead + Send>,
    ) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = main_with(vendor, &args, input, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let (code, out, err) = call_with(
            StandIn::default(),
            args,
            Box::new(io::Cursor::new(input.to_vec())),
        );
        let lines = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, lines, err)
    }

    fn binding() -> Value {
        json!({
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "number": 2,
        })
    }

    fn tags(model: &str) -> Value {
        json!({
            "runtime": "codex",
            "runtime_version": "1",
            "model": model,
            "account": "codex-a",
        })
    }

    #[test]
    fn the_vendor_table_is_embedded_with_its_login_data() {
        let rows = vendors();
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.iter()
                .map(|row| row.runtime.as_str())
                .collect::<Vec<_>>(),
            ["claude", "codex", "agy", "kimi"]
        );
        let codex = rows.iter().find(|row| row.runtime == "codex").unwrap();
        assert_eq!(codex.program, "seat-codex");
        assert_eq!(codex.family, "gpt");
        assert_eq!(codex.login_dir.as_deref(), Some("CODEX_HOME"));
        assert_eq!(codex.login_files, ["auth.json"]);
        let agy = rows.iter().find(|row| row.runtime == "agy").unwrap();
        assert_eq!(agy.login_dir, None);
        assert_eq!(agy.login_files.len(), 3);
    }

    #[test]
    fn describe_and_accepts_use_the_vendor_row_and_proven_levels() {
        let (code, lines, err) = call(&["--host-file", "host.toml", "describe"], b"");
        assert_eq!((code, lines.len(), err.as_str()), (0, 1, ""));
        assert_eq!(
            lines[0],
            json!({
                "runtime": "codex",
                "version": "host.toml",
                "login_dir": {"available": true, "how": "env", "name": "CODEX_HOME"},
                "proven": [
                    {"level": "full", "from": "old", "to": "old"},
                    {"level": "replay", "from": "old", "to": "new"},
                    {"level": "full", "from": "other", "to": "other"},
                ],
                "fork": false,
            })
        );

        let request =
            json!({"account": "codex-b", "tags": tags("old"), "model": "new"}).to_string();
        let (code, lines, _) = call(
            &["accepts", "--host-file", "host.toml", "--request", "-"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(lines, [json!({"levels": ["replay", "task-only"]})]);

        let request =
            json!({"account": "codex-b", "tags": tags("old"), "model": "old"}).to_string();
        let (code, lines, _) = call(
            &["accepts", "--host-file", "host.toml", "--request", "-"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(lines, [json!({"levels": ["full", "task-only"]})]);
    }

    #[test]
    fn run_reads_the_prompt_and_streams_json_without_a_json_flag() {
        let (code, lines, err) = call(
            &["--host-file", "host.toml", "run", "--model", "m"],
            b"a prompt",
        );
        assert_eq!((code, lines.len(), err.as_str()), (0, 2, ""));
        assert_eq!(
            lines[0],
            json!({"line": "started", "args": ["--model", "m"]})
        );
        assert_eq!(
            lines[1],
            json!({"line": "result", "result_ok": true, "prompt": "a prompt"})
        );
    }

    #[test]
    fn login_reads_pasted_input_and_preserves_a_refusal() {
        let scratch = crate::testing::hub_process::OwnedDir::new("kit-frame-login").unwrap();
        let request = |request: Value| {
            let path = scratch.path().join("request.json");
            std::fs::write(&path, request.to_string()).unwrap();
            path.to_string_lossy().into_owned()
        };

        let device = request(json!({"account": "codex-a", "by": "device"}));
        let (code, lines, _) = call(
            &["login", "--request", &device, "--host-file", "host.toml"],
            b"",
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [
                json!({"line": "code", "code": "ABCD-EFGH"}),
                json!({
                    "account": "codex-a",
                    "by": "device",
                    "signed_in": true,
                    "pasted": "",
                }),
            ]
        );

        let pasted = request(json!({"account": "codex-a", "by": "pasted"}));
        let (code, lines, _) = call(
            &["login", "--request", &pasted, "--host-file", "host.toml"],
            b"a pasted code\n",
        );
        assert_eq!(code, 0);
        assert_eq!(lines[1]["pasted"], "a pasted code");

        let refused = request(json!({"account": "refused", "by": "device"}));
        let (code, lines, err) = call(
            &["login", "--request", &refused, "--host-file", "host.toml"],
            b"",
        );
        assert_eq!((code, lines.len()), (1, 2));
        assert_eq!(lines[0]["line"], "code");
        assert_eq!(lines[1]["code"], "not-signed-in");
        assert!(err.contains("the sign-in was refused"));
    }

    #[test]
    fn session_commands_receive_the_request_and_parsed_binding() {
        let request = json!({
            "account": "codex-a",
            "session": "old-session",
            "out": "bundle.json",
            "binding": binding(),
        })
        .to_string();
        let (code, lines, _) = call(
            &["export", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [json!({"exported": "old-session", "out": "bundle.json"})]
        );

        let request = json!({
            "account": "codex-b",
            "binding": binding(),
            "tags": tags("old"),
            "in": "bundle.json",
            "level": "replay",
        })
        .to_string();
        let (code, lines, _) = call(
            &["import", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [json!({"session": "new-session", "level": "replay"})]
        );

        let request = json!({"account": "codex-a", "binding": binding()}).to_string();
        let (code, lines, _) = call(
            &["where", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [json!({
                "dir": "sessions/worker.impl.demo.12.2",
                "account": "codex-a",
                "login_files": ["/login/auth.json"],
            })]
        );

        let (code, lines, _) = call(
            &["forget", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [json!({"account": "codex-a", "forgotten": "worker.impl.demo.12.2"})]
        );
    }

    #[test]
    fn usage_errors_keep_run_and_usage_out_of_exit_two() {
        let (code, lines, err) = call(&["run", "--host-file"], b"");
        assert_eq!((code, lines.len()), (1, 1));
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(err.contains("usage"));

        let (code, lines, err) = call(&["login", "--host-file"], b"");
        assert_eq!((code, lines.len()), (command::EXIT_USAGE, 0));
        assert!(err.contains("usage"));

        let (code, lines, _) = call(&["usage", "--host-file", "host.toml"], b"");
        assert_eq!((code, lines.len()), (1, 1));
        assert!(lines[0]["error"].as_str().unwrap().contains("usage"));

        let (code, lines, _) = call(
            &["usage", "--host-file", "host.toml", "--account", "missing"],
            b"",
        );
        assert_eq!(code, 1);
        assert_eq!(lines[0]["code"], "no-login");
    }

    #[test]
    fn global_options_can_come_before_the_command() {
        assert_eq!(
            verb_of(&[
                "--host-file".into(),
                "h".into(),
                "--json".into(),
                "run".into(),
            ]),
            Some((3, "run"))
        );
        assert_eq!(
            verb_of(&["--request=r".into(), "where".into()]),
            Some((1, "where"))
        );
        assert_eq!(verb_of(&["--json".into()]), None);
    }

    #[test]
    fn login_validation_and_load_failures_keep_their_exit_statuses() {
        let scratch = crate::testing::hub_process::OwnedDir::new("kit-frame-errors").unwrap();
        let request = scratch.path().join("login.json");
        std::fs::write(&request, r#"{"account":"codex-a","by":"email"}"#).unwrap();
        let (code, lines, err) = call(
            &[
                "--host-file",
                scratch.path().to_str().unwrap(),
                "login",
                "--request",
                request.to_str().unwrap(),
            ],
            b"",
        );
        assert_eq!((code, lines.len()), (command::EXIT_USAGE, 0));
        assert!(err.contains("device or pasted"));

        std::fs::write(&request, r#"{"account":"codex-a","by":"device"}"#).unwrap();
        let (code, lines, _) = call(
            &[
                "--host-file",
                scratch.path().to_str().unwrap(),
                "login",
                "--request",
                request.to_str().unwrap(),
            ],
            b"",
        );
        assert_eq!((code, lines.len()), (1, 1));
        assert!(lines[0]["error"].as_str().unwrap().contains("directory"));

        let (code, lines, _) = call(&["describe", "--host-file", "bad.toml"], b"");
        assert_eq!((code, lines.len()), (1, 1));
        assert!(
            lines[0]["error"]
                .as_str()
                .unwrap()
                .contains("does not read")
        );
    }

    #[test]
    fn run_arguments_are_checked_before_settings_and_prompt_input() {
        struct Unread;
        impl std::io::Read for Unread {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                panic!("an invalid run must not read its prompt")
            }
        }
        impl BufRead for Unread {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                panic!("an invalid run must not read its prompt")
            }
            fn consume(&mut self, _amt: usize) {}
        }

        let (code, lines, err) =
            call_with(StandIn::default(), &["run", "--bogus"], Box::new(Unread));
        assert_eq!(code, 1);
        let lines: Vec<Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(
            lines[0]["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("unknown argument --bogus")
        );
        assert!(err.contains("usage"));

        let (code, lines, _) = call_with(
            StandIn::default(),
            &["run", "--host-file", "host.toml"],
            Box::new(Unread),
        );
        assert_eq!(code, 1);
        let lines: Vec<Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            lines[0]["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("run needs --model")
        );
    }

    #[test]
    fn a_prompt_need_not_be_utf8() {
        let (code, lines, _) = call(
            &["run", "--host-file", "host.toml", "--model", "m"],
            &[0xff, 0xfe],
        );
        assert_eq!(code, 0);
        assert_eq!(lines[1]["result_ok"], true);
        assert!(lines[1]["prompt"].as_str().unwrap().contains('\u{fffd}'));
    }

    #[test]
    fn usage_bad_arguments_always_return_json_failure() {
        for args in [
            &["--json", "usage"][..],
            &["usage", "--bogus"][..],
            &["usage", "--host-file"][..],
        ] {
            let (code, lines, _) = call(args, b"");
            assert_eq!((code, lines.len()), (1, 1), "{args:?}");
            assert!(lines[0]["error"].is_string(), "{args:?}: {lines:?}");
        }
    }

    #[test]
    fn stateful_vendors_and_health_use_the_vendor_version() {
        let (code, lines, _) = call_with(
            StandIn {
                installed: false,
                ..StandIn::default()
            },
            &["describe", "--host-file", "host.toml"],
            Box::new(io::empty()),
        );
        assert_eq!(code, 1);
        let value: Value = serde_json::from_str(lines.trim_end()).unwrap();
        assert_eq!(value["code"], "not-installed");

        assert_eq!(Command::version(&Frame::new(StandIn::default())), "9.8.7");
        let (code, out, err) = call_with(
            StandIn::default(),
            &["health", "--host-file", "host.toml"],
            Box::new(io::empty()),
        );
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.starts_with("seat-codex 9.8.7\n"), "{out}");

        let (code, out, err) = call_with(
            StandIn::default(),
            &["health", "--host-file", "host.toml", "--bogus"],
            Box::new(io::empty()),
        );
        assert_eq!((code, out.as_str()), (command::EXIT_USAGE, ""));
        assert!(err.contains("health takes --json alone"));
    }

    #[test]
    fn direct_commands_use_vendor_fallback_and_synchronous_paste_input() {
        let frame = Frame::new(StandIn::default());
        let described = frame
            .run(&Ctx {
                args: vec!["describe".into()],
                ..Ctx::default()
            })
            .unwrap();
        assert_eq!(described.value["version"], "stand-in.toml");

        let request = json!({"account": "codex-a", "by": "pasted"});
        let mut input = io::Cursor::new(b"direct code\n".to_vec());
        let mut out = Vec::new();
        let signed = frame
            .run_with_io(
                &Ctx {
                    args: vec!["login".into()],
                    request: Some(request),
                    ..Ctx::default()
                },
                &mut input,
                &mut out,
            )
            .unwrap();
        assert_eq!(signed.value["signed_in"], true);
        assert_eq!(signed.value["pasted"], "direct code");
    }

    #[test]
    fn login_paste_prepare_cancels_while_stdin_blocks() {
        struct Blocking {
            entered: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl Read for Blocking {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                let _ = self.release.recv();
                Ok(0)
            }
        }
        impl BufRead for Blocking {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                let _ = self.release.recv();
                Ok(&[])
            }
            fn consume(&mut self, _amt: usize) {}
        }

        let scratch = crate::testing::hub_process::OwnedDir::new("kit-frame-paste-cancel").unwrap();
        let request = scratch.path().join("login.json");
        std::fs::write(&request, r#"{"account":"codex-a","by":"pasted"}"#).unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let vendor = StandIn {
            cancel_paste: RefCell::new(Some(entered_rx)),
            ..StandIn::default()
        };
        let input = Blocking {
            entered: Some(entered_tx),
            release: release_rx,
        };
        let (code, out, err) = call_with(
            vendor,
            &[
                "login",
                "--request",
                request.to_str().unwrap(),
                "--host-file",
                "host.toml",
            ],
            Box::new(input),
        );
        // Release the background reader thread only after main_with has already returned.
        drop(release_tx);
        let lines: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!((code, lines.len()), (1, 2));
        assert_eq!(lines[0]["line"], "code");
        assert_eq!(lines[1]["code"], "timed-out");
        assert!(err.contains("not done in time"));
    }
}
