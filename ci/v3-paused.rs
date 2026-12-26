//! A paused Tokio runtime may advance during a real child process (#5808).
//! Scan both tiers. Only diagnose calls visible in the test body and known
//! process-backed fixtures. Arbitrary calls need type and call graph information.
use anyhow::{Context, Result, bail};
use std::{collections::BTreeMap, fs, path::Path};

use hgl_ai_checks::rust_source::{matching_delimiter, strip_comments};
use hgl_ai_checks::test_time::Imports;
use regex::Regex;

macro_rules! re {
    ($pattern:literal) => {{
        static PATTERN: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new($pattern).unwrap());
        &*PATTERN
    }};
}

// Follow just the receiver. A status() inside an argument, or on an
// unrelated value in the same statement, does not start this command.
fn launches(mut suffix: &str) -> bool {
    let method = re!(r"^\s*\.\s*(\w+)\s*\(");
    while let Some(call) = method.captures(suffix) {
        if matches!(&call[1], "status" | "output" | "spawn") {
            return true;
        }
        let Some(close) = matching_delimiter(suffix, call[0].len() - 1, b'(', b')') else {
            break;
        };
        suffix = &suffix[close + 1..];
    }
    false
}

fn starts_process(body: &str, base: usize, imports: &Imports) -> bool {
    let new = re!(r"\b(\w+(?:\s*::\s*\w+)*)\s*::\s*new\s*\(");
    let command = |m: regex::Match<'_>| {
        matches!(
            imports.resolve(base + m.start(), m.as_str()).as_str(),
            "Command" | "process::Command" | "std::process::Command" | "tokio::process::Command"
        )
    };
    let mut constructors = std::collections::BTreeSet::new();
    for call in new.captures_iter(body) {
        let whole = call.get(0).unwrap();
        if command(call.get(1).unwrap()) {
            constructors.insert(whole.start());
            if let Some(close) = matching_delimiter(body, whole.end() - 1, b'(', b')')
                && launches(&body[close + 1..])
            {
                return true;
            }
        }
    }
    if constructors.is_empty() {
        return false;
    }
    // The old receiver is still in scope in the initializer. Publish a
    // binding at its semicolon, not at a semicolon in a nested block.
    #[derive(Default)]
    struct Scope<'a> {
        bindings: BTreeMap<&'a str, bool>,
        pending: Option<(&'a str, bool)>,
    }
    let token = re!(r"(?x)
        [{};]
        | \blet\s+(?:mut\s+)?(\w+)(?:\s*:\s*(?:\w+\s*::\s*)*\w+)?\s*=
        | \b(\w+)\s*([=.])
    ");
    let mut scopes = vec![Scope::default()];
    for item in token.captures_iter(body) {
        let whole = item.get(0).unwrap();
        match whole.as_str() {
            "{" => scopes.push(Scope::default()),
            "}" => {
                scopes.pop();
            }
            ";" => {
                let scope = scopes.last_mut().unwrap();
                if let Some((name, command)) = scope.pending.take() {
                    scope.bindings.insert(name, command);
                }
            }
            _ => {
                let rest = &body[whole.end()..];
                let is_command = || constructors.contains(&(body.len() - rest.trim_start().len()));
                if let Some(name) = item.get(1) {
                    scopes.last_mut().unwrap().pending = Some((name.as_str(), is_command()));
                    continue;
                }
                let name = item.get(2).unwrap().as_str();
                if &item[3] == "." {
                    if scopes.iter().rev().find_map(|s| s.bindings.get(name)) == Some(&true)
                        && launches(&body[whole.end() - 1..])
                    {
                        return true;
                    }
                } else if !rest.starts_with(['=', '>'])
                    && let Some(value) = scopes
                        .iter_mut()
                        .rev()
                        .find_map(|s| s.bindings.get_mut(name))
                {
                    *value = is_command();
                }
            }
        }
    }
    false
}

fn violation(text: &str) -> Option<usize> {
    if !text.contains("pause") {
        return None;
    }
    let (_, code) = strip_comments(text);
    let test = re!(r"#\s*\[\s*(?:tokio\s*::\s*)?test\b([^\]]*)\]");
    let paused = re!(r"\bstart_paused\s*=\s*true\b");
    let call = re!(r"\b(\w+(?:\s*::\s*\w+)*)\s*\(");
    let imports = Imports::parse(&code);
    // Builder's former Site::new and Site::with both built a LinkedFixture (#5808).
    let linked = re!(r"\bstruct\s+Site\s*\{[^}]*:\s*LinkedFixture\b").is_match(&code);
    let site = re!(r"\bSite\s*::\s*(?:new|with)\s*\(");
    let fixture =
        re!(r"\b(?:LinkedFixture\s*::\s*(?:new|with_recipe|rooted)|LaidOut\s*::\s*start)\s*\(");
    for attr in test.captures_iter(&code) {
        let start = attr.get(0).unwrap().end();
        let Some(offset) = code[start..].find('{') else {
            continue;
        };
        let open = start + offset;
        let Some(close) = matching_delimiter(&code, open, b'{', b'}') else {
            continue;
        };
        let body = &code[open + 1..close];
        if !paused.is_match(&attr[1])
            && !call.captures_iter(body).any(|cap| {
                let path = cap.get(1).unwrap();
                !body[..path.start()].trim_end().ends_with('.')
                    && imports.resolve(open + 1 + path.start(), path.as_str())
                        == "tokio::time::pause"
            })
        {
            continue;
        }
        if fixture.is_match(body)
            || linked && site.is_match(body)
            || starts_process(body, open + 1, &imports)
        {
            return Some(
                1 + code[..attr.get(0).unwrap().start()]
                    .bytes()
                    .filter(|b| *b == b'\n')
                    .count(),
            );
        }
    }
    None
}

pub(super) fn check(unit: &Path) -> Result<()> {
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
