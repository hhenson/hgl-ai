//! `hgl-ai coordinator accounts` CLI parsing, filtering, rendering and relay read (#5495).
use hgl_ai_coordinator::accounts::{self, Asked, Availability};
use hgl_ai_kit::{Hub, command, hub::memory::MemoryHub, testing::relay::PlayedRelay};
use serde_json::{Value, json};
use std::{io, sync::Arc};

const DOC: &str = "doc.coordinator.accounts";
const RULES: &str = "doc.rules.rules";

fn ctx(args: &[&str]) -> command::Ctx {
    command::Ctx {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    }
}

fn sample_rules() -> Value {
    json!({
        "models": {
            "claude-opus-5-5": { "family": "claude" },
            "claude-haiku-5-5": { "family": "claude" },
            "gpt-6.2-sol": { "family": "gpt" },
            "gemini-4-neon": { "family": "gemini" }
        },
        "seat": [
            {
                "name": "controller",
                "role": "controller",
                "account": "claude-ctrl",
                "model": "claude-opus-5-5"
            }
        ]
    })
}

fn sample_accounts() -> Value {
    json!({
        "at": "20261225T120000Z",
        "accounts": {
            "agy-a": {
                "host": "build-1",
                "runtime": "agy",
                "usage": "agy.23456789abcd",
                "open": false,
                "cause": "spent",
                "until": "20261225T180000Z",
                "detail": "account spent",
                "scope": "gemini",
                "window": "5h",
                "workers": 0,
                "models": {
                    "gemini-4-neon": {
                        "open": false,
                        "cause": "spent",
                        "until": "20261225T180000Z",
                        "detail": "account spent",
                        "workers": 0
                    }
                }
            },
            "claude-a": {
                "host": "build-1",
                "runtime": "claude",
                "usage": "claude.0123456789ab",
                "open": true,
                "workers": 3,
                "limit": 5,
                "models": {
                    "claude-opus-5-5": {
                        "open": false,
                        "cause": "stop",
                        "until": "20261226T060000Z",
                        "detail": "all week is 81% used (rotation limit 80%)",
                        "workers": 2
                    },
                    "claude-haiku-5-5": {
                        "open": true,
                        "workers": 1,
                        "limit": 2
                    }
                }
            },
            "claude-ctrl": {
                "host": "build-2",
                "runtime": "claude",
                "open": false,
                "cause": "off",
                "detail": "no row of the mix offers it",
                "workers": 1,
                "models": {}
            },
            "codex-a": {
                "host": "build-2",
                "runtime": "codex",
                "usage": "codex.123456789abc",
                "open": true,
                "workers": 1,
                "limit": 4,
                "models": {
                    "gpt-6.2-sol": {
                        "open": true,
                        "workers": 1,
                        "limit": 4
                    }
                }
            }
        }
    })
}

async fn seeded_hub() -> (MemoryHub, Arc<dyn Hub>) {
    let (memory, _) = MemoryHub::scripted();
    let rules = memory.connect("rules");
    rules.doc_create(RULES, sample_rules()).await.unwrap();
    let coord = memory.connect("coordinator");
    coord.doc_create(DOC, sample_accounts()).await.unwrap();
    let reader: Arc<dyn Hub> = Arc::new(memory.connect("operator"));
    (memory, reader)
}

#[test]
fn argument_parsing_accepts_valid_forms_and_rejects_bad_invocations_with_usage() {
    let got = accounts::asked(&ctx(&["accounts"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let got = accounts::asked(&ctx(&["coordinator", "accounts"])).unwrap();
    assert_eq!(got, Some(Asked::default()));
    let args = ["accounts", "--family", "claude", "--available"];
    let got = accounts::asked(&ctx(&args)).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            family: Some("claude".into()),
            availability: Some(Availability::Available),
        })
    );
    let args = ["coordinator", "accounts", "--blocked", "--family=gpt"];
    let got = accounts::asked(&ctx(&args)).unwrap();
    assert_eq!(
        got,
        Some(Asked {
            family: Some("gpt".into()),
            availability: Some(Availability::Blocked),
        })
    );
    // Unrelated verbs return None so other handlers run.
    for other in [
        &[][..],
        &["serve"],
        &["coordinator"],
        &["why", "hgl-ai#1"],
        &["again", "d-1", "--reason", "go"],
    ] {
        let got = accounts::asked(&ctx(other)).unwrap();
        assert_eq!(got, None, "{other:?}");
    }

    // --request is refused with Usage before touching the hub.
    let mut with_req = ctx(&["accounts"]);
    with_req.request = Some(json!({}));
    let err = accounts::asked(&with_req).unwrap_err();
    let code = command::exit_code_for(&err);
    assert_eq!(code, command::EXIT_USAGE);
    let msg = err.to_string();
    assert!(msg.contains("no request file"), "{msg}");

    for bad in [
        &["accounts", "--available", "--blocked"][..],
        &["accounts", "--blocked", "--available"],
        &["accounts", "--available", "--available"],
        &["accounts", "--blocked", "--blocked"],
        &["accounts", "--family", "claude", "--family", "gpt"],
        &["accounts", "--family"],
        &["accounts", "--family", ""],
        &["accounts", "--family="],
        &["accounts", "--family", "   "],
        &["accounts", "--family", "--blocked"],
        &["accounts", "--available=true"],
        &["accounts", "--unknown"],
        &["accounts", "extra"],
    ] {
        let err = accounts::asked(&ctx(bad)).unwrap_err();
        let code = command::exit_code_for(&err);
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}");
        let msg = err.to_string();
        assert!(msg.contains("coordinator accounts"), "{bad:?}: {msg}");
    }
}

#[tokio::test]
async fn missing_document_returns_clear_message_and_null_empty_json() {
    let (memory, _) = MemoryHub::scripted();
    let reader = memory.connect("operator");
    let done = accounts::show(&reader, &Asked::default()).await.unwrap();
    let text = &done.text;
    assert!(text.contains("is absent"), "{text}");
    let want = json!({ "at": null, "accounts": [] });
    assert_eq!(done.value, want);
}

#[tokio::test]
async fn published_empty_document_and_signed_out_without_duplicate_cause() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");
    let rev = coord
        .doc_create(DOC, json!({ "at": "20261225T120000Z", "accounts": {} }))
        .await
        .unwrap();
    let empty = accounts::show(&reader, &Asked::default()).await.unwrap();
    let text = &empty.text;
    assert!(text.contains("no accounts"), "{text}");
    let want = json!({ "at": "20261225T120000Z", "accounts": [] });
    assert_eq!(empty.value, want);

    coord
        .doc_update(
            DOC,
            json!({
                "at": "20261225T120500Z",
                "accounts": {
                    "acct-out": {
                        "host": "host-a",
                        "runtime": "kimi",
                        "open": false,
                        "cause": "signed-out",
                        "detail": "signed-out",
                        "workers": 0,
                        "models": {}
                    }
                }
            }),
            rev,
        )
        .await
        .unwrap();
    let done = accounts::show(&reader, &Asked::default()).await.unwrap();
    let text = &done.text;
    assert_eq!(done.value["accounts"][0]["reason"], "signed-out");
    assert!(!text.contains("signed-out: "), "{text}");
}

#[tokio::test]
async fn table_json_and_filters_match_published_document() {
    let (_memory, reader) = seeded_hub().await;

    let hub = reader.as_ref();
    let all = accounts::show(hub, &Asked::default()).await.unwrap();
    assert_eq!(all.value["at"], "20261225T120000Z");
    let names: Vec<&str> = all.value["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["account"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["agy-a", "claude-a", "claude-ctrl", "codex-a"]);
    let lines: Vec<&str> = all.text.lines().collect();
    assert_eq!(lines.len(), 5, "{}", all.text);
    assert!(lines[0].contains("ACCOUNT") && lines[0].contains("FAMILY"));
    assert!(lines[0].contains("STATE") && lines[0].contains("SEATS"));
    assert!(lines[0].contains("REASON"));
    assert!(
        lines[1].contains("agy-a")
            && lines[1].contains("gemini")
            && lines[1].contains("blocked")
            && lines[1].contains("spent: account spent (until 20261225T180000Z)"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].contains("claude-a")
            && lines[2].contains("claude")
            && lines[2].contains("available")
            && lines[2].contains("3/5")
            && lines[2].contains("claude-opus-5-5: stop (until 20261226T060000Z)"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].contains("claude-ctrl")
            && lines[3].contains("claude")
            && lines[3].contains("blocked")
            && lines[3].contains("off: no row of the mix offers it"),
        "{}",
        lines[3]
    );
    assert!(
        lines[4].contains("codex-a")
            && lines[4].contains("gpt")
            && lines[4].contains("available")
            && lines[4].contains("1/4"),
        "{}",
        lines[4]
    );

    // Filter by --available.
    let available = accounts::show(
        hub,
        &Asked {
            family: None,
            availability: Some(Availability::Available),
        },
    )
    .await
    .unwrap();
    let avail_names: Vec<&str> = available.value["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["account"].as_str().unwrap())
        .collect();
    assert_eq!(avail_names, ["claude-a", "codex-a"]);

    // Filter by --blocked.
    let blocked = accounts::show(
        hub,
        &Asked {
            family: None,
            availability: Some(Availability::Blocked),
        },
    )
    .await
    .unwrap();
    let blocked_names: Vec<&str> = blocked.value["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["account"].as_str().unwrap())
        .collect();
    assert_eq!(blocked_names, ["agy-a", "claude-ctrl"]);

    // Filter by --family combined with --available.
    let claude_open = accounts::show(
        hub,
        &Asked {
            family: Some("claude".into()),
            availability: Some(Availability::Available),
        },
    )
    .await
    .unwrap();
    let list = claude_open.value["accounts"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    let row = &list[0];
    assert_eq!(row["account"], "claude-a");
    assert_eq!(row["gets_work"], true);
    assert_eq!(row["seats"]["used"], 3);
    assert_eq!(row["seats"]["limit"], 5);

    // Filter leaving no matches.
    let none = accounts::show(
        hub,
        &Asked {
            family: Some("kimi".into()),
            availability: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(none.value["accounts"], json!([]));
    let text = &none.text;
    assert!(text.contains("no matching accounts"), "{text}");
}

#[tokio::test]
async fn untrusted_text_is_redacted_and_escaped_and_missing_rules_stays_readable() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let secret = ["sk-", "ant-secret0123456789abcdef"].concat();
    let home = ["/", "home", "/alice/keys/id"].concat();
    let detail = format!("hold line1\n\x1b[31m {secret} {home}");
    coord
        .doc_create(
            DOC,
            json!({
                "at": "20261225T120000Z",
                "accounts": {
                    "acct-a": {
                        "host": "host-a",
                        "runtime": "claude",
                        "open": false,
                        "cause": "hold",
                        "detail": detail,
                        "workers": 0,
                        "models": {}
                    }
                }
            }),
        )
        .await
        .unwrap();
    let reader = memory.connect("operator");
    let done = accounts::show(&reader, &Asked::default()).await.unwrap();
    let text = &done.text;
    assert!(!text.contains(&secret), "{text}");
    assert!(!text.contains(&home), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.contains("[redacted]"), "{text}");
    let json_text = done.value.to_string();
    assert!(!json_text.contains(&secret), "{json_text}");
    assert!(!json_text.contains(&home), "{json_text}");
    assert_eq!(done.value["accounts"][0]["family"], Value::Null);
}

#[tokio::test]
async fn works_through_a_turns_relay_without_a_host_file() {
    let (memory, _) = seeded_hub().await;
    let bridge: Arc<dyn Hub> = Arc::new(memory.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "deputy", "deputy", &[])
        .await
        .unwrap();
    let turn = command::Ctx {
        args: ["coordinator", "accounts", "--family", "gemini"]
            .map(str::to_owned)
            .to_vec(),
        env: relay.env(),
        ..Default::default()
    };
    let filter = accounts::asked(&turn).unwrap().unwrap();
    let hub = command::hub(&turn, || anyhow::bail!("a turn reads no host file"))
        .await
        .unwrap();
    let done = accounts::show(hub.as_ref(), &filter).await.unwrap();
    let list = done.value["accounts"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["account"], "agy-a");
    assert_eq!(list[0]["state"], "blocked");
    assert!(!relay.exchanges().is_empty());
}

struct PanicRead;

impl io::Read for PanicRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("stdin must not be read when --request is rejected");
    }
}

struct AccountsCmd {
    hub: Arc<dyn Hub>,
    runtime: tokio::runtime::Runtime,
    runs: std::cell::Cell<usize>,
}

impl command::Command for AccountsCmd {
    fn unit(&self) -> &str {
        "coordinator"
    }

    fn version(&self) -> &str {
        "test"
    }

    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        let filter = accounts::asked(ctx)?.expect("accounts command");
        self.runs.set(self.runs.get() + 1);
        let read = accounts::show(self.hub.as_ref(), &filter);
        self.runtime.block_on(read)
    }
}

fn run_cmd(cmd: &AccountsCmd, args: &[&str], stdin: &mut dyn io::Read) -> (i32, String, String) {
    use command::run_parsed;
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let parsed = accounts::parse_args(&args, stdin);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_parsed(cmd, &args, parsed, stdin, &mut out, &mut err);
    let text = |b| String::from_utf8(b).unwrap();
    (code, text(out), text(err))
}

#[test]
fn command_path_selects_text_or_json_and_rejects_raw_duplicates_and_request() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_memory, reader) = runtime.block_on(seeded_hub());
    let cmd = AccountsCmd {
        hub: reader,
        runtime,
        runs: std::cell::Cell::new(0),
    };

    // Text mode prints the table and not JSON.
    let args = ["coordinator", "accounts"];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.starts_with("ACCOUNT"), "{out}");
    assert!(out.contains("claude-a"), "{out}");
    assert!(out.contains("agy-a"), "{out}");
    assert!(serde_json::from_str::<Value>(&out).is_err());

    // --json mode prints valid JSON with filtered accounts.
    let args = [
        "coordinator",
        "accounts",
        "--family",
        "claude",
        "--available",
        "--json",
    ];
    let (code, out, err) = run_cmd(&cmd, &args, &mut io::empty());
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["at"], "20261225T120000Z");
    let list = parsed["accounts"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["account"], "claude-a");

    // Raw duplicate global flags and --request fail with EXIT_USAGE before touching hub or stdin.
    let before = cmd.runs.get();
    for bad in [
        &["accounts", "--json", "--json"][..],
        &["--json", "coordinator", "accounts", "--json"],
        &["accounts", "--host-file", "a", "--host-file", "b"],
        &["accounts", "--host-file"],
        &["accounts", "--request", "missing.json"],
        &["accounts", "--request=missing.json"],
        &["accounts", "--request"],
        &["--request", "missing.json", "accounts"],
    ] {
        let (code, out, err) = run_cmd(&cmd, bad, &mut io::empty());
        assert_eq!(code, command::EXIT_USAGE, "{bad:?}: {err}");
        assert_eq!(out, "", "{bad:?}");
        assert!(err.contains("coordinator accounts"), "{err}");
    }
    let req_stdin = ["accounts", "--request", "-"];
    let (code, out, err) = run_cmd(&cmd, &req_stdin, &mut PanicRead);
    assert_eq!(code, command::EXIT_USAGE, "{err}");
    assert_eq!(out, "");
    assert!(err.contains("no request file"), "{err}");
    assert_eq!(cmd.runs.get(), before);

    // Non-accounts invocations are ignored by check_raw.
    let other: Vec<String> = ["why", "hgl-ai#1", "--json", "--json"]
        .map(str::to_owned)
        .to_vec();
    assert!(!accounts::check_raw(&other).unwrap());
}

#[tokio::test]
async fn family_filter_fails_clearly_when_rules_missing_or_denied() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    coord.doc_create(DOC, sample_accounts()).await.unwrap();
    let reader = memory.connect("operator");
    let filter = Asked {
        family: Some("gpt".into()),
        availability: None,
    };

    // Rules document not published.
    let err = accounts::show(&reader, &filter).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("filtering is unavailable"), "{msg}");
    assert!(msg.contains("not published"), "{msg}");

    // Rules document present, but reader is denied access to it.
    let rules = memory.connect("rules");
    rules.doc_create(RULES, sample_rules()).await.unwrap();
    memory.reads("operator", &[DOC.to_owned()]);
    let err = accounts::show(&reader, &filter).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("filtering is unavailable"), "{msg}");
    assert!(msg.contains("cannot be read"), "{msg}");

    // Without --family, the accounts view still succeeds when rules are denied.
    let done = accounts::show(&reader, &Asked::default()).await.unwrap();
    let list = done.value["accounts"].as_array().unwrap();
    assert_eq!(list.len(), 4);
}

#[tokio::test]
async fn colliding_redacted_models_and_malformed_doc_errors_are_safe() {
    let (memory, _) = MemoryHub::scripted();
    let coord = memory.connect("coordinator");
    let reader = memory.connect("operator");
    let m1 = ["ghp_", "1111111111111111"].concat();
    let m2 = ["ghp_", "2222222222222222"].concat();
    let mut raw_models = serde_json::Map::new();
    let stopped = json!({
        "open": false,
        "cause": "stop",
        "until": "20261226T000000Z",
        "workers": 0
    });
    let open = json!({ "open": true, "workers": 1 });
    raw_models.insert(m1.clone(), stopped);
    raw_models.insert(m2.clone(), open);
    let rev = coord
        .doc_create(
            DOC,
            json!({
                "at": "20261225T120000Z",
                "accounts": {
                    "acct-a": {
                        "host": "host-a",
                        "runtime": "claude",
                        "open": true,
                        "workers": 1,
                        "models": raw_models
                    }
                }
            }),
        )
        .await
        .unwrap();
    let done = accounts::show(&reader, &Asked::default()).await.unwrap();
    let models = done.value["accounts"][0]["models"].as_object().unwrap();
    assert_eq!(models.len(), 2, "{models:?}");
    assert!(models.contains_key("[redacted]"));
    assert!(models.contains_key("[redacted]#2"));
    let reason = done.value["accounts"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("stop"), "{reason}");
    assert!(!done.value.to_string().contains(&m1));
    assert!(!done.value.to_string().contains(&m2));

    // Malformed document diagnostic redacts untrusted values and escapes controls.
    let secret = ["sk-", "ant-secret0123456789abcdef"].concat();
    let bad_workers = format!("bad\n\x1b[31m {secret}");
    coord
        .doc_update(
            DOC,
            json!({
                "at": "20261225T120000Z",
                "accounts": {
                    "acct-a": {
                        "host": "host-a",
                        "runtime": "claude",
                        "open": true,
                        "workers": bad_workers,
                        "models": {}
                    }
                }
            }),
            rev,
        )
        .await
        .unwrap();
    let err = accounts::show(&reader, &Asked::default())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains(&secret), "{msg}");
    assert!(!msg.contains('\x1b'), "{msg}");
    assert!(!msg.contains('\n'), "{msg}");
    assert!(msg.contains("[redacted]"), "{msg}");
}
