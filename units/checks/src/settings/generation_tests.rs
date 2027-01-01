use super::*;
use crate::source::Mem;

fn generated(head: Mem) -> Vec<String> {
    let mut out = Report::new("settings");
    let rows = generate(&head, &head.paths().unwrap(), &mut out).unwrap();
    out.finish().unwrap();
    rows
}

#[test]
fn runtime_fallbacks_need_no_list_edit() {
    let rows = generated(Mem::new([
        (
            "units/builder/service-readers.tsv",
            "builder/lane:Settings\t-",
        ),
        (
            "units/builder/src/lane.rs",
            r#"
            struct Settings {
                /// setting: 8 << 30 | no | move: retained source archive and tree budget, zero keeps only active trees #7614
                source_cache_bytes: Option<u64>,
                /// setting: 1024 | no | move: first-parent commits per C++ cache seed lookup page #7614
                cxx_history_rows: Option<std::num::NonZeroU16>,
            }
        "#,
        ),
        (
            "units/lander/service-readers.tsv",
            "lander/settings:Figures\tfigures",
        ),
        (
            "units/lander/src/settings.rs",
            r#"
            #[serde(default)]
            struct Figures {
                /// setting: 1 | file | move: consecutive event positions saved together including the delivery #7621
                evidence_batch: usize,
            }
        "#,
        ),
    ]));
    assert_eq!(
        rows,
        [
            "builder\tcxx_history_rows\t1024\tservice\tno\tmove: first-parent commits per C++ cache seed lookup page #7614\tbuilder/lane:Settings",
            "builder\tsource_cache_bytes\t8 << 30\tservice\tno\tmove: retained source archive and tree budget, zero keeps only active trees #7614\tbuilder/lane:Settings",
            "lander\tfigures.evidence_batch\t1\tservice\tfile\tmove: consecutive event positions saved together including the delivery #7621\tlander/settings:Figures",
        ]
    );
}

#[test]
fn removal_drops_service_rows_only() {
    let fixed = "demo\ta\t1\tconstant\tno\tmove: limit\tdemo/main:A\ndemo\tb\t2\trepository\tno\trights: path\tconfig\ndemo\tc\t3\trules\tyes\trules: policy\trules";
    let tree = |source| {
        generated(Mem::new([
            (LIST, fixed),
            (
                "units/demo/settings.tsv",
                "demo\td\t4\tservice\tno\tmove: old\tdemo/main:Settings",
            ),
            ("units/demo/service-readers.tsv", "demo/main:Settings\t-"),
            ("units/demo/src/main.rs", source),
        ]))
    };
    let rows = tree("struct Settings { d: u32,\n /// setting: move: quota\n e: Option<u32> }");
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[4],
        "demo\te\tnone\tservice\tno\tmove: quota\tdemo/main:Settings"
    );
    assert_eq!(tree("struct Settings {}").join("\n"), fixed);
}

#[test]
fn missing_or_invalid_reason_identifies_reader_and_wire_path() {
    for note in ["", "/// setting: move:", "/// setting: unknown: why"] {
        let source = format!("struct Limits {{\n{note}\n#[serde(rename=\"page\")] count: u32 }}");
        let head = Mem::new([
            ("units/demo/service-readers.tsv", "demo/main:Limits\tapi"),
            ("units/demo/src/main.rs", source.as_str()),
        ]);
        let mut out = Report::new("units");
        check(&head, &head.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 1);
        assert!(
            out.findings()[0]
                .message
                .contains("demo/main:Limits field api.page ")
        );
        assert!(!out.findings()[0].advisory);
    }
}

#[test]
fn module_notes_cover_calls_and_distinguish_shared_paths() {
    let rows = generated(Mem::new([
        (
            "units/demo/service-readers.tsv",
            "demo/main:Limits\ta\ndemo/main:Limits\tb\ndemo/main:@\t-",
        ),
        (
            "units/demo/src/main.rs",
            r#"
            //! setting Limits b.max: 9 | file | move: alternate limit
            //! setting get host: required | no | rights: destination
            //! setting Every beat: move: heartbeat
            struct Limits {
                /// setting: move: zero disables
                #[serde(default)]
                max: u64,
            }
            /// setting: move: retry delay
            const WAIT: Wait = Wait { name: "retry", default: 3 };
            fn read() {
                table.get("host");
                Every::new(file, "beat", 5, 10);
            }
        "#,
        ),
    ]));
    assert_eq!(
        rows,
        [
            "demo\ta.max\t0\tservice\tno\tmove: zero disables\tdemo/main:Limits",
            "demo\tb.max\t9\tservice\tfile\tmove: alternate limit\tdemo/main:Limits",
            "demo\tbeat\t5s\tservice\tfile\tmove: heartbeat\tdemo/main:Every",
            "demo\thost\trequired\tservice\tno\trights: destination\tdemo/main:get",
            "demo\tretry\t3\tservice\tfile\tmove: retry delay\tdemo/main:@WAIT",
        ]
    );
}

fn settings_tree(source: &str) -> Mem {
    Mem::new([
        ("units/demo/service-readers.tsv", "demo/main:Settings\t-"),
        ("units/demo/src/main.rs", source),
    ])
}

#[test]
fn platform_declarations_check_each_reason_and_merge_effective_values() {
    let unix = "#[cfg(unix)] struct Settings {\n/// setting: 4 | no | move: quota\nlimit: u32 }";
    let windows =
        "#[cfg(windows)] struct Settings {\n/// setting: 9 | file | move: quota\nlimit: u32 }";
    for source in [format!("{unix}\n{windows}"), format!("{windows}\n{unix}")] {
        for (case, expected) in [
            (source.clone(), "has conflicting metadata"),
            (
                source.replace("/// setting: 9 | file | move: quota", ""),
                "needs a setting reason",
            ),
            (
                source.replace("9 | file | move: quota", "move:"),
                "needs a valid setting reason",
            ),
        ] {
            let head = settings_tree(&case);
            let mut out = Report::new("units");
            check(&head, &head.paths().unwrap(), &mut out).unwrap();
            assert_eq!(out.findings().len(), 1);
            assert!(
                out.findings()[0]
                    .message
                    .contains(&format!("demo/main:Settings field limit {expected}"))
            );
            assert!(!out.findings()[0].advisory);
        }
        assert_eq!(
            generated(settings_tree(&source.replace("9 | file", "9 | no"))),
            ["demo\tlimit\tvaries\tservice\tno\tmove: quota\tdemo/main:Settings"]
        );
        let common =
            format!("//! setting Settings limit: varies | file | move: platform quota\n{source}");
        assert_eq!(
            generated(settings_tree(&common)),
            ["demo\tlimit\tvaries\tservice\tfile\tmove: platform quota\tdemo/main:Settings"]
        );
    }
}

#[test]
fn field_defaults_precede_the_container_factory() {
    let source = r#"
        #[serde(default = "make_settings")]
        struct Settings {
            /// setting: move: quota
            a: u32,
            /// setting: move: quota
            #[serde(default = "make_limit")]
            b: u32,
            /// setting: move: quota
            #[serde(default)]
            c: u32,
        }
    "#;
    assert_eq!(
        generated(settings_tree(source)),
        [
            "demo\ta\tmake_settings\tservice\tno\tmove: quota\tdemo/main:Settings",
            "demo\tb\tmake_limit\tservice\tno\tmove: quota\tdemo/main:Settings",
            "demo\tc\t0\tservice\tno\tmove: quota\tdemo/main:Settings",
        ]
    );
    let bare = source.replace("default = \"make_settings\"", "default");
    assert_eq!(
        generated(settings_tree(&bare))[0],
        "demo\ta\ttype default\tservice\tno\tmove: quota\tdemo/main:Settings"
    );
}

#[test]
fn reasons_keep_pipes_after_each_supported_prefix() {
    for prefix in ["", "required | no | ", "demo | required | no | "] {
        let source = format!(
            "struct Settings {{\n/// setting: {prefix}move: read | write | execute mask\nmode: u32 }}"
        );
        assert_eq!(
            generated(settings_tree(&source)),
            [
                "demo\tmode\trequired\tservice\tno\tmove: read | write | execute mask\tdemo/main:Settings"
            ]
        );
    }
}

#[test]
fn qualified_default_is_not_a_reason_tag() {
    let source = "struct Settings {\n/// setting: rules::DEFAULT_LIMIT | file | move: read | write quota\nlimit: u32 }";
    assert_eq!(
        generated(settings_tree(source)),
        [
            "demo\tlimit\trules::DEFAULT_LIMIT\tservice\tfile\tmove: read | write quota\tdemo/main:Settings"
        ]
    );
    let head = settings_tree(&source.replace("read | write quota", ""));
    let mut out = Report::new("units");
    check(&head, &head.paths().unwrap(), &mut out).unwrap();
    assert_eq!(out.findings().len(), 1);
    assert!(
        out.findings()[0]
            .message
            .contains("field limit needs a valid setting reason")
    );
    assert!(!out.findings()[0].advisory);
}

#[test]
fn platform_comparison_ignores_legacy_padding_and_preserves_the_row() {
    let source = "#[cfg(unix)] struct Settings { limit: u32 }
        #[cfg(windows)] struct Settings {
            /// setting: 4 | no | move: quota
            limit: u32
        }";
    let legacy = "demo\tlimit\t4 \tservice\t no\tmove: quota \tdemo/main:Settings";
    let tree = |row| {
        Mem::new([
            ("units/demo/service-readers.tsv", "demo/main:Settings\t-"),
            ("units/demo/src/main.rs", source),
            (LIST, row),
        ])
    };
    assert_eq!(generated(tree(legacy)), [legacy]);
    let different = legacy.replace("4 ", "9 ");
    assert_eq!(
        generated(tree(&different)),
        ["demo\tlimit\tvaries\tservice\tno\tmove: quota\tdemo/main:Settings"]
    );
}
