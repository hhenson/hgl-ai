//! The command frame shared by seat adaptors. A vendor supplies settings and the
//! operations of its CLI; the kit owns dispatch, request validation and JSON output.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::marker::PhantomData;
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
const MAX_PROMPT: usize = 16 << 20;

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
    const PROVEN: &[(&str, &str, &str)] = &[];
    type Config;

    fn load(host_file: &Path, ctx: &Ctx) -> anyhow::Result<Self::Config>;

    fn look(host_file: &Path, ctx: &Ctx) -> anyhow::Result<Self::Config> {
        Self::load(host_file, ctx)
    }

    fn version(cfg: &Self::Config) -> Result<String, NotInstalled>;

    fn turn(
        cfg: &Self::Config,
        args: &[String],
        prompt: &str,
        line: &mut dyn FnMut(&Value),
    ) -> (bool, Value);

    fn sign_in(
        cfg: &Self::Config,
        account: &str,
        by: &str,
        line: &mut dyn FnMut(&Value),
    ) -> Result<Value, Refusal>;

    fn usage(cfg: &Self::Config, account: &str) -> anyhow::Result<Value>;
    fn export(cfg: &Self::Config, req: &Value) -> anyhow::Result<Value>;
    fn import(cfg: &Self::Config, req: &Value) -> anyhow::Result<Value>;

    fn place(cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value>;

    fn forget(cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value>;

    fn checks(cfg: anyhow::Result<Self::Config>) -> Vec<Check>;
}

struct Frame<V>(PhantomData<V>);

impl<V> Default for Frame<V> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<V: Vendor> Frame<V> {
    fn config_by(
        &self,
        ctx: &Ctx,
        load: fn(&Path, &Ctx) -> anyhow::Result<V::Config>,
    ) -> anyhow::Result<V::Config> {
        let host = match &ctx.host_file {
            Some(path) => path.clone(),
            None => crate::settings::host_file_from(|key| ctx.env.get(OsStr::new(key)).cloned())?,
        };
        load(&host, ctx)
    }

    fn config(&self, ctx: &Ctx) -> anyhow::Result<V::Config> {
        self.config_by(ctx, V::load)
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
        let cfg = self
            .config(ctx)
            .map_err(|e| cannot_start(format!("{e:#}")))?;
        let prompt = command::read_bounded(input, "the prompt", MAX_PROMPT)
            .map_err(|e| cannot_start(format!("{e:#}")))?;
        let mut written = Ok(());
        let (success, value) = V::turn(&cfg, &ctx.args[1..], &prompt, &mut |value| {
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

    fn sign_in(&self, cfg: &V::Config, req: &Value, out: &mut dyn Write) -> anyhow::Result<Value> {
        let account = str_of(req, "account");
        let by = str_of(req, "by");
        let mut written = Ok(());
        let signed = V::sign_in(cfg, account, by, &mut |value| {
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
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        V::checks(self.config_by(ctx, V::look))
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
            Some("login") => self.sign_in(&cfg, req, out)?,
            Some("describe") => describe::<V>(&cfg)?,
            Some("usage") => V::usage(&cfg, usage_account(&ctx.args[1..]).unwrap())?,
            Some("export") => V::export(&cfg, req)?,
            Some("accepts") => accepts::<V>(req)?,
            Some("import") => V::import(&cfg, req)?,
            Some("where") => {
                let binding = binding_of(req)?;
                V::place(&cfg, str_of(req, "account"), &binding)?
            }
            Some("forget") => {
                let binding = binding_of(req)?;
                V::forget(&cfg, str_of(req, "account"), &binding)?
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

fn describe<V: Vendor>(cfg: &V::Config) -> anyhow::Result<Value> {
    let version = V::version(cfg).map_err(|failure| {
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

fn tags_ok(tags: &Value) -> Result<(), String> {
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
    mut input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let verb = verb_of(args).map(|(_, verb)| verb);
    let mut flags = args.to_vec();
    let parsed = if verb == Some("run") {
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
    command::run_parsed(&Frame::<V>::default(), &flags, parsed, &mut input, out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct StandIn;

    struct Config {
        host: std::path::PathBuf,
    }

    impl Vendor for StandIn {
        const RUNTIME: &'static str = "codex";
        const PROVEN: &[(&str, &str, &str)] = &[
            ("full", "old", "old"),
            ("replay", "old", "new"),
            ("full", "other", "other"),
        ];
        type Config = Config;

        fn load(host_file: &Path, _ctx: &Ctx) -> anyhow::Result<Self::Config> {
            Ok(Config {
                host: host_file.to_path_buf(),
            })
        }

        fn version(cfg: &Self::Config) -> Result<String, NotInstalled> {
            Ok(cfg
                .host
                .file_name()
                .expect("the test host file has a name")
                .to_string_lossy()
                .into_owned())
        }

        fn turn(
            _cfg: &Self::Config,
            args: &[String],
            prompt: &str,
            line: &mut dyn FnMut(&Value),
        ) -> (bool, Value) {
            line(&json!({"line": "started", "args": args}));
            (
                true,
                json!({"line": "result", "result_ok": true, "prompt": prompt}),
            )
        }

        fn sign_in(
            _cfg: &Self::Config,
            account: &str,
            by: &str,
            line: &mut dyn FnMut(&Value),
        ) -> Result<Value, Refusal> {
            line(&json!({"line": "code", "code": "ABCD-EFGH"}));
            if by == "pasted" {
                return Err(Refusal {
                    code: Some("not-signed-in"),
                    error: "the pasted code was refused".into(),
                });
            }
            Ok(json!({"account": account, "by": by, "signed_in": true}))
        }

        fn usage(_cfg: &Self::Config, account: &str) -> anyhow::Result<Value> {
            if account == "missing" {
                return Err(refuse(Some("no-login"), "no login for the account"));
            }
            Ok(json!({"account": account, "observed": "20270102T000000Z"}))
        }

        fn export(_cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
            Ok(json!({"exported": req["session"], "out": req["out"]}))
        }

        fn import(_cfg: &Self::Config, req: &Value) -> anyhow::Result<Value> {
            Ok(json!({"session": "new-session", "level": req["level"]}))
        }

        fn place(_cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value> {
            Ok(json!({
                "dir": format!("sessions/{}", binding.key()),
                "account": account,
                "login_files": ["/login/auth.json"],
            }))
        }

        fn forget(_cfg: &Self::Config, account: &str, binding: &Binding) -> anyhow::Result<Value> {
            Ok(json!({"account": account, "forgotten": binding.key()}))
        }

        fn checks(cfg: anyhow::Result<Self::Config>) -> Vec<Check> {
            match cfg {
                Ok(cfg) => vec![Check::ok("settings", cfg.host.display().to_string())],
                Err(error) => vec![Check::fail("settings", format!("{error:#}"), "fix it")],
            }
        }
    }

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = main::<StandIn>(
            &args,
            Box::new(io::Cursor::new(input.to_vec())),
            &mut out,
            &mut err,
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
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
    fn login_streams_its_code_and_preserves_a_refusal() {
        let request = json!({"account": "codex-a", "by": "device"}).to_string();
        let (code, lines, _) = call(
            &["login", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!(code, 0);
        assert_eq!(
            lines,
            [
                json!({"line": "code", "code": "ABCD-EFGH"}),
                json!({"account": "codex-a", "by": "device", "signed_in": true}),
            ]
        );

        let request = json!({"account": "codex-a", "by": "pasted"}).to_string();
        let (code, lines, err) = call(
            &["login", "--request", "-", "--host-file", "host.toml"],
            request.as_bytes(),
        );
        assert_eq!((code, lines.len()), (1, 2));
        assert_eq!(lines[0]["line"], "code");
        assert_eq!(lines[1]["code"], "not-signed-in");
        assert!(err.contains("the pasted code was refused"));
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
}
