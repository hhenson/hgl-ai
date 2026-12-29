//! Repository checks for agent skills and their Claude mirrors.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use hgl_ai_kit::command::{Ctx, Done};
use serde::Deserialize;

use crate::{
    finding::{Finding, Report},
    layers::{fence_close, fence_open, parse_heading},
    literals,
    options::Options,
    rust_source::re,
    source::{Input, Source},
};

const SKILLS: &str = ".agents/skills/";
const MIRRORS: &str = ".claude/skills/";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default = "default_max_lines")]
    max_lines: usize,
    commands: Option<BTreeSet<String>>,
}

fn default_max_lines() -> usize {
    120
}

#[derive(Deserialize)]
struct CommandGroups {
    #[serde(default)]
    commands: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Head {
    name: String,
    description: String,
}

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, false)?;
    let input = Input::read(ctx, &options, false)?;
    check(input.head.as_ref())?.only(&options.rules).finish()
}

fn check(source: &dyn Source) -> Result<Report> {
    let paths = source.paths()?;
    let settings = source.read("skills.toml")?.unwrap_or_default();
    let settings: Settings = toml::from_str(&settings).context("read skills.toml")?;
    let max_lines = settings.max_lines;
    let protocol = literals::skill_protocol()?;
    let mut report = Report::new("skills");
    let mut groups = settings.commands;

    for path in &paths {
        let Some(name) = path
            .strip_prefix(SKILLS)
            .and_then(|tail| tail.strip_suffix("/SKILL.md"))
            .filter(|name| !name.is_empty() && !name.contains('/'))
        else {
            continue;
        };
        let Some(text) = source.read(path)? else {
            continue;
        };
        if groups.is_none() {
            groups = Some(command_groups(source, &paths)?);
        }
        let header = front_matter(&text);
        check_head(&mut report, path, name, header.map(|(yaml, _)| yaml));
        if text.lines().count() > max_lines {
            report.push(
                Finding::new("skill-size", path, format!("use at most {max_lines} lines"))
                    .at(max_lines + 1),
            );
        }
        check_body(
            &mut report,
            source,
            path,
            &text,
            header.map_or(0, |(_, lines)| lines),
            groups.as_ref().unwrap(),
        )?;
        report.extend(literals::skill_findings(path, &text, &protocol));
    }

    let mirrors: BTreeSet<_> = paths
        .iter()
        .filter_map(|path| path.strip_prefix(MIRRORS))
        .filter_map(|tail| tail.split('/').next())
        .filter(|name| !name.is_empty())
        .collect();
    for name in mirrors {
        let path = format!("{MIRRORS}{name}");
        let target = format!("{SKILLS}{name}");
        let expected = format!("../../{target}");
        let is_mirror = source.link_target(&path)?.is_some_and(|link| {
            let parts = link
                .split('/')
                .filter(|part| *part != "." && !part.is_empty());
            !link.starts_with('/') && parts.eq(expected.split('/'))
        }) && source.exists(&format!("{target}/SKILL.md"))?;
        if !is_mirror {
            report.push(Finding::new(
                "skill-mirror",
                path,
                format!("link to {target}"),
            ));
        }
    }
    Ok(report)
}

fn command_groups(source: &dyn Source, paths: &[String]) -> Result<BTreeSet<String>> {
    let mut groups = BTreeSet::new();
    for path in paths.iter().filter(|path| {
        path.strip_prefix("units/")
            .and_then(|tail| tail.split_once('/'))
            .is_some_and(|(_, file)| file == "unit.toml")
    }) {
        if let Some(text) = source.read(path)? {
            let manifest: CommandGroups =
                toml::from_str(&text).with_context(|| format!("read {path}"))?;
            groups.extend(manifest.commands);
        }
    }
    Ok(groups)
}

fn front_matter(text: &str) -> Option<(&str, usize)> {
    let (first, body) = text.split_once('\n')?;
    if first.trim_end_matches('\r') != "---" {
        return None;
    }
    let mut offset = 0;
    for (index, line) in body.split_inclusive('\n').enumerate() {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&body[..offset], index + 2));
        }
        offset += line.len();
    }
    None
}

fn check_head(report: &mut Report, path: &str, name: &str, yaml: Option<&str>) {
    let header = yaml.and_then(|yaml| serde_yaml_ng::from_str::<Head>(yaml).ok());
    if !header.is_some_and(|head| {
        head.name == name
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !head.description.trim().is_empty()
            && head.description.chars().count() <= 1_024
    }) {
        report.push(
            Finding::new(
                "skill-head",
                path,
                "give YAML front matter with the folder name (up to 64 lowercase letters, digits or hyphens) and a description (up to 1,024 characters)",
            )
            .at(1),
        );
    }
}

fn check_body(
    report: &mut Report,
    source: &dyn Source,
    path: &str,
    text: &str,
    header_lines: usize,
    groups: &BTreeSet<String>,
) -> Result<()> {
    let directory = path.rsplit_once('/').unwrap().0;
    let mut fence = None;
    let mut keeper = false;

    for (index, line) in text.lines().enumerate().skip(header_lines) {
        let line_number = index + 1;
        let contents = line.trim_start_matches(' ');
        let indented = line.len() - contents.len() >= 4 || contents.starts_with('\t');
        let mut spans = Vec::new();
        if let Some((marker, width)) = fence {
            if fence_close(line, marker, width) {
                fence = None;
                continue;
            }
            check_commands(report, path, line_number, line, groups);
        } else {
            if indented {
                let snippet = line.trim_start();
                if re!(r"^(?:\$\s+)?hgl-ai[ \t]").is_match(snippet) {
                    check_commands(report, path, line_number, snippet, groups);
                }
            } else {
                if let Some(open) = fence_open(line) {
                    fence = Some(open);
                    continue;
                }
                let heading = parse_heading(contents).map(|(_, title)| title);
                keeper |= heading
                    .is_some_and(|title| title.trim_end_matches('#').trim_end() == "Kept true by");
            }
            spans = code_spans(line);
            for span in &spans {
                check_commands(report, path, line_number, &line[span.clone()], groups);
            }
        }

        let mut links = Vec::new();
        if fence.is_none() {
            for captures in
                re!(r"(?:\[[^\]\n]*\]\(\s*|^ {0,3}\[[^\]\n]+\]:\s*)(?:<([^>]+)>|([^\s)]+)|\))")
                    .captures_iter(line)
            {
                let link = captures.get(0).unwrap().range();
                let in_code = spans.iter().any(|span| span.contains(&link.start));
                links.push(link);
                if in_code {
                    continue;
                }
                if let Some(target) = captures.get(1).or_else(|| captures.get(2)) {
                    let target = target.as_str();
                    if !external(target)
                        && !target.starts_with('#')
                        && !reference_exists(source, directory, target)?
                    {
                        report.push(missing(path, line_number, target));
                    }
                }
            }
        }
        let tokens = re!(r#"(?i)(?:[a-z][a-z0-9+.-]*:)?//[^\s<>\x60"']+|[a-z0-9_./~%+@-]+"#);
        for token in tokens.find_iter(line) {
            let target = token.as_str().trim_end_matches('.');
            let in_link = links.iter().any(|link| link.contains(&token.start()));
            if in_link || external(target) || !is_script(target) {
                continue;
            }
            let relative = target.starts_with("./") || target.starts_with("../");
            if !reference_exists(source, directory, target)?
                && (relative || !reference_exists(source, "", target)?)
            {
                report.push(missing(path, line_number, target));
            }
        }
    }
    if !keeper {
        report.push(Finding::new(
            "skill-keeper",
            path,
            "add a Kept true by section",
        ));
    }
    Ok(())
}

/// Find code spans by pairing backtick runs of the same length.
fn code_spans(line: &str) -> Vec<std::ops::Range<usize>> {
    let runs: Vec<_> = re!(r"`+").find_iter(line).collect();
    let mut spans = Vec::new();
    let mut next = 0;
    while let Some(open) = runs.get(next) {
        next += 1;
        if let Some(offset) = runs[next..]
            .iter()
            .position(|close| close.as_str().len() == open.as_str().len())
        {
            next += offset;
            spans.push(open.end()..runs[next].start());
            next += 1;
        }
    }
    spans
}

fn check_commands(
    report: &mut Report,
    path: &str,
    line: usize,
    code: &str,
    groups: &BTreeSet<String>,
) {
    for command in re!(r"\bhgl-ai[ \t]+([a-zA-Z0-9_-]+)").captures_iter(code) {
        let group = &command[1];
        if !group.starts_with('-') && !groups.contains(group) {
            report.push(
                Finding::new(
                    "skill-commands",
                    path,
                    format!("unknown command group {group}"),
                )
                .at(line),
            );
        }
    }
}

fn is_script(target: &str) -> bool {
    let name = target.rsplit('/').next().unwrap_or_default();
    re!(r"[^.]\.(?:sh|bash|zsh|fish|py|rb|pl|ps1|bat|cmd|js|mjs|ts)$").is_match(name)
        || (!name.is_empty()
            && target
                .rsplit_once('/')
                .is_some_and(|(parent, _)| parent.rsplit('/').any(|part| part == "scripts")))
}

fn external(target: &str) -> bool {
    target.starts_with("//") || re!(r"^[A-Za-z][A-Za-z0-9+.-]*:").is_match(target)
}

fn missing(path: &str, line: usize, target: &str) -> Finding {
    Finding::new(
        "skill-links",
        path,
        format!("missing repository target {target}"),
    )
    .at(line)
}

fn reference_exists(source: &dyn Source, directory: &str, target: &str) -> Result<bool> {
    let path = target.split(['#', '?']).next().unwrap_or_default();
    match resolve(directory, path) {
        Some(path) if path.is_empty() => Ok(true),
        Some(path) => source.exists(&path),
        None => Ok(false),
    }
}

/// Normalize repository-relative paths without following links or walking above the root.
fn resolve(directory: &str, target: &str) -> Option<String> {
    if target.contains(['\\', '\0']) {
        return None;
    }
    let mut parts: Vec<_> = if target.starts_with('/') {
        Vec::new()
    } else {
        directory
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let mut path = parts.join("/");
    if !path.is_empty() && target.ends_with('/') {
        path.push('/');
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Checks, source::Mem};
    use hgl_ai_kit::command::{Command, EXIT_NOT_READY, WithValue, exit_code_for};
    use serde_json::json;

    const SKILL: &str = ".agents/skills/example/SKILL.md";
    const MIRROR: &str = ".claude/skills/example";
    const VALID: &str = "\
---
name: example
description: A skill for checking a tree.
---
See [guide](../../../docs/guide.md#start).
Run \x60hgl-ai checks skills\x60 and \x60./scripts/verify.sh\x60.

## Kept true by

[Guide][guide].
[guide]: ../../../docs/guide.md
";

    fn fixture(skill: &str, mirror: &str, settings: &str) -> Mem {
        Mem::new([
            (SKILL, skill),
            (MIRROR, mirror),
            ("skills.toml", settings),
            ("units/checks/unit.toml", "commands = [\"checks\"]"),
            ("docs/guide.md", "# Start"),
            (".agents/skills/example/scripts/verify", ""),
            (".agents/skills/example/scripts/verify.sh", ""),
        ])
    }

    #[test]
    fn clean_skill_passes_all_rules_through_the_command() {
        let tree = fixture(VALID, "../../.agents/skills/example", "max_lines = 12");
        let result = Checks
            .run(&Ctx {
                args: vec!["checks".into(), "skills".into()],
                request: Some(json!({ "tree": tree.0 })),
                ..Ctx::default()
            })
            .unwrap();
        assert_eq!(result.value["findings"], json!([]));
    }

    #[test]
    fn each_bad_skill_reports_its_rule() {
        for (original, replacement, rule) in [
            ("name: example", "name: elsewhere", "skill-head"),
            ("A skill for checking a tree.", "", "skill-head"),
            ("./scripts/verify.sh", "./scripts/absent.sh", "skill-links"),
            ("docs/guide.md#start", "docs/absent.md#start", "skill-links"),
            ("hgl-ai checks", "hgl-ai absent", "skill-commands"),
            ("a tree.", "a tree at 10.35.42.19 today.", "skill-plain"),
            ("## Kept true by", "## More information", "skill-keeper"),
        ] {
            let text = VALID.replace(original, replacement);
            let tree = fixture(&text, "../../.agents/skills/example", "");
            let report = check(&tree).unwrap();
            let rules: BTreeSet<_> = report.findings().iter().map(|f| f.rule).collect();
            assert_eq!(rules, BTreeSet::from([rule]), "{replacement}");
            let err = report.finish().unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
            assert_eq!(
                err.downcast_ref::<WithValue>().unwrap().value["rules"],
                json!([rule])
            );
        }
    }

    #[test]
    fn size_and_mirror_are_checked_separately() {
        let tree = fixture(VALID, "../../.agents/skills/other", "max_lines = 10");
        let report = check(&tree).unwrap();
        let rules: BTreeSet<_> = report.findings().iter().map(|f| f.rule).collect();
        assert_eq!(rules, BTreeSet::from(["skill-mirror", "skill-size"]));

        let tree = Mem::new([(SKILL, VALID), ("skills.toml", "commands = [\"checks\"]")]);
        let report = check(&tree).unwrap();
        assert!(report.findings().iter().all(|f| f.rule == "skill-links"));
    }

    #[test]
    fn external_command_data_and_fenced_examples() {
        let skill = VALID
            .replace("hgl-ai checks", "hgl-ai external")
            .replace("## Kept true by", "~~~md\n## Kept true by\n~~~");
        let tree = fixture(
            &skill,
            "../../.agents/skills/example",
            "commands = [\"external\"]",
        );
        let report = check(&tree).unwrap();
        assert_eq!(report.findings().len(), 1);
        assert_eq!(report.findings()[0].rule, "skill-keeper");
    }

    #[test]
    fn prose_front_matter_and_inline_link_syntax_are_ignored() {
        let mut skill = VALID.replace(
            "A skill for checking a tree.",
            "hgl-ai skills with [link](absent.md).",
        );
        skill.push_str(
            "\
hgl-ai repository and hgl-ai \x60docs/roles.md\x60.
Show \x60\x60[label](missing.md)\x60\x60 and run scripts/verify.
Use .sh or .py files, and mention \x60.ts\x60.
See https://user@example.com:8080/docs/scripts/setup.
",
        );
        let tree = fixture(&skill, "../../.agents/skills/example", "");
        assert!(check(&tree).unwrap().findings().is_empty());
    }

    #[test]
    fn snippets_and_directory_destinations_report_real_errors() {
        let mut skill = VALID.replace("## Kept true by", "    ## Kept true by\n\t## Kept true by");
        skill.push_str(
            "\
~~~sh
hgl-ai absent
~~~
Try script:./scripts/absent.sh.
See [file as directory](../../../docs/guide.md/).
",
        );
        let tree = fixture(&skill, "../../.agents/skills/example", "");
        let report = check(&tree).unwrap();
        let rules: Vec<_> = report.findings().iter().map(|f| f.rule).collect();
        assert_eq!(
            rules,
            [
                "skill-commands",
                "skill-links",
                "skill-links",
                "skill-keeper"
            ]
        );
    }

    #[test]
    fn indented_commands_and_nested_list_references_are_checked() {
        let mut skill = VALID.to_owned();
        skill.push_str("\n    hgl-ai missing\n\thgl-ai unavailable\n\n- Nested examples\n");
        let nested = "    - Run \x60hgl-ai absent\x60 and see [doc](../../../docs/absent.md).\n";
        skill.push_str(nested);
        let tree = fixture(&skill, "../../.agents/skills/example", "");
        let report = check(&tree).unwrap();
        let rules: Vec<_> = report.findings().iter().map(|f| f.rule).collect();
        assert_eq!(
            rules,
            [
                "skill-commands",
                "skill-commands",
                "skill-commands",
                "skill-links"
            ]
        );
    }
}
