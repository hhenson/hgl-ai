//! A paused Tokio runtime may advance during a real child process (#5808).
//! Scan both tiers. Only diagnose calls visible in the test body and known
//! process-backed fixtures. Arbitrary calls need type and call graph information.
use anyhow::{Context, Result, bail};
use std::{fs, path::Path};

use hgl_ai_checks::rust_source::{matching_delimiter, strip_comments};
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
fn launches(code: &str, mut open: usize) -> bool {
    let method = re!(r"^\s*\.\s*(\w+)\s*\(");
    while let Some(close) = matching_delimiter(code, open, b'(', b')') {
        let Some(call) = method.captures(&code[close + 1..]) else {
            break;
        };
        if matches!(&call[1], "status" | "output" | "spawn") {
            return true;
        }
        open = close + call[0].len();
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
    let pause = re!(r"\btokio\s*::\s*time\s*::\s*pause\s*\(");
    let process = re!(r"\bCommand\s*::\s*new\s*\(");
    let assigned = re!(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*(?:\w+\s*::\s*)*Command\s*::\s*new\s*\(");
    let launch = re!(r"\b(\w+)\s*\.\s*(?:status|output|spawn)\s*\(");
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
        let body = &code[open..close];
        if !paused.is_match(&attr[1]) && !pause.is_match(body) {
            continue;
        }
        if fixture.is_match(body)
            || linked && site.is_match(body)
            || process
                .find_iter(body)
                .any(|cmd| launches(body, cmd.end() - 1))
            || assigned.captures_iter(body).any(|cmd| {
                launch
                    .captures_iter(&body[cmd.get(0).unwrap().end()..])
                    .any(|call| cmd[1] == call[1])
            })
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
