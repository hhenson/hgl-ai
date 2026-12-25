//! `hgl-ai coordinator accounts` CLI parsing, filtering, rendering and relay read (#5495).
use hgl_ai_coordinator::accounts::{self, Asked, Availability};
use hgl_ai_kit::{Hub, command, hub::memory::MemoryHub, testing::relay::PlayedRelay};
use serde_json::{Value, json};
use std::sync::Arc;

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
