//! A paused Tokio runtime may advance during a real child process (#5808).
//! Scan both tiers. Only diagnose calls visible in the test body and known
//! process-backed fixtures. Arbitrary calls need type and call graph information.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail};

use super::{
    Imports, Receiver, binding_let_pos, extract_path_before, extract_receiver, hub_starts,
    is_process_spawn, line_of, statement_semi,
};
use crate::rust_source::{matching_delimiter, re, strip_comments};
use crate::units::split_args;

// Bindings are published at the end of the initializer. In particular, the
// receiver in 'let c = c.arg(...)' still refers to the previous command.
#[derive(Default)]
struct Scope<'a> {
    commands: BTreeMap<&'a str, bool>,
    pending: Option<Binding<'a>>,
}

struct Binding<'a> {
    semi: usize,
    scope: usize,
    name: &'a str,
    command: bool,
}

fn command_receiver(
    code: &str,
    base: usize,
    end: usize,
    scopes: &[Scope<'_>],
    imports: &Imports,
) -> bool {
    match extract_receiver(code, end) {
        Some(Receiver::Type(pos, ty)) => is_process_spawn(&imports.resolve(base + pos, ty)),
        Some(Receiver::Var(_, name)) => {
            scopes.iter().rev().find_map(|s| s.commands.get(name)) == Some(&true)
        }
        None => false,
    }
}

// Only top-level arguments following the format string can be name = value.
// Assignments inside an argument (including a nested dbg!) still execute.
fn named_format_arguments(body: &str, no_comments: &str) -> BTreeSet<usize> {
    let mut named = BTreeSet::new();
    let macros = re!(r"\b(\w+)\s*!\s*([({\[])");
    for call in macros.captures_iter(body) {
        let fixed = match &call[1] {
            "format" | "format_args" | "print" | "println" | "eprint" | "eprintln" | "panic"
            | "todo" | "unreachable" | "unimplemented" => 1,
            "write" | "writeln" | "assert" | "debug_assert" => 2,
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => 3,
            _ => continue,
        };
        let open = call.get(2).unwrap().start();
        let delimiter = body.as_bytes()[open];
        let close = match delimiter {
            b'(' => b')',
            b'[' => b']',
            _ => b'}',
        };
        let Some(end) = matching_delimiter(body, open, delimiter, close) else {
            continue;
        };
        // These are expressions. Comparisons do not open or close a type parameter list.
        let args = split_args(body, no_comments, open + 1, end);
        for (start, end) in args.into_iter().skip(fixed) {
            if let Some(name) = re!(r"^\s*(\w+)\s*=").captures(&body[start..end]) {
                named.insert(start + name.get(1).unwrap().start());
            }
        }
    }
    named
}

fn starts_command(body: &str, no_comments: &str, base: usize, imports: &Imports) -> bool {
    let token = re!(r"(?x)
        [{};]
        | (?:::|\.)\s*(?:spawn|status|output)\s*\(
        | \blet\s+(?:mut\s+)?(?P<decl>\w+)\b(?:\s*:\s*(?:\w+\s*::\s*)*\w+)?\s*=?
        | \b(?P<assign>\w+)\s*=
    ");
    let mut scopes = vec![Scope::default()];
    let named = named_format_arguments(body, no_comments);
    for item in token.captures_iter(body) {
        let whole = item.get(0).unwrap();
        let start = whole.start();
        match whole.as_str() {
            "{" => scopes.push(Scope::default()),
            "}" => {
                scopes.pop();
            }
            ";" => {
                if let Some(binding) = scopes
                    .last_mut()
                    .unwrap()
                    .pending
                    .take_if(|b| b.semi == start)
                {
                    scopes[binding.scope]
                        .commands
                        .insert(binding.name, binding.command);
                }
            }
            method if method.starts_with("::") => {
                if let Some((pos, ty)) = extract_path_before(body, start)
                    && is_process_spawn(&imports.resolve(base + pos, ty))
                {
                    return true;
                }
            }
            method if method.starts_with('.') => {
                if command_receiver(body, base, start, &scopes, imports) {
                    return true;
                }
            }
            _ => {
                let (scope, name) = if let Some(name) = item.name("decl") {
                    (scopes.len() - 1, name.as_str())
                } else {
                    let name = item.name("assign").unwrap().as_str();
                    let before = body[..start].trim_end();
                    if named.contains(&start)
                        || before.ends_with(['.', ':'])
                        || body[whole.end()..].starts_with(['=', '>'])
                    {
                        continue;
                    }
                    let Some(target) = scopes.iter().rposition(|s| s.commands.contains_key(name))
                    else {
                        continue;
                    };
                    (target, name)
                };
                if let Some(semi) = statement_semi(body, whole.end()) {
                    let command = whole.as_str().ends_with('=')
                        && command_receiver(body, base, semi, &scopes, imports);
                    scopes.last_mut().unwrap().pending = Some(Binding {
                        semi,
                        scope,
                        name,
                        command,
                    });
                }
            }
        }
    }
    false
}

// Builder's process-backed Site owns a LinkedFixture. A scripted Site in
// another module may have exactly the same constructor names.
type Sites = BTreeMap<Option<usize>, BTreeMap<String, bool>>;

fn linked_sites(code: &str, imports: &Imports) -> Sites {
    let mut sites = Sites::new();
    let field = re!(r"\b\w+\s*:\s*((?:::)?\w+(?:\s*::\s*\w+)*)");
    for site in re!(r"\bstruct\s+Site\s*\{([^}]*)\}").captures_iter(code) {
        let fields = site.get(1).unwrap();
        let linked = field.captures_iter(fields.as_str()).any(|cap| {
            let ty = cap.get(1).unwrap();
            imports
                .resolve_type_name(fields.start() + ty.start(), ty.as_str())
                .rsplit("::")
                .next()
                == Some("LinkedFixture")
        });
        // Also index qualified calls such as real::Site::new() in the parent.
        let mut name = String::from("Site");
        for scope in imports.enclosing_scopes(site.get(0).unwrap().start()) {
            sites.entry(scope).or_default().insert(name.clone(), linked);
            let Some(index) = scope else { break };
            let before = &code[..imports.blocks[index].open];
            let Some(module) = re!(r"\bmod\s+(\w+)\s*$").captures(before) else {
                break;
            };
            name = format!("{}::{name}", &module[1]);
        }
    }
    sites
}

fn starts_fixture(body: &str, base: usize, imports: &Imports, sites: &Sites) -> bool {
    for call in re!(r"::\s*(new|with|with_recipe|rooted)\s*\(").captures_iter(body) {
        let Some((pos, path)) = extract_path_before(body, call.get(0).unwrap().start()) else {
            continue;
        };
        let (ty, linked) = imports.resolve_with_locals(base + pos, path, |scope, name| {
            sites
                .get(&scope)?
                .get(name.strip_prefix("self::").unwrap_or(name))
                .copied()
        });
        match (ty.rsplit("::").next(), &call[1]) {
            (Some("LinkedFixture"), "new" | "with_recipe" | "rooted") => return true,
            (Some("Site"), "new" | "with") if linked == Some(true) => return true,
            _ => {}
        }
    }
    false
}

fn pauses_clock(code: &str, range: std::ops::Range<usize>, imports: &Imports) -> bool {
    let base = range.start;
    let body = &code[range];
    let call = re!(r"\b(\w+(?:\s*::\s*\w+)*)\s*\(");
    if call.captures_iter(body).any(|cap| {
        let path = cap.get(1).unwrap();
        !body[..path.start()].trim_end().ends_with('.')
            && imports.resolve_value(base + path.start(), path.as_str()) == "tokio::time::pause"
    }) {
        return true;
    }
    let start_paused = re!(r"\.\s*start_paused\s*\(\s*true\s*,?\s*\)");
    start_paused.find_iter(body).any(|call| {
        let mut receiver = extract_receiver(code, base + call.start());
        if let Some(Receiver::Var(pos, name)) = receiver {
            receiver = binding_let_pos(code, pos, name, imports)
                .and_then(|start| statement_semi(code, start))
                .and_then(|end| extract_receiver(code, end));
        }
        matches!(receiver, Some(Receiver::Type(pos, ty))
            if imports.resolve(pos, ty) == "tokio::runtime::Builder")
    })
}

fn violation(text: &str) -> Option<usize> {
    if !text.contains("pause") {
        return None;
    }
    let (no_comments, code) = strip_comments(text);
    let test = re!(r"#\s*\[\s*((?:::)?\w+(?:\s*::\s*\w+)*)\b([^\]]*)\]");
    let paused = re!(r"\bstart_paused\s*=\s*true\b");
    let imports = Imports::parse(&code);
    let sites = linked_sites(&code, &imports);
    for attr in test.captures_iter(&code) {
        let path = attr.get(1).unwrap();
        let bare_test = path.as_str() == "test" && attr[2].trim().is_empty();
        if !bare_test && imports.resolve_macro(path.start(), path.as_str()) != "tokio::test" {
            continue;
        }
        let start = attr.get(0).unwrap().end();
        let Some(offset) = code[start..].find('{') else {
            continue;
        };
        let open = start + offset;
        let Some(close) = matching_delimiter(&code, open, b'{', b'}') else {
            continue;
        };
        let body = &code[open + 1..close];
        if !paused.is_match(&attr[2]) && !pauses_clock(&code, open + 1..close, &imports) {
            continue;
        }
        if starts_fixture(body, open + 1, &imports, &sites)
            || starts_command(body, &no_comments[open + 1..close], open + 1, &imports)
            || hub_starts(&code, &imports, open + 1..close)
                .next()
                .is_some()
        {
            return Some(line_of(&code, attr.get(0).unwrap().start()));
        }
    }
    None
}

/// Reject a paused test that starts a real process in either builder test tier.
pub fn check(unit: &Path) -> Result<()> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(unit)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && matches!(
                entry.file_name().to_str(),
                Some("src" | "tests" | "integration")
            )
        {
            dirs.push(entry.path());
        }
    }
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                if let Some(line) = violation(&text) {
                    bail!(
                        "{}:{line}: paused test starts a process. Script the command or use the integration recipe with a running clock",
                        path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paused(code: &str) -> Option<usize> {
        violation(&format!(
            "#[tokio::test(start_paused = true)] async fn case() {{ {code} }}"
        ))
    }

    #[test]
    fn generic_commas_keep_the_second_assertion_operand_executable() {
        for args in ["u8, u16, u32", "fn() -> u8, Result<u8, u16>, u32"] {
            let bind = format!(
                r#"use std::process::Command;
                   fn f<A, B, C>() {{}}
                   let mut c;
                   assert_eq!(f::<{args}>(), c = Command::new("git"));"#
            );
            assert_eq!(paused(&bind), None, "{args}");
            assert_eq!(
                paused(&format!("{bind} c.spawn().unwrap();")),
                Some(1),
                "{args}"
            );
        }
    }

    #[test]
    fn a_less_than_comparison_keeps_the_next_format_argument_named() {
        let bind = r#"let mut c = Command::new("git"); println!("{} {c}", 1 < 2, c = 42);"#;
        assert_eq!(paused(bind), None);
        assert_eq!(paused(&format!("{bind} c.spawn().unwrap();")), Some(1));
    }

    #[test]
    fn a_greater_than_comparison_keeps_the_assignment_inside_dbg() {
        let bind = r#"let mut c; println!("{:?}", dbg!(1 > 0, c = Command::new("git")));"#;
        assert_eq!(paused(bind), None);
        assert_eq!(paused(&format!("{bind} c.spawn().unwrap();")), Some(1));
    }

    #[test]
    fn an_imported_site_retains_its_declaration_through_parent_imports() {
        let run = |field| {
            violation(&format!(
                "struct Site {{ fixture: {field} }}
                 mod outer {{ use super::Site;
                    mod tests {{ use super::Site as Real; struct Site {{ script: Script }}
                        #[tokio::test(start_paused=true)] async fn t() {{ Real::new(recipe).await; }}
                    }}
                 }}"
            ))
        };
        assert_eq!(run("LinkedFixture"), Some(4));
        assert_eq!(run("Script"), None);
    }

    #[test]
    fn a_local_site_precedes_a_parent_glob() {
        let run = |local| {
            violation(&format!(
                "mod real {{ pub struct Site {{ fixture: LinkedFixture }} }} use real::Site;
                 mod tests {{ use super::*; {local}
                    #[tokio::test(start_paused=true)] async fn t() {{ Site::new(recipe).await; }}
                 }}"
            ))
        };
        assert_eq!(run("struct Site { script: Script }"), None);
        assert_eq!(run(""), Some(3));
    }

    #[test]
    fn a_debug_macro_evaluates_its_assignment() {
        let bind = r#"let mut c; dbg!(c = Command::new("git"));"#;
        assert_eq!(paused(bind), None);
        assert_eq!(paused(&format!("{bind} c.spawn().unwrap();")), Some(1));
        assert_eq!(
            paused(r#"let mut c; format!("{:?}", dbg!(c = Command::new(tool))); c.spawn();"#),
            Some(1)
        );
    }

    #[test]
    fn an_attribute_with_arguments_uses_the_imported_test_macro() {
        let run = |module| {
            violation(&format!(
                "use {module}::test;
                 #[test(start_paused = true)] fn case() {{ Command::new(tool).status(); }}"
            ))
        };
        assert_eq!(run("other"), None);
        assert_eq!(run("tokio"), Some(2));
    }

    #[test]
    fn a_parent_site_keeps_its_own_fixture() {
        let run = |items, path| {
            violation(&format!(
                "struct Site {{ fixture: LinkedFixture }}\nmod tests {{ {items}
             #[tokio::test(start_paused=true)] async fn t() {{ {path}::new(recipe).await; }} }}"
            ))
        };
        assert_eq!(run("use super::Site;", "Site"), Some(3));
        assert_eq!(
            run("struct Site { script: Script }", "super::Site"),
            Some(3)
        );
        assert_eq!(run("struct Site { script: Script }", "Site"), None);
        assert_eq!(
            run(
                "use super::Site as Real; struct Site { script: Script }",
                "Real"
            ),
            Some(3)
        );
    }

    #[test]
    fn a_format_argument_does_not_replace_a_pending_command() {
        let bind = r#"let tool = "git"; let mut c = Command::new(format!("{tool}", tool = tool));"#;
        assert_eq!(paused(bind), None);
        assert_eq!(paused(&format!("{bind} c.spawn();")), Some(1));
        assert_eq!(
            paused("let c = Command::new(tool); format!(\"{c}\", c = response); c.spawn();"),
            Some(1)
        );
        assert_eq!(
            paused("assert!({ let mut c; c = Command::new(tool); c.spawn().is_ok() });"),
            Some(1)
        );
    }

    #[test]
    fn command_names_use_the_same_unicode_boundaries_on_reads_and_writes() {
        let bind = r#"let mut café = Command::new("git");"#;
        assert_eq!(paused(&format!("{bind} café.spawn();")), Some(1));
        assert_eq!(paused(&format!("{bind} café.arg(arg).output();")), Some(1));
        assert_eq!(
            paused(&format!("{bind} let café = response; café.status();")),
            None
        );
    }

    #[test]
    fn a_module_alias_does_not_hide_the_builtin_test_attribute() {
        let run = |setup| {
            violation(&format!(
                "use tokio::runtime as test;\n#[test] fn case() {{
             test::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {{
                 {setup} std::process::Command::new(\"git\").status().unwrap();
             }});
             }}"
            ))
        };
        assert_eq!(run("tokio::time::pause();"), Some(2));
        assert_eq!(run(""), None);
    }

    #[test]
    fn follows_delayed_assignment_and_command_builders() {
        for code in [
            r#"let mut c; c = Command::new("git"); c.spawn();"#,
            r#"let mut c = Command::new("git"); let c = c.arg("status"); c.output();"#,
            "let mut c = Command::new(tool); let d; d = c.args(args); d.status();",
            "let c = Command::new(tool); let mut d = c; d.spawn();",
        ] {
            assert_eq!(paused(code), Some(1), "{code}");
        }
        assert_eq!(
            paused("let c = Command::new(tool); let c; c = response; c.status();"),
            None
        );
    }

    #[test]
    fn response_fields_do_not_read_or_replace_local_commands() {
        let bind = "let mut c = Command::new(tool);";
        assert_eq!(paused(&format!("{bind} holder.c.status();")), None);
        assert_eq!(
            paused(&format!("{bind} holder.c = response; c.spawn();")),
            Some(1)
        );
    }

    #[test]
    fn associated_command_launches_resolve_the_type() {
        assert_eq!(
            paused("std::process::Command::output(&mut std::process::Command::new(tool));"),
            Some(1)
        );
        assert_eq!(
            paused("use tokio::process::Command as Cmd; Cmd::spawn(&mut c);"),
            Some(1)
        );
        assert_eq!(paused("use other::Command; Command::output(&mut c);"), None);
    }

    #[test]
    fn a_renamed_tokio_attribute_still_pauses_time() {
        assert_eq!(
            violation(
                "use tokio::test as async_test;\n#[async_test(start_paused = true)] async fn case() { Command::new(tool).status(); }"
            ),
            Some(2)
        );
        assert_eq!(
            violation(
                "use other::test as async_test;\n#[async_test(start_paused = true)] fn case() { Command::new(tool).status(); }"
            ),
            None
        );
    }

    #[test]
    fn a_plain_test_can_build_a_paused_runtime() {
        let run = |arg| {
            violation(&format!(
                "#[test] fn case() {{ tokio::runtime::Builder::new_current_thread().enable_time()
                 .start_paused({arg}).build().unwrap().block_on(async {{ Command::new(tool).status().unwrap() }}) }}"
            ))
        };
        assert_eq!(run(true), Some(1));
        assert_eq!(run(false), None);
        let bound = |module| {
            violation(&format!(
            "#[test] fn case() {{ use {module}::Builder as B; let mut rt = B::new_current_thread();
             rt.start_paused(true); rt.build().unwrap().block_on(async {{ Command::new(tool).status() }}); }}"
        ))
        };
        assert_eq!(bound("tokio::runtime"), Some(1));
        assert_eq!(bound("other"), None);
    }

    #[test]
    fn fixture_aliases_use_the_imported_type() {
        assert_eq!(
            paused("use crate::integration::LinkedFixture as F; F::with_recipe(recipe).await;"),
            Some(1)
        );
    }

    #[test]
    fn linked_sites_belong_to_their_declaring_module() {
        let linked = "mod real { struct Site { fixture: LinkedFixture } }";
        let test = "#[tokio::test(start_paused=true)] async fn t() { Site::new().await; }";
        assert_eq!(
            violation(&format!("{linked}\nuse real::Site; {test}")),
            Some(2)
        );
        assert_eq!(
            violation(&format!(
                "struct Site {{ fixture: LinkedFixture }} mod fake {{ struct Site {{ script: Script }} }}\n{}",
                test.replace("Site::", "fake::Site::")
            )),
            None
        );
        assert_eq!(
            violation(&format!(
                "{linked}\nmod scripted {{ struct Site {{ script: Script }} {test} }}"
            )),
            None
        );
        assert_eq!(
            violation(&format!(
                "mod real {{ use crate::integration::LinkedFixture as F; struct Site {{ fixture: F }}\n{test} }}"
            )),
            Some(2)
        );
    }

    #[test]
    fn real_hub_launches_also_count_in_integration_tests() {
        for code in [
            "TestHub::start().await;",
            "HubOptions::flags().start().await;",
            "use kit::testing::TestHub as Hub; Hub::try_start().await;",
            "use kit::testing::HubOptions as Options; let opts = Options::flags(); opts.try_start().await;",
            "use kit::testing::LaidOut as Repo; Repo::start().await;",
        ] {
            assert_eq!(paused(code), Some(1), "{code}");
        }
        assert_eq!(paused("service.start().await;"), None);
    }

    #[test]
    fn a_shadowing_initializer_still_uses_the_command() {
        assert_eq!(
            paused(r#"let mut c = Command::new("git"); let c = c.output().unwrap();"#),
            Some(1)
        );
        assert_eq!(
            paused(
                "let c = Command::new(tool); let c = { let arg = name(); c.arg(arg).status() };"
            ),
            Some(1)
        );
    }

    #[test]
    fn a_typed_binding_keeps_the_command() {
        assert_eq!(
            paused(r#"let mut c: Command = Command::new("git"); c.spawn();"#),
            Some(1)
        );
        assert_eq!(
            paused(
                "use std::process::Command as Cmd; let mut c: std::process::Command = Cmd::new(tool); c.output();"
            ),
            Some(1)
        );
        assert_eq!(
            paused(
                "let mut c: Command = Command::new(tool); let c: Response = response; c.status();"
            ),
            None
        );
    }

    #[test]
    fn only_the_current_binding_can_start_a_command() {
        let bind = r#"let mut c = Command::new("git");"#;
        assert_eq!(
            paused(&format!("{bind} c.arg(\"status\").output();")),
            Some(1)
        );
        assert_eq!(
            paused(&format!("{bind} let c = response; c.status();")),
            None
        );
        assert_eq!(paused(&format!("{bind} c = response; c.status();")), None);
        assert_eq!(paused(&format!("{{ {bind} }} c.status();")), None);
        assert_eq!(
            paused(&format!(
                "{bind} {{ let c = response; c.status(); }} c.spawn();"
            )),
            Some(1)
        );
    }

    #[test]
    fn resolves_scoped_imports_for_paused_time_and_processes() {
        let run = |code: &str| violation(&format!("#[tokio::test] async fn case() {{ {code} }}"));
        assert_eq!(
            run("use tokio::time::pause; pause(); Command::new(tool).status();"),
            Some(1)
        );
        assert_eq!(
            run(
                "use tokio::{time::pause as freeze, process::Command as Cmd}; freeze(); let mut c = Cmd::new(tool); c.arg(arg).output().await;"
            ),
            Some(1)
        );
        assert_eq!(
            run("use std::process::Command as Cmd; tokio::time::pause(); Cmd::new(tool).spawn();"),
            Some(1)
        );
        assert_eq!(
            run("fn pause() {} pause(); Command::new(tool).status();"),
            None
        );
        assert_eq!(
            run("use other::pause; pause(); Command::new(tool).status();"),
            None
        );
        assert_eq!(
            run(
                "use tokio::time::pause; pause(); use other::Command; Command::new(tool).status();"
            ),
            None
        );
    }

    #[test]
    fn parent_process_globs_keep_the_process_type_in_paused_checks() {
        for (parent, expected) in [
            ("use std::process::Command;", Some(4)),
            ("use std::process::*;", Some(4)),
            ("use std::process as proc; use proc::*;", Some(4)),
            ("struct Command;", None),
        ] {
            let source = format!(
                "{parent}\n#[cfg(test)] mod cases {{\nuse super::Command;\n#[tokio::test(start_paused = true)]\nasync fn runs() {{ Command::new(tool).status(); }}\n}}"
            );
            assert_eq!(violation(&source), expected, "{parent}");
        }
    }

    #[test]
    fn a_local_linked_fixture_keeps_its_process_guard() {
        assert_eq!(
            paused("struct LinkedFixture; LinkedFixture::new().await;"),
            Some(1)
        );
        assert_eq!(paused("struct Command; Command::new(tool).status();"), None);
    }

    #[test]
    fn renamed_paused_attribute_survives_a_same_named_function() {
        for name in ["different", "check"] {
            let source = format!(
                "use tokio::test as check;\n#[check(start_paused = true)]\nasync fn {name}() {{ std::process::Command::new(tool).status(); }}"
            );
            assert_eq!(violation(&source), Some(2), "{name}");
        }
    }

    #[test]
    fn a_paused_test_macro_survives_value_imports_of_checked_functions() {
        let values = [
            "tokio::time::pause",
            "std::mem::drop",
            "std::thread::park_timeout",
            "std::thread::yield_now",
            "tokio::task::yield_now",
            "std::hint::spin_loop",
            "tokio::time::interval",
            "tokio::time::interval_at",
        ];
        let actual = values.map(|function| {
            violation(&format!(
                "use tokio::test as check;\nuse {function} as check;\n#[check(start_paused = true)] async fn runs() {{ std::process::Command::new(tool).status(); }}"
            ))
        });
        assert_eq!(actual, [Some(3); 8], "{values:?}");
    }

    #[test]
    fn process_and_paused_time_must_be_in_the_same_test() {
        let test = "#[tokio::test(\n start_paused = true,\n)] async fn case()";
        assert_eq!(
            violation(&format!(
                "struct Site {{ fixture: LinkedFixture }}\n{test} {{ Site::new().await; }}"
            )),
            Some(2)
        );
        assert_eq!(
            violation(&format!(
                "{test} {{ let cmd = Command::new(\"tool\"); response.status(); }}"
            )),
            None
        );
        assert_eq!(
            violation(&format!(
                "{test} {{ Command::new(name).arg(response.status()); }}"
            )),
            None
        );
        assert_eq!(
            violation(
                "#[tokio::test] async fn case() { tokio::time::pause(); Command::new(\"tool\").arg(1).spawn(); }"
            ),
            Some(1)
        );
        for run in [
            "std::process::Command::new(\"git\").status();",
            "tokio::process::Command::new(\"git\").output().await;",
            "LinkedFixture::new().await;",
            "let mut child = Command::new(\"tool\"); child.spawn();",
        ] {
            assert_eq!(violation(&format!("{test} {{ {run} }}")), Some(1));
            assert_eq!(
                violation(&format!(
                    "{test} {{}} #[tokio::test] async fn real() {{ {run} }}"
                )),
                None
            );
            assert_eq!(
                violation(&format!("{test} {{ /* {run} */ let _ = r#\"{run}\"#; }}")),
                None
            );
        }
    }
}
